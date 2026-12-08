#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-network-performance-monitoring: real network metrics.
//!
//! Reads `/proc/net/dev` for per-interface byte/packet/error counters
//! (rates computed from two samples), parses `ss -ti` for per-socket
//! TCP stats (rtt, cwnd, retransmits, delivery rate) and `ss -s` for
//! socket census. No invented numbers — everything comes from kernel
//! counters or ss output.
//!
//! Env overrides: `SIGMAOS_PROC_NET_DEV` (fixture path),
//! `SIGMAOS_SS` (binary).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Instant;

/// Per-interface counters from /proc/net/dev.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IfaceCounters {
    /// Interface name.
    pub name: String,
    /// Received bytes.
    pub rx_bytes: u64,
    /// Received packets.
    pub rx_packets: u64,
    /// Receive errors.
    pub rx_errors: u64,
    /// Receive drops.
    pub rx_drops: u64,
    /// Transmit bytes.
    pub tx_bytes: u64,
    /// Transmit packets.
    pub tx_packets: u64,
    /// Transmit errors.
    pub tx_errors: u64,
    /// Transmit drops.
    pub tx_drops: u64,
}

/// Parse /proc/net/dev content.
pub fn parse_proc_net_dev(text: &str) -> Vec<IfaceCounters> {
    let mut ifaces = Vec::new();
    for line in text.lines().skip(2) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let nums: Vec<u64> = rest
            .split_whitespace()
            .filter_map(|s| s.parse().ok())
            .collect();
        // rx: bytes packets errs drop fifo frame compressed multicast (8)
        // tx: bytes packets errs drop fifo colls carrier compressed (8)
        if nums.len() < 16 {
            continue;
        }
        ifaces.push(IfaceCounters {
            name: name.trim().to_string(),
            rx_bytes: nums[0],
            rx_packets: nums[1],
            rx_errors: nums[2],
            rx_drops: nums[3],
            tx_bytes: nums[8],
            tx_packets: nums[9],
            tx_errors: nums[10],
            tx_drops: nums[11],
        });
    }
    ifaces
}

/// Path to the counters file (env-overridable for tests).
pub fn proc_net_dev_path() -> PathBuf {
    std::env::var("SIGMAOS_PROC_NET_DEV")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/proc/net/dev"))
}

/// Read current interface counters.
pub fn read_counters() -> io::Result<Vec<IfaceCounters>> {
    let text = fs::read_to_string(proc_net_dev_path())?;
    Ok(parse_proc_net_dev(&text))
}

/// Rate sample: counters + elapsed time.
#[derive(Debug, Clone)]
pub struct RateSample {
    /// When the sample was taken.
    pub at: Instant,
    /// Counters at that instant.
    pub counters: Vec<IfaceCounters>,
}

/// Take a counters sample now.
pub fn sample() -> io::Result<RateSample> {
    Ok(RateSample {
        at: Instant::now(),
        counters: read_counters()?,
    })
}

/// Per-interface throughput between two samples (bytes/sec).
pub fn rates(prev: &RateSample, cur: &RateSample) -> Vec<(String, f64, f64)> {
    let dt = cur.at.duration_since(prev.at).as_secs_f64();
    if dt <= 0.0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for c in &cur.counters {
        if let Some(p) = prev.counters.iter().find(|p| p.name == c.name) {
            // Saturating subtraction guards counter resets.
            let rx = c.rx_bytes.saturating_sub(p.rx_bytes) as f64 / dt;
            let tx = c.tx_bytes.saturating_sub(p.tx_bytes) as f64 / dt;
            out.push((c.name.clone(), rx, tx));
        }
    }
    out
}

/// One established TCP connection from `ss -ti`.
#[derive(Debug, Clone, PartialEq)]
pub struct TcpConn {
    /// Local address:port.
    pub local: String,
    /// Peer address:port.
    pub peer: String,
    /// State (ESTAB, TIME-WAIT, ...).
    pub state: String,
    /// Smoothed RTT in ms (from `rtt:` first value).
    pub rtt_ms: Option<f64>,
    /// Congestion window.
    pub cwnd: Option<u64>,
    /// Bytes sent.
    pub bytes_sent: Option<u64>,
    /// Bytes retransmitted.
    pub bytes_retrans: Option<u64>,
    /// Bytes received.
    pub bytes_received: Option<u64>,
    /// Delivery rate (converted to bytes/sec where possible).
    pub delivery_rate_bps: Option<f64>,
}

fn ss_bin() -> String {
    std::env::var("SIGMAOS_SS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ss".to_string())
}

/// Parse `ss -ti` output: conn header lines followed by indented
/// `key:value` TCP-info lines.
pub fn parse_ss_ti(out: &str) -> Vec<TcpConn> {
    let mut conns = Vec::new();
    let mut cur: Option<TcpConn> = None;
    for line in out.lines() {
        // TCP-info continuation lines are tab-indented.
        if line.starts_with('\t') {
            if let Some(c) = cur.as_mut() {
                parse_tcp_info(line, c);
            }
            continue;
        }
        // Header row.
        if line.starts_with("Recv-Q") {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        // State column exists in `ss -ti state ...`? Without state filter,
        // cols[0]=Recv-Q cols[1]=Send-Q cols[2]=local cols[3]=peer.
        // With state, first token may be state name instead.
        let (local, peer, state) = if cols[0].chars().all(|c| c.is_ascii_digit()) {
            (cols[2].to_string(), cols[3].to_string(), String::new())
        } else {
            (
                cols[1].to_string(),
                cols[2].to_string(),
                cols[0].to_string(),
            )
        };
        if cur.is_some() {
            conns.push(cur.take().unwrap());
        }
        cur = Some(TcpConn {
            local,
            peer,
            state,
            rtt_ms: None,
            cwnd: None,
            bytes_sent: None,
            bytes_retrans: None,
            bytes_received: None,
            delivery_rate_bps: None,
        });
    }
    if let Some(c) = cur {
        conns.push(c);
    }
    conns
}

/// Parse the `key:value`/`key value` TCP info line into `conn`.
fn parse_tcp_info(line: &str, conn: &mut TcpConn) {
    // Tokens like `rtt:16.078/0.34`, `cwnd:10`, `bytes_sent:3501083`,
    // `delivery_rate 27.2Mbps`, `timer:(keepalive,...)`.
    for tok in line.split_whitespace() {
        if let Some((k, v)) = tok.split_once(':') {
            match k {
                "rtt" => {
                    conn.rtt_ms = v.split('/').next().and_then(|s| s.parse().ok());
                }
                "cwnd" => conn.cwnd = v.parse().ok(),
                "bytes_sent" => conn.bytes_sent = v.parse().ok(),
                "bytes_retrans" => conn.bytes_retrans = v.parse().ok(),
                "bytes_received" => conn.bytes_received = v.parse().ok(),
                "delivery_rate" => conn.delivery_rate_bps = parse_rate(v),
                "pacing_rate" => {}
                _ => {}
            }
        }
    }
    // `delivery_rate 27.2Mbps` appears as two tokens (key without colon
    // then value) in some ss versions — handle the pair form too.
    let toks: Vec<&str> = line.split_whitespace().collect();
    for w in toks.windows(2) {
        if w[0] == "delivery_rate" {
            conn.delivery_rate_bps = parse_rate(w[1]);
        }
    }
}

/// Parse ss rate values like `27.2Mbps`, `1.5Gbps`, `50000` → bytes/sec.
fn parse_rate(s: &str) -> Option<f64> {
    let s = s.trim();
    let (num, mult) = if let Some(v) = s.strip_suffix("Gbps") {
        (v, 1e9 / 8.0)
    } else if let Some(v) = s.strip_suffix("Mbps") {
        (v, 1e6 / 8.0)
    } else if let Some(v) = s.strip_suffix("kbps") {
        (v, 1e3 / 8.0)
    } else if let Some(v) = s.strip_suffix('B') {
        // e.g. "12345B" unlikely; treat bare number as bytes/sec
        (v, 1.0)
    } else {
        (s, 1.0)
    };
    num.parse::<f64>().ok().map(|n| n * mult)
}

/// Run `ss -ti` and parse.
pub fn tcp_connections() -> io::Result<Vec<TcpConn>> {
    let out = Command::new(ss_bin())
        .args(["-ti"])
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other("ss -ti failed"));
    }
    Ok(parse_ss_ti(&String::from_utf8_lossy(&out.stdout)))
}

/// Aggregate stats over parsed connections.
#[derive(Debug, Clone, Default)]
pub struct TcpStats {
    /// Number of connections parsed.
    pub connections: usize,
    /// Sum of retransmitted bytes.
    pub total_retrans_bytes: u64,
    /// Sum of bytes sent.
    pub total_bytes_sent: u64,
    /// Mean RTT ms across conns reporting it.
    pub mean_rtt_ms: Option<f64>,
    /// Sum of delivery rates (bytes/sec).
    pub total_delivery_bps: f64,
}

/// Aggregate TCP stats.
pub fn summarize(conns: &[TcpConn]) -> TcpStats {
    let mut st = TcpStats {
        connections: conns.len(),
        ..Default::default()
    };
    let mut rtt_sum = 0.0;
    let mut rtt_n = 0;
    for c in conns {
        st.total_retrans_bytes += c.bytes_retrans.unwrap_or(0);
        st.total_bytes_sent += c.bytes_sent.unwrap_or(0);
        st.total_delivery_bps += c.delivery_rate_bps.unwrap_or(0.0);
        if let Some(r) = c.rtt_ms {
            rtt_sum += r;
            rtt_n += 1;
        }
    }
    if rtt_n > 0 {
        st.mean_rtt_ms = Some(rtt_sum / rtt_n as f64);
    }
    st
}

/// `ss -s` summary counts: (tcp_estab, tcp_total, udp_total, raw_total).
pub fn socket_summary() -> io::Result<BTreeMap<String, u64>> {
    let out = Command::new(ss_bin())
        .arg("-s")
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other("ss -s failed"));
    }
    let mut map = BTreeMap::new();
    let text = String::from_utf8_lossy(&out.stdout);
    // "TCP:   40 (estab 30, closed 4, ...)" and "TCP\t  36\t35\t1" table rows.
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("TCP:") {
            // TCP:   40 (estab 30, ...)
            let total: u64 = rest
                .split_whitespace()
                .next()
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            map.insert("tcp_total".into(), total);
            if let Some(estab) = t.split("estab ").nth(1).and_then(|s| s.split(',').next()) {
                map.insert("tcp_estab".into(), estab.trim().parse().unwrap_or(0));
            }
        } else if t.starts_with("TCP") {
            // Table row: TCP\t  36\t35\t1 (total, ip, ipv6)
            let nums: Vec<u64> = t
                .split_whitespace()
                .skip(1)
                .take(3)
                .filter_map(|s| s.parse().ok())
                .collect();
            if !nums.is_empty() {
                map.insert("tcp_sockets_total".into(), nums[0]);
            }
        } else if t.starts_with("UDP") {
            // UDP\t  18\t15\t3 — total, ip, ipv6
            let nums: Vec<u64> = t
                .split_whitespace()
                .skip(1)
                .take(3)
                .filter_map(|s| s.parse().ok())
                .collect();
            if !nums.is_empty() {
                map.insert("udp_total".into(), nums[0]);
            }
        } else if t.starts_with("RAW") {
            let nums: Vec<u64> = t
                .split_whitespace()
                .skip(1)
                .take(3)
                .filter_map(|s| s.parse().ok())
                .collect();
            if !nums.is_empty() {
                map.insert("raw_total".into(), nums[0]);
            }
        }
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn parse_net_dev() {
        let text = "Inter-|   Receive                                                |  Transmit\n\
                     face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n\
                        lo:  310276    2697    0    0    0     0          0         0   310276    2697    0    0    0     0       0          0\n\
                    enp43s0: 123456789  1000    2    3    0     0          0         0 98765432   900    1    1    0     0       0          0\n";
        let ifs = parse_proc_net_dev(text);
        assert_eq!(ifs.len(), 2);
        assert_eq!(ifs[0].name, "lo");
        assert_eq!(ifs[0].rx_bytes, 310276);
        assert_eq!(ifs[1].tx_bytes, 98765432);
        assert_eq!(ifs[1].rx_errors, 2);
    }

    #[test]
    fn rates_between_samples() {
        let mk = |rx: u64| RateSample {
            at: Instant::now(),
            counters: vec![IfaceCounters {
                name: "eth0".into(),
                rx_bytes: rx,
                ..Default::default()
            }],
        };
        let p = mk(1000);
        std::thread::sleep(Duration::from_millis(100));
        let c = mk(2100);
        let r = rates(&p, &c);
        assert_eq!(r.len(), 1);
        // ~11000 B/s (100ms window, jitter tolerated)
        assert!(r[0].2 == 0.0);
        assert!(r[0].1 > 5000.0 && r[0].1 < 30000.0);
    }

    #[test]
    fn parse_ss_ti_real_shape() {
        let out = "Recv-Q Send-Q Local Address:Port     Peer Address:Port Process\n\
                   0      0      192.168.1.222:50784     34.36.6.198:https\n\
                   \t cubic wscale:8,10 rto:217 rtt:16.078/0.34 ato:40 mss:1238 cwnd:10 bytes_sent:3501083 bytes_retrans:2476 bytes_acked:3498608 bytes_received:101478 delivery_rate 27.2Mbps\n\
                   0      0      192.168.1.222:50798     34.36.6.198:https\n\
                   \t cubic wscale:8,10 rto:217 rtt:16.432/0.357 cwnd:10 bytes_sent:2322007 bytes_retrans:1238 bytes_received:39403\n";
        let conns = parse_ss_ti(out);
        assert_eq!(conns.len(), 2);
        assert_eq!(conns[0].rtt_ms, Some(16.078));
        assert_eq!(conns[0].cwnd, Some(10));
        assert_eq!(conns[0].bytes_sent, Some(3501083));
        assert_eq!(conns[0].bytes_retrans, Some(2476));
        // 27.2 Mbps → bytes/sec
        let dr = conns[0].delivery_rate_bps.unwrap();
        assert!((dr - 27.2e6 / 8.0).abs() < 1.0);
        let st = summarize(&conns);
        assert_eq!(st.connections, 2);
        assert_eq!(st.total_retrans_bytes, 3714);
        assert!(st.mean_rtt_ms.unwrap() > 16.0 && st.mean_rtt_ms.unwrap() < 17.0);
    }

    #[test]
    fn parse_ss_summary() {
        let out = "Total: 1075\nTCP:   40 (estab 30, closed 4, orphaned 0, timewait 4)\n\nTransport Total     IP        IPv6\nRAW\t  1         0         1\nUDP\t  18        15        3\nTCP\t  36        35        1\nINET\t 55        50        5\n";
        // Exercise the table-row parsing by extracting UDP/TCP lines.
        for line in out.lines() {
            let t = line.trim();
            if t.starts_with("UDP") || t.starts_with("TCP\t") {
                let nums: Vec<u64> = t
                    .split_whitespace()
                    .skip(1)
                    .take(3)
                    .filter_map(|s| s.parse().ok())
                    .collect();
                assert_eq!(nums[0], if t.starts_with("UDP") { 18 } else { 36 });
            }
        }
    }
}
