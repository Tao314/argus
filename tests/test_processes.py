"""Top-process feature removed 2026-12-24: old Agents still send
processes; the report is accepted, the data is not stored, and
/api/hosts rows carry no processes field."""
import os
import tempfile

os.environ.setdefault("ARGUS_DB_URL",
                      "sqlite:///" + tempfile.NamedTemporaryFile(suffix=".db", delete=False).name)

from fastapi.testclient import TestClient  # noqa: E402

from server.app import app  # noqa: E402
from server.models import User  # noqa: E402
from server.security import hash_password  # noqa: E402
from server.db import Base, SessionLocal, engine  # noqa: E402

Base.metadata.create_all(bind=engine)
client = TestClient(app)

EMAIL = "auth-proc@example.com"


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



def test_report_processes_ignored_and_not_returned():
    r = client.post("/api/hosts", json={"name": "vps-procs", "os": "Linux",
                                        "arch": "x86_64", "cpu_cores": 2,
                                        "mem_total_gb": 4.0, "metric_scope": "host"})
    assert r.status_code == 201, r.text
    reg = r.json()
    r = client.post(f"/api/hosts/{reg['agent_id']}/report",
                    json={"batch_id": "pr1", "agent_version": "0.1.0",
                          "points": [{"ts": "2026-11-30T07:00:00+00:00",
                                      "cpu_pct": 10.0, "disks": []}],
                          "processes": [
                              {"pid": 2, "name": "nginx", "cpu_pct": 12.5, "mem_mb": 200.0},
                              {"pid": 1, "name": "init", "cpu_pct": 0.5, "mem_mb": 50.0}]},
                    headers={"X-Agent-Token": reg["bootstrap_token"]})
    assert r.status_code == 200, r.text
    rows = client.get("/api/hosts", headers=_auth()).json()["hosts"]
    row = [h for h in rows if h["agent_id"] == reg["agent_id"]][0]
    assert "processes" not in row
    from server.models import ProcessPoint
    db = SessionLocal()
    assert db.query(ProcessPoint).filter_by(batch_id="pr1").count() == 0
    db.close()


def test_hosts_row_has_no_processes_field():
    r = client.post("/api/hosts", json={"name": "vps-procs-none", "os": "Linux",
                                        "arch": "x86_64", "cpu_cores": 2,
                                        "mem_total_gb": 4.0, "metric_scope": "host"})
    assert r.status_code == 201, r.text
    rows = client.get("/api/hosts", headers=_auth()).json()["hosts"]
    row = [h for h in rows if h["agent_id"] == r.json()["agent_id"]][0]
    assert "processes" not in row
