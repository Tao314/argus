"""Pure status / summary logic (no DB, no I/O) — unit-tested in tests/.

Offline: no report for max(180s, 3 x report_interval).
Warning/Critical thresholds are display defaults, not alert rules.
Disk: overview uses the worst (highest pct) mount, never an average.
p95: nearest-rank, computed server-side from stored raw points.
"""
import math
from datetime import datetime, timezone

OFFLINE_AFTER_SEC = 180
# Display thresholds, unified across CPU / memory / disk (Tristan
# 2026-11-30): <50% Normal, 50-80% Warning, >=80% Critical (50 and
# 80 inclusive). These are display colors, NOT alert rules.
WARN_CPU, CRIT_CPU = 50.0, 80.0
WARN_MEM, CRIT_MEM = 50.0, 80.0
WARN_DISK, CRIT_DISK = 50.0, 80.0
STATUS_ORDER = {"Offline": 0, "Critical": 1, "Warning": 2, "Normal": 3}

# Plausibility ceiling for counter-derived rates (net rx/tx, disk
# read/write), in Mbps. 10 Tbps: two orders above a 100 Gbps NIC and
# above any realistic multi-NIC / NVMe-array aggregate on one host,
# so genuine fast hardware is never clipped — but far below the
# ~1.5e13 Mbps a uint64 counter underflow produces (s-cc2,
# 2026-12-21: interface counters dropped, old Agent subtracted
# unguarded). Defence in depth for old Agents that have not upgraded
# yet; the Agent-side fix is the root fix.
MAX_PLAUSIBLE_RATE_MBPS = 10_000_000.0


def sanitize_rate_mbps(value):
    """Rate value to store, or None if physically impossible.

    None / negative / NaN / Inf / above the ceiling become None
    (metric absent for that sample) — the rest of the batch is
    stored normally; one bad field never loses the whole report.
    """
    if value is None:
        return None
    try:
        v = float(value)
    except (TypeError, ValueError):
        return None
    if not math.isfinite(v) or v < 0 or v > MAX_PLAUSIBLE_RATE_MBPS:
        return None
    return v


def compute_status(last_report_at, report_interval_sec, cpu, mem, disk,
                   now=None) -> str:
    now = now or datetime.now(timezone.utc)
    if last_report_at is None:
        return "Offline"
    last = last_report_at
    if last.tzinfo is None:
        last = last.replace(tzinfo=timezone.utc)
    gap = (now - last).total_seconds()
    if gap > max(OFFLINE_AFTER_SEC, 3 * (report_interval_sec or 120)):
        return "Offline"
    for value, warn, crit in ((cpu, WARN_CPU, CRIT_CPU),
                              (mem, WARN_MEM, CRIT_MEM),
                              (disk, WARN_DISK, CRIT_DISK)):
        if value is not None and value >= crit:
            return "Critical"
    for value, warn, _crit in ((cpu, WARN_CPU, CRIT_CPU),
                               (mem, WARN_MEM, CRIT_MEM),
                               (disk, WARN_DISK, CRIT_DISK)):
        if value is not None and value >= warn:
            return "Warning"
    return "Normal"


def is_excluded_disk_mount(mount) -> bool:
    """Snap / squashfs 只读镜像挂载不算真实磁盘：Ubuntu 的 /snap
    挂载常年 100%，参与“最满挂载点”会让磁盘恒显 100%。中心端按
    挂载路径排除；Agent 端同时按 fstype 排除 squashfs（老 Agent
    照常上报也能滤掉）。"""
    return mount == "/snap" or (mount or "").startswith("/snap/")


def worst_disk(disks):
    """Return (mount, pct, used_gb, total_gb) of the most dangerous mount."""
    usable = [d for d in disks if d.get("pct") is not None
              and not is_excluded_disk_mount(d.get("mount"))]
    if not usable:
        return None
    worst = max(usable, key=lambda d: d["pct"])
    return worst.get("mount"), worst["pct"], worst.get("used_gb"), worst.get("total_gb")


def summarize(values):
    """(avg, max, latest) over non-None values; None if empty."""
    vals = [v for v in values if v is not None]
    if not vals:
        return None, None, None
    return sum(vals) / len(vals), max(vals), vals[-1]


def p95(values):
    vals = sorted(v for v in values if v is not None)
    if not vals:
        return None
    rank = math.ceil(0.95 * len(vals))
    return vals[min(rank, len(vals)) - 1]
