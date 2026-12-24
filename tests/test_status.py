"""T1: pure status / summary logic."""
from datetime import datetime, timedelta, timezone

from server.status import aggregate_disk, compute_status, is_excluded_disk_mount, p95, summarize

NOW = datetime(2026, 11, 30, 13, 0, tzinfo=timezone.utc)


def test_offline_after_180s():
    assert compute_status(NOW - timedelta(seconds=181), 60, 10, 10, 10, now=NOW) == "Offline"


def test_offline_after_3_cycles_when_interval_120():
    # 3 x 120s = 360s beats the 180s floor.
    assert compute_status(NOW - timedelta(seconds=300), 120, 10, 10, 10, now=NOW) == "Normal"
    assert compute_status(NOW - timedelta(seconds=361), 120, 10, 10, 10, now=NOW) == "Offline"


def test_never_reported_is_offline():
    assert compute_status(None, 60, None, None, None, now=NOW) == "Offline"


def test_critical_beats_warning():
    assert compute_status(NOW, 60, 96, 50, 50, now=NOW) == "Critical"
    assert compute_status(NOW, 60, 60, 50, 50, now=NOW) == "Warning"
    assert compute_status(NOW, 60, 10, 10, 10, now=NOW) == "Normal"


def test_threshold_boundaries_50_80():
    # Boundaries are inclusive: 50 warns, 80 is critical; the same
    # unified thresholds apply to all three metrics (2026-11-30).
    for idx in range(3):
        vals = [10, 10, 10]
        vals[idx] = 49.9
        assert compute_status(NOW, 60, *vals, now=NOW) == "Normal"
        vals[idx] = 50
        assert compute_status(NOW, 60, *vals, now=NOW) == "Warning"
        vals[idx] = 79.9
        assert compute_status(NOW, 60, *vals, now=NOW) == "Warning"
        vals[idx] = 80
        assert compute_status(NOW, 60, *vals, now=NOW) == "Critical"
    # Critical outranks Warning across metrics.
    assert compute_status(NOW, 60, 80, 60, 10, now=NOW) == "Critical"
    assert compute_status(NOW, 60, 60, 10, 80, now=NOW) == "Critical"


def test_aggregate_disk_total_used_over_total_capacity():
    # 统一口径：总已用÷总容量，不是最满盘。
    mount, pct, used, total = aggregate_disk([
        {"mount": "/", "pct": 50.0, "used_gb": 10.0, "total_gb": 20.0},
        {"mount": "/data", "pct": 90.0, "used_gb": 90.0, "total_gb": 100.0}])
    assert mount == "/data"
    assert abs(pct - 100.0 * 100.0 / 120.0) < 1e-9
    assert (used, total) == (100.0, 120.0)
    assert aggregate_disk([]) is None


def test_aggregate_disk_filters_small_and_bind_duplicates():
    mount, pct, used, total = aggregate_disk([
        {"mount": "/", "pct": 40.0, "used_gb": 0.4, "total_gb": 1.0},
        {"mount": "/tmp/ov", "pct": 99.0, "used_gb": 0.35, "total_gb": 0.355},
        {"mount": "/data", "pct": 50.0, "used_gb": 50.0, "total_gb": 100.0},
        {"mount": "/bind/data", "pct": 50.0, "used_gb": 50.0, "total_gb": 100.0}])
    assert (used, total) == (50.4, 101.0)
    # 只剩小挂载：回退计入，不造缺失。
    _, pct, _, _ = aggregate_disk(
        [{"mount": "/data", "pct": 80.0, "used_gb": 0.8, "total_gb": 1.0}])
    assert abs(pct - 80.0) < 1e-9


def test_aggregate_disk_excludes_snap_mounts():
    # /snap 挂载常年 100%（Ubuntu snap 只读镜像），不参与磁盘总口径。
    assert is_excluded_disk_mount("/snap")
    assert is_excluded_disk_mount("/snap/core20/1234")
    assert is_excluded_disk_mount("/snap/snapd/999")
    assert not is_excluded_disk_mount("/")
    assert not is_excluded_disk_mount("/data")
    assert not is_excluded_disk_mount("/snapshot")  # 前缀相似也不算
    assert not is_excluded_disk_mount(None)
    agg = aggregate_disk([{"mount": "/snap/core20/1234", "pct": 100.0,
                           "used_gb": 0.1, "total_gb": 0.1},
                          {"mount": "/", "pct": 40.0,
                           "used_gb": 8.0, "total_gb": 20.0}])
    assert agg[0] == "/" and agg[1] == 40.0
    # 只剩这类挂载：没有真实磁盘，不造 0。
    assert aggregate_disk([{"mount": "/snap/core20/1234", "pct": 100.0,
                            "used_gb": 0.1, "total_gb": 0.1}]) is None


def test_summarize_and_p95():
    assert summarize([10.0, 20.0, 30.0]) == (20.0, 30.0, 30.0)
    assert summarize([]) == (None, None, None)
    assert p95(list(range(1, 101))) == 95
    assert p95([]) is None


def test_sanitize_rate_mbps():
    from server.status import MAX_PLAUSIBLE_RATE_MBPS, sanitize_rate_mbps
    assert sanitize_rate_mbps(None) is None
    assert sanitize_rate_mbps(0) == 0
    # Genuine fast hardware passes untouched: 100 Gbps NIC, and a
    # multi-NIC aggregate well above it.
    assert sanitize_rate_mbps(100_000) == 100_000
    assert sanitize_rate_mbps(800_000) == 800_000
    assert sanitize_rate_mbps(MAX_PLAUSIBLE_RATE_MBPS) == MAX_PLAUSIBLE_RATE_MBPS
    # uint64-underflow spike (s-cc2 2026-12-21), negatives, NaN/Inf.
    assert sanitize_rate_mbps(14_770_325_469_226.0) is None
    assert sanitize_rate_mbps(-1) is None
    assert sanitize_rate_mbps(float("nan")) is None
    assert sanitize_rate_mbps(float("inf")) is None
