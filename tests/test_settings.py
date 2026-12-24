"""Settings-page backend: rename, change password/email, system
settings storage, public status page. Shares the temp DB set up by
test_api (same process); users are created directly in the DB with
unique emails so the tests do not depend on test_auth's admin."""
import os
import tempfile
from datetime import datetime, timedelta, timezone
from unittest.mock import patch

os.environ.setdefault("ARGUS_DB_URL",
                      "sqlite:///" + tempfile.NamedTemporaryFile(suffix=".db", delete=False).name)

from fastapi.testclient import TestClient  # noqa: E402

from server.app import _create_session, app  # noqa: E402
from server.db import Base, SessionLocal, engine  # noqa: E402
from server.models import User  # noqa: E402
from server.security import hash_password  # noqa: E402

Base.metadata.create_all(bind=engine)
client = TestClient(app)

_captured = {}


def _capture(email, purpose, code):
    _captured[(email, purpose)] = code


def _make_user(email, password="Password123", role="admin"):
    db = SessionLocal()
    user = User(tenant_id="default", email=email,
                password_hash=hash_password(password), role=role)
    db.add(user)
    db.commit()
    db.refresh(user)
    token = _create_session(db, "default", user)
    db.close()
    return user, token


def _auth(token):
    return {"Authorization": "Bearer " + token}


def _register_host(name="vps-settings"):
    r = client.post("/api/hosts", json={"name": name, "os": "Linux", "arch": "x86_64"})
    assert r.status_code == 201, r.text
    return r.json()


def _report(agent_id, token, batch_id, points):
    return client.post(f"/api/hosts/{agent_id}/report",
                       json={"batch_id": batch_id, "agent_version": "0.1.0",
                             "points": points, "processes": []},
                       headers={"X-Agent-Token": token})


def _points(cpus):
    base = datetime.now(timezone.utc)
    return [{"ts": (base + timedelta(seconds=i * 10)).isoformat(),
             "cpu_pct": c, "mem_pct": 40.0 + i,
             "load1": 0.1 * (i + 1), "load5": 0.2 * (i + 1),
             "load15": 0.3 * (i + 1),
             "net_rx_mbps": 1.5 * (i + 1), "net_tx_mbps": 0.5 * (i + 1),
             "uptime_sec": 1000 + i * 10,
             "disks": [{"mount": "/", "pct": 20.0 + i,
                        "used_gb": 20.0 + i,
                        "total_gb": 100.0}]}
            for i, c in enumerate(cpus)]


def _send_change_code(token, email):
    with patch("server.email_codes._send_code_mail", side_effect=_capture):
        return client.post("/api/auth/send-code",
                           json={"email": email, "purpose": "change-email"},
                           headers=_auth(token))


# --- rename ---

def test_rename_host():
    _u, token = _make_user("rename-admin@example.com")
    reg = _register_host("vps-old")
    agent_id = reg["agent_id"]
    # No login -> 401.
    assert client.put(f"/api/hosts/{agent_id}", json={"name": "x"}).status_code == 401
    # Unknown host -> 404.
    assert client.put("/api/hosts/agt_nope", json={"name": "x"},
                      headers=_auth(token)).status_code == 404
    # Empty / too long -> 422.
    assert client.put(f"/api/hosts/{agent_id}", json={"name": ""},
                      headers=_auth(token)).status_code == 422
    assert client.put(f"/api/hosts/{agent_id}", json={"name": "n" * 65},
                      headers=_auth(token)).status_code == 422
    r = client.put(f"/api/hosts/{agent_id}", json={"name": "vps-new"},
                   headers=_auth(token))
    assert r.status_code == 200, r.text
    assert r.json()["name"] == "vps-new"
    row = [h for h in client.get("/api/hosts", headers=_auth(token)).json()["hosts"]
           if h["agent_id"] == agent_id][0]
    assert row["name"] == "vps-new"
    # Deleted host cannot be renamed.
    client.delete(f"/api/hosts/{agent_id}", headers=_auth(token))
    assert client.put(f"/api/hosts/{agent_id}", json={"name": "y"},
                      headers=_auth(token)).status_code == 404


# --- change password ---

def test_change_password():
    _user, token = _make_user("pw-admin@example.com")
    db = SessionLocal()
    user = db.query(User).filter_by(email="pw-admin@example.com").one()
    token2 = _create_session(db, "default", user)
    db.close()
    # Wrong current password -> 401, password unchanged.
    r = client.post("/api/auth/change-password",
                    json={"current_password": "WrongPass1", "new_password": "NewPass123"},
                    headers=_auth(token))
    assert r.status_code == 401, r.text
    # New password too short -> 422.
    r = client.post("/api/auth/change-password",
                    json={"current_password": "Password123", "new_password": "short"},
                    headers=_auth(token))
    assert r.status_code == 422
    # Success: old password stops working, new one works.
    r = client.post("/api/auth/change-password",
                    json={"current_password": "Password123", "new_password": "NewPass123"},
                    headers=_auth(token))
    assert r.status_code == 200, r.text
    assert client.post("/api/auth/login", json={
        "email": "pw-admin@example.com", "password": "Password123"}).status_code == 401
    assert client.post("/api/auth/login", json={
        "email": "pw-admin@example.com", "password": "NewPass123"}).status_code == 200
    # The other session was revoked; this one still works.
    assert client.get("/api/auth/me", headers=_auth(token2)).status_code == 401
    assert client.get("/api/auth/me", headers=_auth(token)).status_code == 200


# --- change email ---

def test_change_email():
    _u, token = _make_user("mail-admin@example.com")
    _make_user("taken@example.com")
    # No login -> 401.
    assert client.post("/api/auth/send-code",
                       json={"email": "new@example.com",
                             "purpose": "change-email"}).status_code == 401
    # Same email / taken email are rejected before sending.
    assert _send_change_code(token, "mail-admin@example.com").status_code == 400
    assert _send_change_code(token, "taken@example.com").status_code == 409
    # Wrong code -> 400; right code -> email changes.
    new_email = "mail-new@example.com"
    assert _send_change_code(token, new_email).status_code == 200
    code = _captured[(new_email, "change-email")]
    assert len(code) == 6
    r = client.post("/api/auth/change-email",
                    json={"new_email": new_email, "code": "000000"},
                    headers=_auth(token))
    assert r.status_code == 400, r.text
    r = client.post("/api/auth/change-email",
                    json={"new_email": new_email, "code": code},
                    headers=_auth(token))
    assert r.status_code == 200, r.text
    assert r.json()["email"] == new_email
    assert client.get("/api/auth/me", headers=_auth(token)).json()["email"] == new_email


# --- system settings storage ---

def test_system_settings():
    _u, admin_token = _make_user("sys-admin@example.com", role="admin")
    _u2, user_token = _make_user("sys-user@example.com", role="user")
    # No login -> 401.
    assert client.get("/api/settings/system").status_code == 401
    # Defaults for a fresh tenant view.
    r = client.get("/api/settings/system", headers=_auth(user_token))
    assert r.status_code == 200, r.text
    d = r.json()
    assert d["mail_freq_min"] == 30 and d["alert_debounce_min"] == 3
    assert d["alert_cpu_warn"] == 80 and d["alert_cpu_crit"] == 95
    assert d["monitor_load"] is True and d["public_enabled"] is False
    assert d["public_url"] is None
    # Non-admin cannot write.
    r = client.put("/api/settings/system", json={"mail_freq_min": 60},
                   headers=_auth(user_token))
    assert r.status_code == 403, r.text
    # Admin partial update persists.
    r = client.put("/api/settings/system",
                   json={"mail_freq_min": 60, "alert_cpu_warn": 70,
                         "alert_cpu_crit": 90, "monitor_load": False},
                   headers=_auth(admin_token))
    assert r.status_code == 200, r.text
    d = r.json()
    assert d["mail_freq_min"] == 60 and d["alert_cpu_warn"] == 70
    assert d["alert_cpu_crit"] == 90 and d["monitor_load"] is False
    assert d["alert_debounce_min"] == 3  # untouched fields keep values
    # Illegal values are rejected, never stored.
    assert client.put("/api/settings/system",
                      json={"alert_cpu_warn": 95, "alert_cpu_crit": 90},
                      headers=_auth(admin_token)).status_code == 400
    assert client.put("/api/settings/system", json={"mail_freq_min": 0},
                      headers=_auth(admin_token)).status_code == 400
    assert client.put("/api/settings/system", json={"no_such_key": 1},
                      headers=_auth(admin_token)).status_code == 422
    d = client.get("/api/settings/system", headers=_auth(admin_token)).json()
    assert d["mail_freq_min"] == 60 and d["alert_cpu_warn"] == 70


# --- public status page ---

def _public_url_token():
    _u, admin_token = _make_user("pub-admin@example.com", role="admin")
    r = client.put("/api/settings/system", json={"public_enabled": True},
                   headers=_auth(admin_token))
    assert r.status_code == 200, r.text
    url = r.json()["public_url"]
    assert url and "/public/" in url, r.text
    return admin_token, url.rsplit("/public/", 1)[1]


def test_public_page():
    admin_token, token = _public_url_token()
    reg = _register_host("vps-public")
    # Public hosts without login: basics only, no sensitive fields.
    r = client.get(f"/api/public/{token}/hosts")
    assert r.status_code == 200, r.text
    assert r.json()["sample_interval_sec"] == 10
    row = [h for h in r.json()["hosts"]
           if h["agent_id"] == reg["agent_id"]][0]
    assert row["name"] == "vps-public" and row["status"] == "Offline"
    for forbidden in ("last_report_ip", "agent_version", "processes",
                      "cpu_cores", "cpu_model", "upgrade_status"):
        assert forbidden not in row, forbidden
    # After a report the public row carries the latest batch's points
    # (same shape as the overview) so the public card can play back
    # at 1 s — and nothing else sensitive.
    r = _report(reg["agent_id"], reg["bootstrap_token"], "b1",
                _points([10.0, 20.0, 30.0]))
    assert r.status_code == 200, r.text
    row = [h for h in client.get(f"/api/public/{token}/hosts").json()["hosts"]
           if h["agent_id"] == reg["agent_id"]][0]
    assert row["status"] == "Normal"
    assert row["batch_id"] == "b1"
    assert [p["cpu_pct"] for p in row["points"]] == [10.0, 20.0, 30.0]
    assert [p["disk_pct"] for p in row["points"]] == [20.0, 21.0, 22.0]
    assert [round(p["load1"], 2) for p in row["points"]] == [0.1, 0.2, 0.3]
    for forbidden in ("last_report_ip", "agent_version", "processes",
                      "cpu_cores", "cpu_model", "upgrade_status"):
        assert forbidden not in row, forbidden
    # The public page itself loads without login.
    r = client.get(f"/public/{token}")
    assert r.status_code == 200 and "Argus" in r.text, r.text[:200]
    # Deleted hosts are hidden from the public page.
    client.delete(f"/api/hosts/{reg['agent_id']}", headers=_auth(admin_token))
    assert [h for h in client.get(f"/api/public/{token}/hosts").json()["hosts"]
            if h["agent_id"] == reg["agent_id"]] == []
    # Unknown token -> 404 everywhere, no leak.
    assert client.get("/api/public/doesnotexist/hosts").status_code == 404
    assert client.get("/public/doesnotexist").status_code == 404
    # Regenerate: old link dies, new link works.
    r = client.post("/api/settings/system/public/regenerate",
                    headers=_auth(admin_token))
    assert r.status_code == 200, r.text
    new_token = r.json()["public_url"].rsplit("/public/", 1)[1]
    assert new_token != token
    assert client.get(f"/api/public/{token}/hosts").status_code == 404
    assert client.get(f"/api/public/{new_token}/hosts").status_code == 200
    # Disable: the link stops working at once.
    r = client.put("/api/settings/system", json={"public_enabled": False},
                   headers=_auth(admin_token))
    assert r.status_code == 200 and r.json()["public_url"] is None
    assert client.get(f"/api/public/{new_token}/hosts").status_code == 404
    assert client.get(f"/public/{new_token}").status_code == 404
    # Regenerate while disabled -> 400.
    assert client.post("/api/settings/system/public/regenerate",
                       headers=_auth(admin_token)).status_code == 400
