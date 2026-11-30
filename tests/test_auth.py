"""T1: email-code registration, first-user admin, closed registration,
admin-created users. Shares the temp DB set up by test_api (same process);
tests run in file order because registration closes after the first user."""
import os
import tempfile
from datetime import datetime, timedelta, timezone
from unittest.mock import patch

os.environ.setdefault("ARGUS_DB_URL",
                      "sqlite:///" + tempfile.NamedTemporaryFile(suffix=".db", delete=False).name)

from fastapi.testclient import TestClient  # noqa: E402

from server.app import app  # noqa: E402
from server.db import Base, SessionLocal, engine  # noqa: E402
from server.models import EmailCode  # noqa: E402

Base.metadata.create_all(bind=engine)
client = TestClient(app)

ADMIN = "admin@example.com"
captured = {}


def _capture(email, purpose, code):
    captured[email] = code


def _send(email):
    with patch("server.email_codes._send_code_mail", side_effect=_capture):
        return client.post("/api/auth/send-code",
                           json={"email": email, "purpose": "register"})


def _register(email, code, password="Password123"):
    return client.post("/api/auth/register",
                       json={"email": email, "code": code, "password": password})


def test_send_code_cooldown_and_log_mode():
    # No SMTP configured -> log mode, but the flow still works.
    r = _send(ADMIN)
    assert r.status_code == 200, r.text
    assert captured.get(ADMIN) and len(captured[ADMIN]) == 6
    # Immediate resend hits the 60 s cooldown.
    assert _send(ADMIN).status_code == 429


def test_wrong_code_attempts_exhaust():
    for _ in range(5):
        r = _register(ADMIN, "000000")
        assert r.status_code == 400, r.text
        assert r.json()["detail"] == "验证码不正确"
    # 5th wrong attempt deletes the code; the real code no longer works.
    r = _register(ADMIN, captured[ADMIN])
    assert r.status_code == 400
    assert "重新获取" in r.json()["detail"]


def test_expired_code_rejected():
    email = "expire@example.com"
    assert _send(email).status_code == 200
    code = captured[email]
    db = SessionLocal()
    row = db.query(EmailCode).filter_by(email=email).one()
    row.expires_at = datetime.now(timezone.utc) - timedelta(seconds=1)
    db.commit()
    db.close()
    r = _register(email, code)
    assert r.status_code == 400
    assert "已过期" in r.json()["detail"]


def test_daily_send_limit():
    email = "daily@example.com"
    for _ in range(10):
        assert _send(email).status_code == 200
        # Bypass the 60 s cooldown by moving the code row back in time.
        db = SessionLocal()
        row = db.query(EmailCode).filter_by(email=email).one()
        row.created_at = row.created_at - timedelta(seconds=61)
        db.commit()
        db.close()
    assert _send(email).status_code == 429


def test_first_register_is_admin():
    # Code row was deleted by the exhausted attempts, so cooldown is clear.
    assert _send(ADMIN).status_code == 200
    r = _register(ADMIN, captured[ADMIN])
    assert r.status_code == 201, r.text
    assert r.json()["user"]["role"] == "admin"
    assert r.json()["user"]["email"] == ADMIN
    token = r.json()["token"]
    me = client.get("/api/auth/me", headers={"Authorization": f"Bearer {token}"})
    assert me.status_code == 200 and me.json()["role"] == "admin"
    globals()["ADMIN_TOKEN"] = token


def test_second_register_rejected_registration_closed():
    assert _send("second@example.com").status_code == 403
    r = _register("second@example.com", "123456")
    assert r.status_code == 403
    assert r.json()["detail"] == "注册已关闭"


def test_login_success_and_no_user_enumeration():
    r = client.post("/api/auth/login",
                    json={"email": ADMIN, "password": "Password123"})
    assert r.status_code == 200, r.text
    assert r.json()["user"]["role"] == "admin"
    for email, password in ((ADMIN, "WrongPass1"),
                            ("nobody@example.com", "Password123")):
        r = client.post("/api/auth/login",
                        json={"email": email, "password": password})
        assert r.status_code == 401
        assert r.json()["detail"] == "邮箱或密码不正确"


def test_admin_create_user_and_non_admin_forbidden():
    admin_h = {"Authorization": f"Bearer {globals()['ADMIN_TOKEN']}"}
    r = client.post("/api/admin/users",
                    json={"email": "user2@example.com", "password": "Password123"},
                    headers=admin_h)
    assert r.status_code == 201, r.text
    assert r.json()["role"] == "user"
    # Duplicate email.
    r = client.post("/api/admin/users",
                    json={"email": "user2@example.com", "password": "Password123"},
                    headers=admin_h)
    assert r.status_code == 409
    # Normal user can log in but cannot create users.
    r = client.post("/api/auth/login",
                    json={"email": "user2@example.com", "password": "Password123"})
    assert r.status_code == 200
    user_h = {"Authorization": f"Bearer {r.json()['token']}"}
    r = client.post("/api/admin/users",
                    json={"email": "user3@example.com", "password": "Password123"},
                    headers=user_h)
    assert r.status_code == 403
    # No token at all.
    r = client.post("/api/admin/users",
                    json={"email": "user3@example.com", "password": "Password123"})
    assert r.status_code == 401
    # Bad email format.
    r = client.post("/api/admin/users",
                    json={"email": "not-an-email", "password": "Password123"},
                    headers=admin_h)
    assert r.status_code == 400
