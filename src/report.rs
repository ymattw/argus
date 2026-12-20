use std::fmt::Write;
use std::path::Path;

use chrono::Utc;

use crate::db::{Database, Sample};
use crate::sampler::{read_cpu_cores, read_hostname, read_mem_totals_bytes};
use crate::stats::{
    daily_breakdown, format_bytes_iec, format_bytes_rate, format_mem_total,
    format_rate_bps, summarize, TimeRange,
};

pub fn run_report(
    db_path: &Path,
    range: TimeRange,
    daily: bool,
    use_utc: bool,
    threshold: f64,
) -> Result<(), String> {
    let db = Database::open_ro(db_path)?;
    let now_ts = Utc::now().timestamp();
    let start_ts = now_ts - range.duration_secs();
    let samples = db.query_since(start_ts)?;
    let host = format_host_spec(
        &read_hostname(),
        read_cpu_cores(),
        read_mem_totals_bytes().map(|(m, _)| m),
    );
    let out = render_report(&host, range, use_utc, threshold, &samples, daily);
    print!("{out}");
    Ok(())
}

fn format_host_spec(
    host: &str,
    cores: Option<usize>,
    mem_bytes: Option<u64>,
) -> String {
    match (cores, mem_bytes) {
        (Some(c), Some(m)) => format!("{host} ({c}c, {})", format_mem_total(m)),
        (Some(c), None) => format!("{host} ({c}c)"),
        (None, Some(m)) => format!("{host} ({})", format_mem_total(m)),
        (None, None) => host.to_string(),
    }
}

pub fn render_report(
    host: &str,
    range: TimeRange,
    use_utc: bool,
    threshold: f64,
    samples: &[Sample],
    daily: bool,
) -> String {
    let s = summarize(samples, range);
    let tz = if use_utc { "UTC" } else { "Local" };
    let mut out = String::new();

    let cpu_status = if s.count == 0 {
        "NO DATA"
    } else if s.cpu.p95 >= threshold {
        "OK"
    } else {
        "LOW"
    };

    let _ = writeln!(
        out,
        "argus report | host: {host} | range: {range} | tz: {tz} | samples: {}/{} ({:.1}%)",
        s.count, s.expected, s.completeness_pct
    );

    if s.count == 0 {
        let _ = writeln!(out, "No samples found in the selected range.");
        return out;
    }

    let latest_load = s
        .latest_load1
        .map(|v| format!("{v:.2}"))
        .unwrap_or_else(|| "-".to_string());
    let latest_tcp = s
        .latest_tcp_conns
        .map(|v| v.to_string())
        .unwrap_or_else(|| "-".to_string());

    let _ = writeln!(
        out,
        "CPU P95 status: [{cpu_status}] (threshold: {threshold:.0}%) | Latest Load1: {latest_load} | Latest TCP: {latest_tcp}"
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "{:<10} {:>12} {:>12} {:>12}  Extra",
        "Metric", "P95", "Mean", "Max"
    );
    let _ = writeln!(out, "{}", "-".repeat(66));
    let _ = writeln!(
        out,
        "{:<10} {:>11.1}% {:>11.1}% {:>11.1}%  [{}]",
        "CPU%", s.cpu.p95, s.cpu.mean, s.cpu.max, cpu_status
    );
    let _ = writeln!(
        out,
        "{:<10} {:>11.1}% {:>11.1}% {:>11.1}%",
        "Steal%", s.steal.p95, s.steal.mean, s.steal.max
    );
    let _ = writeln!(
        out,
        "{:<10} {:>11.1}% {:>11.1}% {:>11.1}%",
        "Mem%", s.mem.p95, s.mem.mean, s.mem.max
    );
    let _ = writeln!(
        out,
        "{:<10} {:>11.1}% {:>11.1}% {:>11.1}%",
        "Swap%", s.swap.p95, s.swap.mean, s.swap.max
    );
    let _ = writeln!(
        out,
        "{:<10} {:>12.2} {:>12.2} {:>12.2}",
        "Load1", s.load1.p95, s.load1.mean, s.load1.max
    );
    let _ = writeln!(
        out,
        "{:<10} {:>12.0} {:>12.1} {:>12.0}",
        "TCP Conns", s.tcp_conns.p95, s.tcp_conns.mean, s.tcp_conns.max
    );
    let _ = writeln!(
        out,
        "{:<10} {:>12} {:>12} {:>12}  Total: {}",
        "NIC RX",
        format_rate_bps(s.rx_bps.p95),
        format_rate_bps(s.rx_bps.mean),
        format_rate_bps(s.rx_bps.max),
        format_bytes_iec(s.total_rx_bytes),
    );
    let _ = writeln!(
        out,
        "{:<10} {:>12} {:>12} {:>12}  Total: {}",
        "NIC TX",
        format_rate_bps(s.tx_bps.p95),
        format_rate_bps(s.tx_bps.mean),
        format_rate_bps(s.tx_bps.max),
        format_bytes_iec(s.total_tx_bytes),
    );
    let _ = writeln!(
        out,
        "{:<10} {:>12} {:>12} {:>12}  Total: {}",
        "Disk R",
        format_bytes_rate(s.disk_read_bps.p95),
        format_bytes_rate(s.disk_read_bps.mean),
        format_bytes_rate(s.disk_read_bps.max),
        format_bytes_iec(s.total_disk_read_bytes),
    );
    let _ = writeln!(
        out,
        "{:<10} {:>12} {:>12} {:>12}  Total: {}",
        "Disk W",
        format_bytes_rate(s.disk_write_bps.p95),
        format_bytes_rate(s.disk_write_bps.mean),
        format_bytes_rate(s.disk_write_bps.max),
        format_bytes_iec(s.total_disk_write_bytes),
    );

    if daily {
        let rows = daily_breakdown(samples, use_utc);
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "{:<10} {:>5} {:>7} {:>7} {:>7} {:>11} {:>11} {:>9} {:>9} {:>9} {:>9}",
            "Date",
            "Count",
            "CPU95",
            "CPUMn",
            "Mem95",
            "RX P95",
            "TX P95",
            "Total RX",
            "Total TX",
            "Disk R",
            "Disk W"
        );
        let _ = writeln!(out, "{}", "-".repeat(104));
        for r in rows {
            let _ = writeln!(
                out,
                "{:<10} {:>5} {:>6.1}% {:>6.1}% {:>6.1}% {:>11} {:>11} {:>9} {:>9} {:>9} {:>9}",
                r.date,
                r.samples,
                r.cpu_p95,
                r.cpu_mean,
                r.mem_p95,
                format_rate_bps(r.rx_bps_p95),
                format_rate_bps(r.tx_bps_p95),
                format_bytes_iec(r.total_rx_bytes),
                format_bytes_iec(r.total_tx_bytes),
                format_bytes_iec(r.total_disk_read_bytes),
                format_bytes_iec(r.total_disk_write_bytes),
            );
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_render_report_summary_and_daily() {
        let samples = vec![
            Sample {
                ts: 1_704_067_260,
                dt_sec: 60,
                cpu_bp: 3240,
                steal_bp: 120,
                mem_bp: 2410,
                swap_bp: 170,
                load1_x100: 12,
                tcp_conns: 48,
                rx_bytes: 10_000_000,
                tx_bytes: 5_000_000,
                disk_read_bytes: 4_000_000,
                disk_write_bytes: 2_000_000,
            },
            Sample {
                ts: 1_704_153_660,
                dt_sec: 60,
                cpu_bp: 2100,
                steal_bp: 80,
                mem_bp: 2500,
                swap_bp: 190,
                load1_x100: 18,
                tcp_conns: 52,
                rx_bytes: 20_000_000,
                tx_bytes: 8_000_000,
                disk_read_bytes: 6_000_000,
                disk_write_bytes: 3_000_000,
            },
        ];

        let text =
            render_report("zrh1", TimeRange::D7, true, 20.0, &samples, true);
        assert!(text.contains("host: zrh1"));
        assert!(text.contains("[OK]"));
        assert!(text.contains("2024-01-01"));
        assert!(text.contains("2024-01-02"));
        assert!(text.contains("Total:"));
    }

    #[test]
    fn test_render_report_empty() {
        let text = render_report("zrh1", TimeRange::D7, true, 20.0, &[], false);
        assert!(text.contains("No samples found"));
    }
}
