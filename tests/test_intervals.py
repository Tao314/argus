"""T1: global Agent intervals — defaults, validation, admin-only writes,
and the values the centre sends back in report responses and /api/hosts.
Shares the temp DB set up by test_api (same process); if run standalone
it registers its own first (admin) user."""
import os
import tempfile
from unittest.mock import patch

os.environ.setdefault("ARGUS_DB_URL",
                      "sqlite:///" + tempfile.NamedTemporaryFile(suffix=".db", delete=False).name)

from fastapi.testclient import TestClient  # noqa: E402

from server.app import app  # noqa: E402
from server.db import Base, engine  # noqa: E402

Base.metadata.create_all(bind=engine)
client = TestClient(app)

ADMIN = "admin@example.com"
ADMIN_PASS = "Password123"
captured = {}


def _capture(email, purpose, code):
    captured[email] = code


def _admin_token():
    # Register the first user (admin) if this file runs standalone;
    # otherwise log in with the admin test_auth already created.
    with patch("server.email_codes._send_code_mail", side_effect=_capture):
        r = client.post("/api/auth/send-code",
                        json={"email": ADMIN, "purpose": "register"})
    if r.status_code == 200:
        r = client.post("/api/auth/register",
                        json={"email": ADMIN, "code": captured[ADMIN],
                              "password": ADMIN_PASS})
        assert r.status_code == 201, r.text
        return r.json()["token"]
    r = client.post("/api/auth/login",
                    json={"email": ADMIN, "password": ADMIN_PASS})
    assert r.status_code == 200, r.text
    return r.json()["token"]


def _user_token(admin_h):
    r = client.post("/api/admin/users",
                    json={"email": "intervals-user@example.com",
                          "password": ADMIN_PASS},
                    headers=admin_h)
    assert r.status_code in (201, 409), r.text
    r = client.post("/api/auth/login",
                    json={"email": "intervals-user@example.com",
                          "password": ADMIN_PASS})
    assert r.status_code == 200, r.text
    return r.json()["token"]


def _register_host(name="vps-intervals"):
    r = client.post("/api/hosts", json={"name": name, "os": "Linux", "arch": "x86_64",
                                        "cpu_cores": 2, "mem_total_gb": 4.0,
                                        "metric_scope": "host"})
    assert r.status_code == 201, r.text
    return r.json()


def test_intervals_default_is_10_120():
    h = {"Authorization": f"Bearer {_admin_token()}"}
    r = client.get("/api/settings/intervals", headers=h)
    assert r.status_code == 200, r.text
    assert r.json() == {"sample_interval_sec": 10, "report_interval_sec": 120}
    # Same defaults ride on the overview response.
    assert client.get("/api/hosts", headers=h).json()["sample_interval_sec"] == 10
    assert client.get("/api/hosts", headers=h).json()["report_interval_sec"] == 120
    globals()["ADMIN_H"] = h


def test_intervals_reject_illegal_values():
    h = globals()["ADMIN_H"]
    for sample, report in ((1, 60), (61, 60), (5, 29), (5, 301),
                           (7, 50), (6, 65), (0, 0)):
        r = client.put("/api/settings/intervals", headers=h,
                       json={"sample_interval_sec": sample,
                             "report_interval_sec": report})
        assert r.status_code == 400, (sample, report, r.text)
        assert r.json()["detail"]
    # Nothing was stored: defaults still stand.
    assert client.get("/api/settings/intervals", headers=h).json() == \
        {"sample_interval_sec": 10, "report_interval_sec": 120}


def test_intervals_write_needs_admin():
    user_h = {"Authorization": f"Bearer {_user_token(globals()['ADMIN_H'])}"}
    assert client.get("/api/settings/intervals", headers=user_h).status_code == 200
    r = client.put("/api/settings/intervals", headers=user_h,
                   json={"sample_interval_sec": 2, "report_interval_sec": 30})
    assert r.status_code == 403
    assert client.get("/api/settings/intervals").status_code == 401


def test_intervals_round_trip_and_report_response():
    h = globals()["ADMIN_H"]
    r = client.put("/api/settings/intervals", headers=h,
                   json={"sample_interval_sec": 2, "report_interval_sec": 30})
    assert r.status_code == 200, r.text
    assert r.json() == {"sample_interval_sec": 2, "report_interval_sec": 30}
    assert client.get("/api/settings/intervals", headers=h).json() == \
        {"sample_interval_sec": 2, "report_interval_sec": 30}
    # A report response carries the new intervals for the Agent to apply.
    reg = _register_host()
    r = client.post(f"/api/hosts/{reg['agent_id']}/report",
                    json={"batch_id": "iv1", "agent_version": "0.1.0",
                          "points": [{"ts": "2026-11-30T07:00:00+00:00",
                                      "cpu_pct": 10.0, "disks": []}],
                          "processes": []},
                    headers={"X-Agent-Token": reg["bootstrap_token"]})
    assert r.status_code == 200, r.text
    assert r.json()["sample_interval_sec"] == 2
    assert r.json()["report_interval_sec"] == 30
    # Restore defaults so later tests are unaffected.
    r = client.put("/api/settings/intervals", headers=h,
                   json={"sample_interval_sec": 10, "report_interval_sec": 120})
    assert r.status_code == 200, r.text
