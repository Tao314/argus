"""History endpoint: range filtering, 120 s buckets (<=500 points),
no stats (removed 2026-12-01: the frontend never read them),
composite indexes, 60 s response cache, Server Info fields."""
import os
import tempfile
from datetime import datetime, timedelta, timezone

os.environ["ARGUS_DB_URL"] = "sqlite:///" + tempfile.NamedTemporaryFile(suffix=".db", delete=False).name

from fastapi.testclient import TestClient  # noqa: E402

from server.app import app  # noqa: E402
from server.models import User  # noqa: E402
from server.security import hash_password  # noqa: E402
from server.db import Base, SessionLocal, engine  # noqa: E402

Base.metadata.create_all(bind=engine)
client = TestClient(app)

EMAIL = "auth-hist@example.com"


def _login_token():
    db = SessionLocal()
    if not db.query(User).filter_by(email=EMAIL).one_or_none():
        db.add(User(tenant_id="default", email=EMAIL,
                    password_hash=hash_password("Password123"), role="admin"))
        db.commit()
    db.close()
    r = client.post("/api/auth/login",
                    json={"email": EMAIL, "password": "Password123"})
    assert r.status_code == 200, r.text
    return r.json()["token"]


def _auth():
    return {"Authorization": f"Bearer {_login_token()}"}

NOW = datetime.now(timezone.utc)


def _register(name="vps-hist"):
    r = client.post("/api/hosts", json={"name": name, "os": "Linux", "arch": "x86_64",
                                        "cpu_cores": 4, "mem_total_gb": 8.0,
                                        "metric_scope": "host"})
    assert r.status_code == 201, r.text
    return r.json()


def _report(agent_id, token, batch_id, points, host_info=None):
    body = {"batch_id": batch_id, "agent_version": "0.1.0",
            "points": points, "processes": []}
    if host_info is not None:
        body["host_info"] = host_info
    return client.post(f"/api/hosts/{agent_id}/report", json=body,
                       headers={"X-Agent-Token": token})


def _pts(start, step_sec, count, cpu0=10.0):
    return [{"ts": (start + timedelta(seconds=i * step_sec)).isoformat(),
             "cpu_pct": cpu0 + i, "cpu_user_pct": 5.0 + i,
             "cpu_system_pct": 2.0, "mem_pct": 50.0,
             "load1": 0.5, "net_rx_mbps": 1.0, "net_tx_mbps": 0.5,
             "disks": [{"mount": "/", "pct": 30.0, "used_gb": 24.0,
                        "total_gb": 80.0}]}
            for i in range(count)]


def test_history_range_filter_and_stats():
    reg = _register("vps-hist-1")
    token = reg["bootstrap_token"]
    # 16 points over the last 2.5 h, 10 min apart, cpu 10..25.
    start = NOW - timedelta(hours=2, minutes=30)
    r = _report(reg["agent_id"], token, "h1", _pts(start, 600, 16))
    assert r.status_code == 200, r.text
    h3 = client.get(f"/api/hosts/{reg['agent_id']}/history?range=3h", headers=_auth())
    assert h3.status_code == 200, h3.text
    d3 = h3.json()
    assert d3["range"] == "3h"
    assert len(d3["points"]) == 16  # no bucketing needed at this size
    # No stats anymore: the frontend never read them (removed 2026-12-01).
    assert "stats" not in d3
    # 1h range: only the last 6 points (within the last hour).
    h1 = client.get(f"/api/hosts/{reg['agent_id']}/history?range=1h", headers=_auth())
    d1 = h1.json()
    assert len(d1["points"]) == 6
    assert "stats" not in d1
    # Mounts come from the latest batch: one row per mount, even though
    # the batch stores one DiskPoint per sample.
    assert d3["mounts"] and d3["mounts"][0]["mount"] == "/"
    assert len(d3["mounts"]) == 1


def test_history_two_minute_buckets():
    reg = _register("vps-hist-2")
    token = reg["bootstrap_token"]
    # 1200 points over 3h (10 batches x 120), 9 s apart.
    start = NOW - timedelta(hours=3)
    token = reg["bootstrap_token"]
    for b in range(10):
        pts = _pts(start + timedelta(seconds=b * 120 * 9), 9, 120, cpu0=20.0)
        r = _report(reg["agent_id"], token, f"ds{b}", pts)
        assert r.status_code == 200, r.text
        # First report consumes the bootstrap token and issues the
        # persistent agent token; later batches must use it.
        if r.json().get("agent_token"):
            token = r.json()["agent_token"]
    d = client.get(f"/api/hosts/{reg['agent_id']}/history?range=3h", headers=_auth()).json()
    # 120 s buckets: 3h / 120s = 90 points (89-91, epoch alignment).
    assert d["bucket_sec"] == 120
    assert 89 <= len(d["points"]) <= 91
    # Adjacent bucket timestamps are one 120 s bucket apart (the first
    # 9 s-spaced point in each bucket lands 0-9 s after its boundary).
    # The first diff is skipped: the range start cuts the first bucket
    # short, so it can be under 120 s.
    ts = [datetime.fromisoformat(p["ts"].replace("Z", "+00:00")) for p in d["points"]]
    diffs = [(ts[i + 1] - ts[i]).total_seconds() for i in range(len(ts) - 1)]
    assert diffs[1:] and all(111 <= x <= 129 for x in diffs[1:])
    # Long range: bucket widens past 120 s so points stay <= 500.
    d24 = client.get(f"/api/hosts/{reg['agent_id']}/history?range=24h", headers=_auth()).json()
    assert d24["bucket_sec"] == 173  # ceil(86400 / 500)
    assert len(d24["points"]) <= 500


def test_history_errors_and_empty():
    reg = _register("vps-hist-3")
    assert client.get(f"/api/hosts/{reg['agent_id']}/history?range=9h", headers=_auth()).status_code == 400
    assert client.get("/api/hosts/agt_nope/history", headers=_auth()).status_code == 404
    d = client.get(f"/api/hosts/{reg['agent_id']}/history", headers=_auth()).json()
    assert d["points"] == []
    assert "stats" not in d
    assert d["mounts"] == []


def test_history_disk_mounts_per_mount():
    reg = _register("vps-hist-5")
    token = reg["bootstrap_token"]
    # Two mounts, 8 points over the last 2h.
    pts = []
    for i in range(8):
        pts.append({"ts": (NOW - timedelta(hours=2) + timedelta(minutes=15 * i)).isoformat(),
                    "cpu_pct": 10.0, "mem_pct": 50.0,
                    "disks": [{"mount": "/", "pct": 30.0 + i, "used_gb": 24.0, "total_gb": 80.0},
                              {"mount": "/data", "pct": 60.0 + i, "used_gb": 300.0, "total_gb": 500.0}]})
    r = _report(reg["agent_id"], token, "dm1", pts)
    assert r.status_code == 200, r.text
    d = client.get(f"/api/hosts/{reg['agent_id']}/history?range=3h", headers=_auth()).json()
    assert {m["mount"] for m in d["disk_mounts"]} == {"/", "/data"}
    root = [m for m in d["disk_mounts"] if m["mount"] == "/"][0]
    assert len(root["points"]) == 8
    assert "stats" not in root
    assert root["points"][-1]["pct"] == 37.0


def test_host_info_and_ip_in_detail():
    reg = _register("vps-hist-4")
    hi = {"hostname": "web-01", "os": "linux", "platform": "debian",
          "platform_version": "13", "cpu_model": "Intel Xeon",
          "cpu_cores": 4, "cpu_threads": 8, "cpu_mhz": 2500.0,
          "mem_total_gb": 16.0, "swap_total_gb": 2.0}
    r = _report(reg["agent_id"], reg["bootstrap_token"], "hi1",
                _pts(NOW - timedelta(minutes=5), 10, 2), host_info=hi)
    assert r.status_code == 200, r.text
    d = client.get(f"/api/hosts/{reg['agent_id']}", headers=_auth()).json()
    assert d["host_info"]["hostname"] == "web-01"
    assert d["host_info"]["cpu_model"] == "Intel Xeon"
    assert d["host_info"]["cpu_cores"] == 4
    assert d["host_info"]["cpu_threads"] == 8
    assert d["host_info"]["cpu_mhz"] == 2500.0
    assert d["host_info"]["mem_total_gb"] == 16.0
    assert d["host_info"]["swap_total_gb"] == 2.0
    # TestClient's peer address is recorded as the report IP.
    assert d["last_report_ip"]


def _index_columns(table):
    """{index_name: [columns]} for a table in the test DB."""
    with engine.connect() as conn:
        names = [r[1] for r in conn.exec_driver_sql(
            f"PRAGMA index_list({table})")]
        out = {}
        for name in names:
            out[name] = [r[2] for r in conn.exec_driver_sql(
                f"PRAGMA index_info({name})")]
        return out


def test_history_composite_indexes():
    idx = _index_columns("metric_points")
    assert idx.get("ix_metric_points_tenant_host_ts") == [
        "tenant_id", "host_id", "ts"]
    assert idx.get("ix_metric_points_tenant_host_batch_ts") == [
        "tenant_id", "host_id", "batch_id", "ts"]
    idx = _index_columns("disk_points")
    assert idx.get("ix_disk_points_tenant_host_ts") == [
        "tenant_id", "host_id", "ts"]
    assert idx.get("ix_disk_points_tenant_host_batch_ts") == [
        "tenant_id", "host_id", "batch_id", "ts"]
    idx = _index_columns("metric_batches")
    assert idx.get("ix_metric_batches_tenant_host_received") == [
        "tenant_id", "host_id", "received_at"]


def test_history_cache_hit_and_refresh():
    import server.app as appmod
    reg = _register("vps-hist-cache")
    token = reg["bootstrap_token"]
    # 150 s spacing: every point lands in its own 120 s bucket, so
    # the assertions do not depend on epoch-bucket alignment.
    r = _report(reg["agent_id"], token, "c1",
                _pts(NOW - timedelta(minutes=20), 150, 6, cpu0=10.0))
    assert r.status_code == 200, r.text
    if r.json().get("agent_token"):
        token = r.json()["agent_token"]
    url = f"/api/hosts/{reg['agent_id']}/history?range=3h"
    d1 = client.get(url, headers=_auth()).json()
    assert d1["points"] and d1["points"][-1]["cpu_pct"] == 15.0
    # Second call: same batch, same payload (served from the cache).
    assert len(appmod._history_cache) >= 1
    d2 = client.get(url, headers=_auth()).json()
    assert d2["points"] == d1["points"]
    # A new batch changes the cache key: the fresh points show up.
    r = _report(reg["agent_id"], token, "c2",
                _pts(NOW - timedelta(minutes=3), 150, 2, cpu0=99.0))
    assert r.status_code == 200, r.text
    d3 = client.get(url, headers=_auth()).json()
    assert d3["points"][-1]["cpu_pct"] == 100.0


def test_lifespan_adds_history_indexes_to_old_db():
    """Deployed DBs predate the composite indexes: create_all does
    not add indexes to existing tables, so the lifespan migration
    must add them with CREATE INDEX IF NOT EXISTS."""
    import sqlite3
    import server.app as appmod
    from sqlalchemy import create_engine as _create_engine
    path = tempfile.NamedTemporaryFile(suffix=".db", delete=False).name
    con = sqlite3.connect(path)
    con.execute("CREATE TABLE hosts (id INTEGER PRIMARY KEY,"
                " tenant_id VARCHAR(64), agent_id VARCHAR(64))")
    con.execute("CREATE TABLE metric_points (id INTEGER PRIMARY KEY,"
                " tenant_id VARCHAR(64), host_id INTEGER,"
                " batch_id VARCHAR(64), ts DATETIME, cpu_pct FLOAT)")
    con.execute("CREATE TABLE disk_points (id INTEGER PRIMARY KEY,"
                " tenant_id VARCHAR(64), host_id INTEGER,"
                " batch_id VARCHAR(64), ts DATETIME, mount VARCHAR(128),"
                " pct FLOAT, used_gb FLOAT, total_gb FLOAT)")
    con.execute("CREATE TABLE metric_batches (id INTEGER PRIMARY KEY,"
                " tenant_id VARCHAR(64), host_id INTEGER,"
                " batch_id VARCHAR(64), point_count INTEGER,"
                " received_at DATETIME)")
    con.commit()
    con.close()
    old_engine = appmod.engine
    try:
        appmod.engine = _create_engine(f"sqlite:///{path}")
        appmod._ensure_host_lifecycle_columns()
    finally:
        appmod.engine = old_engine
    con = sqlite3.connect(path)
    names = [r[1] for r in con.execute("PRAGMA index_list(metric_points)")]
    assert "ix_metric_points_tenant_host_ts" in names
    assert "ix_metric_points_tenant_host_batch_ts" in names
    names = [r[1] for r in con.execute("PRAGMA index_list(disk_points)")]
    assert "ix_disk_points_tenant_host_ts" in names
    assert "ix_disk_points_tenant_host_batch_ts" in names
    names = [r[1] for r in con.execute("PRAGMA index_list(metric_batches)")]
    assert "ix_metric_batches_tenant_host_received" in names
    # Idempotent: a second run must not fail.
    try:
        appmod.engine = _create_engine(f"sqlite:///{path}")
        appmod._ensure_host_lifecycle_columns()
    finally:
        appmod.engine = old_engine
