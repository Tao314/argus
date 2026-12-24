//! Pure status / summary logic, mirroring server/status.py.

pub const OFFLINE_AFTER_SEC: i64 = 180;
pub const WARN: f64 = 50.0;
pub const CRIT: f64 = 80.0;
/// 10 Tbps plausibility ceiling for counter-derived rates (Mbps).
pub const MAX_PLAUSIBLE_RATE_MBPS: f64 = 10_000_000.0;

pub fn status_order(status: &str) -> u8 {
    match status {
        "Offline" => 0,
        "Critical" => 1,
        "Warning" => 2,
        _ => 3,
    }
}

/// Rate to store, or None if physically impossible (>10 Tbps, negative,
/// NaN/Inf). One bad field never loses the whole report.
pub fn sanitize_rate_mbps(value: Option<f64>) -> Option<f64> {
    let v = value?;
    if !v.is_finite() || v < 0.0 || v > MAX_PLAUSIBLE_RATE_MBPS {
        None
    } else {
        Some(v)
    }
}

pub fn compute_status(
    last_report_unix: Option<i64>,
    report_interval_sec: i64,
    cpu: Option<f64>,
    mem: Option<f64>,
    disk: Option<f64>,
    now_unix: i64,
) -> &'static str {
    let last = match last_report_unix {
        Some(v) => v,
        None => return "Offline",
    };
    let interval = if report_interval_sec == 0 { 120 } else { report_interval_sec };
    if now_unix - last > OFFLINE_AFTER_SEC.max(3 * interval) {
        return "Offline";
    }
    for v in [cpu, mem, disk] {
        if let Some(v) = v {
            if v >= CRIT {
                return "Critical";
            }
        }
    }
    for v in [cpu, mem, disk] {
        if let Some(v) = v {
            if v >= WARN {
                return "Warning";
            }
        }
    }
    "Normal"
}

/// Snap / squashfs read-only image mounts are not real disks:
/// /snap (Ubuntu) and /rom (OpenWrt squashfs root) sit at 100%
/// forever. Path-based so old agents are filtered server-side too;
/// the sh client additionally drops any ro/squashfs mount it sees.
pub fn is_excluded_disk_mount(mount: &str) -> bool {
    mount == "/snap" || mount.starts_with("/snap/") || mount == "/rom"
}

/// Mounts below this capacity (GB) are noise for the card figure:
/// loop images, overlay leftovers, tiny tmp mounts. The root mount is
/// exempt so a small VPS root disk is never filtered away.
pub const SMALL_MOUNT_GB: f64 = 2.0;

/// Card disk figure, one generic rule for every machine: total used
/// / total capacity over real mounts. Real = not snap/pseudo, not a
/// small mount (< SMALL_MOUNT_GB, root exempt), bind duplicates
/// counted once (identical used+total). No per-platform branches.
/// Items are (mount, pct, used_gb, total_gb); returns
/// (representative mount, pct, used_gb, total_gb).
pub fn aggregate_disk(
    items: &[(&str, f64, f64, f64)],
) -> Option<(String, f64, f64, f64)> {
    let usable: Vec<&(&str, f64, f64, f64)> = items
        .iter()
        .filter(|(m, pct, used, total)| {
            !is_excluded_disk_mount(m)
                && pct.is_finite()
                && used.is_finite()
                && *used >= 0.0
                && total.is_finite()
                && *total > 0.0
        })
        .collect();
    if usable.is_empty() {
        return None;
    }
    let mut picked: Vec<&(&str, f64, f64, f64)> = usable
        .iter()
        .copied()
        .filter(|(m, _, _, total)| !(*total < SMALL_MOUNT_GB && *m != "/"))
        .collect();
    if picked.is_empty() {
        picked = usable.clone();
    }
    // Bind-mount duplicates: identical used+total is the same
    // filesystem seen twice; count it once.
    let mut deduped: Vec<&(&str, f64, f64, f64)> = Vec::new();
    for item in picked {
        if deduped
            .iter()
            .any(|d| (d.2 - item.2).abs() < 1e-9 && (d.3 - item.3).abs() < 1e-9)
        {
            continue;
        }
        deduped.push(item);
    }
    let used: f64 = deduped.iter().map(|d| d.2).sum();
    let total: f64 = deduped.iter().map(|d| d.3).sum();
    if total <= 0.0 {
        return None;
    }
    let mount = deduped
        .iter()
        .max_by(|a, b| a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal))
        .map(|d| d.0.to_string())
        .unwrap_or_default();
    Some((mount, 100.0 * used / total, used, total))
}

/// (avg, max, latest) over non-None values.
pub fn summarize(values: &[Option<f64>]) -> (Option<f64>, Option<f64>, Option<f64>) {
    let vals: Vec<f64> = values.iter().flatten().copied().collect();
    if vals.is_empty() {
        return (None, None, None);
    }
    let avg = vals.iter().sum::<f64>() / vals.len() as f64;
    let max = vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    (Some(avg), Some(max), vals.last().copied())
}

/// Nearest-rank p95.
pub fn p95(values: &[Option<f64>]) -> Option<f64> {
    let mut vals: Vec<f64> = values.iter().flatten().copied().collect();
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let rank = (0.95 * vals.len() as f64).ceil() as usize;
    Some(vals[rank.min(vals.len()) - 1])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_ceiling() {
        assert_eq!(sanitize_rate_mbps(Some(10_000_000.0)), Some(10_000_000.0));
        assert_eq!(sanitize_rate_mbps(Some(10_000_000.1)), None);
        assert_eq!(sanitize_rate_mbps(Some(1.5e13)), None);
        assert_eq!(sanitize_rate_mbps(Some(-1.0)), None);
        assert_eq!(sanitize_rate_mbps(Some(f64::NAN)), None);
        assert_eq!(sanitize_rate_mbps(Some(f64::INFINITY)), None);
        assert_eq!(sanitize_rate_mbps(None), None);
        assert_eq!(sanitize_rate_mbps(Some(0.0)), Some(0.0));
    }

    #[test]
    fn status_thresholds_and_offline() {
        let now = 1_000_000;
        assert_eq!(compute_status(None, 120, None, None, None, now), "Offline");
        assert_eq!(compute_status(Some(now - 181), 60, Some(10.0), None, None, now), "Offline");
        assert_eq!(compute_status(Some(now - 300), 120, Some(10.0), None, None, now), "Normal");
        assert_eq!(compute_status(Some(now - 361), 120, Some(10.0), None, None, now), "Offline");
        assert_eq!(compute_status(Some(now), 120, Some(50.0), None, None, now), "Warning");
        assert_eq!(compute_status(Some(now), 120, Some(49.9), Some(80.0), None, now), "Critical");
    }

    #[test]
    fn summarize_avg_max_latest() {
        // Mirrors tests/test_status.py::test_summarize_and_p95.
        assert_eq!(
            summarize(&[Some(10.0), Some(20.0), Some(30.0)]),
            (Some(20.0), Some(30.0), Some(30.0))
        );
        assert_eq!(summarize(&[]), (None, None, None));
        // Single value: avg == max == latest.
        assert_eq!(summarize(&[Some(42.5)]), (Some(42.5), Some(42.5), Some(42.5)));
        // Max is not necessarily the latest (descending series), and
        // the average is over present values only.
        assert_eq!(
            summarize(&[Some(90.0), Some(30.0), Some(60.0)]),
            (Some(60.0), Some(90.0), Some(60.0))
        );
    }

    #[test]
    fn summarize_skips_none_and_latest_is_last_present() {
        // All-None is empty, not zeroes.
        assert_eq!(summarize(&[None, None]), (None, None, None));
        // None gaps are skipped for avg/max; a trailing None does not
        // erase the latest present value.
        assert_eq!(
            summarize(&[None, Some(10.0), None, Some(30.0), None]),
            (Some(20.0), Some(30.0), Some(30.0))
        );
        // Leading present value followed only by gaps stays latest.
        assert_eq!(
            summarize(&[Some(7.0), None, None]),
            (Some(7.0), Some(7.0), Some(7.0))
        );
    }

    #[test]
    fn threshold_boundaries_50_80_all_metrics() {
        // Mirrors tests/test_status.py::test_threshold_boundaries_50_80:
        // boundaries are inclusive (50 warns, 80 is critical) and the
        // same unified thresholds apply to cpu, mem and disk alike.
        let now = 1_000_000;
        for idx in 0..3 {
            for (value, expected) in [
                (49.9, "Normal"),
                (50.0, "Warning"),
                (79.9, "Warning"),
                (80.0, "Critical"),
            ] {
                let mut vals = [Some(10.0), Some(10.0), Some(10.0)];
                vals[idx] = Some(value);
                assert_eq!(
                    compute_status(Some(now), 60, vals[0], vals[1], vals[2], now),
                    expected,
                    "metric {idx} at {value}"
                );
            }
        }
        // Critical outranks Warning across metrics, in either order.
        assert_eq!(
            compute_status(Some(now), 60, Some(80.0), Some(60.0), Some(10.0), now),
            "Critical"
        );
        assert_eq!(
            compute_status(Some(now), 60, Some(60.0), Some(10.0), Some(80.0), now),
            "Critical"
        );
        // Absent metrics never warn: all-None (but reporting) is Normal,
        // and a lone boundary value still decides on its own.
        assert_eq!(compute_status(Some(now), 60, None, None, None, now), "Normal");
        assert_eq!(
            compute_status(Some(now), 60, None, None, Some(50.0), now),
            "Warning"
        );
        assert_eq!(
            compute_status(Some(now), 60, None, Some(80.0), None, now),
            "Critical"
        );
    }

    #[test]
    fn aggregate_disk_total_used_over_total_capacity() {
        // Unified rule: sum used / sum total, never worst mount.
        let (mount, pct, used, total) = aggregate_disk(&[
            ("/", 50.0, 10.0, 20.0),
            ("/data", 90.0, 90.0, 100.0),
        ])
        .unwrap();
        assert_eq!(mount, "/data");
        assert!((pct - 100.0 * 100.0 / 120.0).abs() < 1e-9);
        assert_eq!((used, total), (100.0, 120.0));
        assert!(aggregate_disk(&[]).is_none());
    }

    #[test]
    fn aggregate_disk_filters_small_and_bind_duplicates() {
        // Small mounts (<2GB, root exempt) and snap do not count;
        // identical used+total is a bind duplicate, counted once.
        let (_, pct, used, total) = aggregate_disk(&[
            ("/", 40.0, 0.4, 1.0),
            ("/tmp/ov", 99.0, 0.35, 0.355),
            ("/snap/core/1", 100.0, 0.1, 0.1),
            ("/data", 50.0, 50.0, 100.0),
            ("/bind/data", 50.0, 50.0, 100.0),
        ])
        .unwrap();
        assert_eq!((used, total), (50.4, 101.0));
        assert!((pct - 100.0 * 50.4 / 101.0).abs() < 1e-9);
        // Only small non-root mounts: fall back, never fake missing.
        let (_, pct, _, _) = aggregate_disk(&[("/data", 80.0, 0.8, 1.0)]).unwrap();
        assert!((pct - 80.0).abs() < 1e-9);
    }

    #[test]
    fn snap_and_p95() {
        assert!(is_excluded_disk_mount("/snap"));
        assert!(is_excluded_disk_mount("/snap/core/1"));
        assert!(is_excluded_disk_mount("/rom"));
        assert!(!is_excluded_disk_mount("/roms"));
        assert!(!is_excluded_disk_mount("/snapshots"));
        assert!(!is_excluded_disk_mount("/"));
        let vals: Vec<Option<f64>> = (1..=100).map(|i| Some(i as f64)).collect();
        assert_eq!(p95(&vals), Some(95.0));
        assert_eq!(p95(&[]), None);
    }
}
