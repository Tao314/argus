"""T1: pure status / summary logic."""
from datetime import datetime, timedelta, timezone

from server.status import compute_status, p95, summarize, worst_disk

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
    assert compute_status(NOW, 60, 85, 50, 50, now=NOW) == "Warning"
    assert compute_status(NOW, 60, 10, 10, 10, now=NOW) == "Normal"


def test_worst_disk_never_average():
    worst = worst_disk([{"mount": "/", "pct": 52.0}, {"mount": "/data", "pct": 96.0}])
    assert worst[0] == "/data" and worst[1] == 96.0
    assert worst_disk([]) is None


def test_summarize_and_p95():
    assert summarize([10.0, 20.0, 30.0]) == (20.0, 30.0, 30.0)
    assert summarize([]) == (None, None, None)
    assert p95(list(range(1, 101))) == 95
    assert p95([]) is None
