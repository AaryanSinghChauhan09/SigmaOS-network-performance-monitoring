#![forbid(unsafe_code)]
//! SigmaOS-network-performance-monitoring — CLI over real kernel
//! network counters.
//!
//! Commands:
//!   ifaces                     list /proc/net/dev counters
//!   rates [secs]               sample interface throughput (default 1s)
//!   conns                      list TCP connections from `ss -ti`
//!   conns-stats                aggregate rtt/retrans/delivery stats
//!   sockets                    `ss -s` socket census
//!   watch [secs]               refresh rates every N seconds

use std::process::ExitCode;
use std::time::Duration;

use network_performance_monitoring::{
    rates, read_counters, sample, socket_summary, summarize, tcp_connections,
};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-network-performance-monitoring: {msg}");
    ExitCode::from(1)
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: sigmaos-network-performance-monitoring <ifaces|rates [secs]|conns|conns-stats|sockets|watch [secs]>"
    );
    ExitCode::from(2)
}

fn human_bytes_per_sec(bps: f64) -> String {
    const UNITS: [&str; 4] = ["B/s", "KiB/s", "MiB/s", "GiB/s"];
    let mut v = bps;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", UNITS[i])
}

fn print_ifaces() -> ExitCode {
    match read_counters() {
        Ok(ifaces) => {
            println!(
                "{:<12} {:>14} {:>14} {:>10} {:>10}",
                "IFACE", "RX_BYTES", "TX_BYTES", "RX_ERR", "TX_ERR"
            );
            for i in ifaces {
                println!(
                    "{:<12} {:>14} {:>14} {:>10} {:>10}",
                    i.name, i.rx_bytes, i.tx_bytes, i.rx_errors, i.tx_errors
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(format!(
            "cannot read {}: {e}",
            network_performance_monitoring::proc_net_dev_path().display()
        )),
    }
}

fn print_rates(secs: u64) -> ExitCode {
    let prev = match sample() {
        Ok(s) => s,
        Err(e) => return fail(format!("cannot sample counters: {e}")),
    };
    std::thread::sleep(Duration::from_secs(secs));
    let cur = match sample() {
        Ok(s) => s,
        Err(e) => return fail(format!("cannot sample counters: {e}")),
    };
    let rs = rates(&prev, &cur);
    if rs.is_empty() {
        println!("(no interfaces)");
        return ExitCode::SUCCESS;
    }
    println!("{:<12} {:>12} {:>12}", "IFACE", "RX_RATE", "TX_RATE");
    for (name, rx, tx) in rs {
        println!(
            "{:<12} {:>12} {:>12}",
            name,
            human_bytes_per_sec(rx),
            human_bytes_per_sec(tx)
        );
    }
    ExitCode::SUCCESS
}

fn print_conns() -> ExitCode {
    match tcp_connections() {
        Ok(conns) => {
            println!(
                "{:<24} {:<24} {:<10} {:>8} {:>8} {:>12} {:>12}",
                "LOCAL", "PEER", "STATE", "RTT_MS", "CWND", "SENT", "RETRANS"
            );
            for c in &conns {
                println!(
                    "{:<24} {:<24} {:<10} {:>8} {:>8} {:>12} {:>12}",
                    c.local,
                    c.peer,
                    if c.state.is_empty() { "-" } else { &c.state },
                    c.rtt_ms
                        .map(|v| format!("{v:.1}"))
                        .unwrap_or_else(|| "-".into()),
                    c.cwnd.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                    c.bytes_sent
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "-".into()),
                    c.bytes_retrans
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "-".into()),
                );
            }
            println!("{} connection(s)", conns.len());
            ExitCode::SUCCESS
        }
        Err(e) => fail(format!("ss -ti failed: {e}")),
    }
}

fn print_conns_stats() -> ExitCode {
    match tcp_connections() {
        Ok(conns) => {
            let st = summarize(&conns);
            println!("connections:        {}", st.connections);
            println!("bytes sent:         {}", st.total_bytes_sent);
            println!("bytes retransmitted: {}", st.total_retrans_bytes);
            println!(
                "mean rtt:           {}",
                st.mean_rtt_ms
                    .map(|v| format!("{v:.2} ms"))
                    .unwrap_or_else(|| "n/a".into())
            );
            println!(
                "delivery rate:      {}",
                human_bytes_per_sec(st.total_delivery_bps)
            );
            ExitCode::SUCCESS
        }
        Err(e) => fail(format!("ss -ti failed: {e}")),
    }
}

fn print_sockets() -> ExitCode {
    match socket_summary() {
        Ok(map) => {
            for (k, v) in map {
                println!("{k}: {v}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(format!("ss -s failed: {e}")),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        return usage();
    };
    match cmd.as_str() {
        "ifaces" => print_ifaces(),
        "rates" => {
            let secs = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
            print_rates(secs)
        }
        "conns" => print_conns(),
        "conns-stats" => print_conns_stats(),
        "sockets" => print_sockets(),
        "watch" => {
            let secs = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
            loop {
                print_rates(secs);
                std::thread::sleep(Duration::from_secs(secs.max(1)));
            }
        }
        _ => usage(),
    }
}
