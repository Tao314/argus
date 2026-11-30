"""Email verification codes, mirroring fund-valuation's mechanism.

SMTP config comes from environment variables only (never committed, never
hard-coded): SMTP_HOST / SMTP_PORT / SMTP_USER / SMTP_PASS / SMTP_FROM.
EMAIL_AUTH=1 enables real SMTP sending; otherwise, or when SMTP_HOST is
empty, the app runs in LOG MODE: the code is written to the server log
instead of being emailed, so the flow stays testable before real SMTP is
configured. Codes are never logged when real SMTP is configured.

Rules (Tristan 2026-11-30): 6-digit code, 10 min TTL, 60 s cooldown,
10 sends per email per day, max 5 verify attempts, code stored only as
SHA-256 hash (same email:purpose:code construction as fund).
"""
import hashlib
import logging
import os
import re
import secrets
import smtplib
from datetime import datetime, timedelta, timezone
from email.message import EmailMessage

from sqlalchemy.orm import Session

from .models import EmailCode, EmailCodeLog

logger = logging.getLogger("argus.email")

EMAIL_AUTH = os.environ.get("EMAIL_AUTH", "0").strip() == "1"
SMTP_HOST = os.environ.get("SMTP_HOST", "").strip()
SMTP_PORT = int(os.environ.get("SMTP_PORT", "465") or 465)
SMTP_USER = os.environ.get("SMTP_USER", "").strip()
SMTP_PASS = os.environ.get("SMTP_PASS", "")
SMTP_FROM = os.environ.get("SMTP_FROM", "").strip() or SMTP_USER
_smtp_ssl_env = os.environ.get("SMTP_SSL", "").strip()
SMTP_SSL = (_smtp_ssl_env == "1") if _smtp_ssl_env else (SMTP_PORT == 465)

CODE_TTL = timedelta(minutes=10)
CODE_COOLDOWN = timedelta(seconds=60)
CODE_DAILY_MAX = 10
CODE_MAX_ATTEMPTS = 5

EMAIL_RE = re.compile(r"^[^@\s]+@[^@\s]+\.[^@\s]+$")

CODE_TOO_SOON = "send too soon"
CODE_DAILY_LIMIT = "daily limit reached"
CODE_NOT_FOUND = "code not found or expired"
CODE_EXPIRED = "code expired"
CODE_TOO_MANY_ATTEMPTS = "too many attempts"
CODE_WRONG = "wrong code"


def _aware(dt: datetime) -> datetime:
    """SQLite returns naive datetimes for timezone-aware columns."""
    return dt if dt.tzinfo is not None else dt.replace(tzinfo=timezone.utc)


def norm_email(email: str) -> str | None:
    email = (email or "").strip().lower()
    return email if EMAIL_RE.match(email) else None


def _code_hash(email: str, purpose: str, code: str) -> str:
    return hashlib.sha256(f"{email}:{purpose}:{code}".encode()).hexdigest()


def _send_code_mail(email: str, purpose: str, code: str) -> None:
    """Real SMTP only when EMAIL_AUTH=1 and SMTP is configured; otherwise
    log mode (code in log, so the flow is testable without SMTP)."""
    if not EMAIL_AUTH or not SMTP_HOST:
        logger.warning("[email-code] to=%s purpose=%s code=%s (log mode)",
                       email, purpose, code)
        return
    msg = EmailMessage()
    msg["Subject"] = "\u3010Argus \u767e\u773c\u3011\u9a8c\u8bc1\u7801"
    msg["From"] = SMTP_FROM
    msg["To"] = email
    msg.set_content(
        f"\u60a8\u7684\u9a8c\u8bc1\u7801\u662f\uff1a{code}\n\n"
        "\u9a8c\u8bc1\u7801 10 \u5206\u949f\u5185\u6709\u6548\uff0c\u8bf7\u52ff\u6cc4\u9732\u7ed9\u4ed6\u4eba\u3002\n"
        "\u5982\u975e\u672c\u4eba\u64cd\u4f5c\uff0c\u8bf7\u5ffd\u7565\u672c\u90ae\u4ef6\u3002\n"
    )
    if SMTP_SSL:
        with smtplib.SMTP_SSL(SMTP_HOST, SMTP_PORT, timeout=15) as s:
            if SMTP_USER:
                s.login(SMTP_USER, SMTP_PASS)
            s.send_message(msg)
    else:
        with smtplib.SMTP(SMTP_HOST, SMTP_PORT, timeout=15) as s:
            s.starttls()
            if SMTP_USER:
                s.login(SMTP_USER, SMTP_PASS)
            s.send_message(msg)


def issue_code(db: Session, tenant: str, email: str, purpose: str) -> str | None:
    """Rate-limit, generate, store and send a fresh code (replaces the old
    one). Returns None on success, or an error key on rate-limit failure."""
    now = datetime.now(timezone.utc)
    row = db.query(EmailCode).filter_by(
        tenant_id=tenant, email=email, purpose=purpose).one_or_none()
    if row and now - _aware(row.created_at) < CODE_COOLDOWN:
        return CODE_TOO_SOON
    day_start = now.replace(hour=0, minute=0, second=0, microsecond=0)
    sent_today = db.query(EmailCodeLog).filter(
        EmailCodeLog.tenant_id == tenant, EmailCodeLog.email == email,
        EmailCodeLog.sent_at >= day_start).count()
    if sent_today >= CODE_DAILY_MAX:
        return CODE_DAILY_LIMIT
    code = f"{secrets.randbelow(1_000_000):06d}"
    if row is None:
        row = EmailCode(tenant_id=tenant, email=email, purpose=purpose)
        db.add(row)
    row.code_hash = _code_hash(email, purpose, code)
    row.expires_at = now + CODE_TTL
    row.attempts = 0
    row.created_at = now
    db.add(EmailCodeLog(tenant_id=tenant, email=email, purpose=purpose,
                        sent_at=now))
    db.commit()
    try:
        _send_code_mail(email, purpose, code)
    except Exception:
        logger.exception("email code send failed")
        db.delete(row)
        db.query(EmailCodeLog).filter(
            EmailCodeLog.tenant_id == tenant, EmailCodeLog.email == email,
            EmailCodeLog.purpose == purpose).order_by(
            EmailCodeLog.id.desc()).limit(1).delete(synchronize_session=False)
        db.commit()
        raise
    return None


def verify_code(db: Session, tenant: str, email: str, purpose: str,
                code: str) -> str | None:
    """Verify a code; success consumes (deletes) it. Returns None on
    success, or an error key. Wrong attempts are committed immediately."""
    code = (code or "").strip()
    row = db.query(EmailCode).filter_by(
        tenant_id=tenant, email=email, purpose=purpose).one_or_none()
    if row is None:
        return CODE_NOT_FOUND
    now = datetime.now(timezone.utc)
    if now > _aware(row.expires_at):
        db.delete(row)
        db.commit()
        return CODE_EXPIRED
    if row.attempts >= CODE_MAX_ATTEMPTS:
        db.delete(row)
        db.commit()
        return CODE_TOO_MANY_ATTEMPTS
    if not secrets.compare_digest(_code_hash(email, purpose, code),
                                  row.code_hash):
        row.attempts += 1
        if row.attempts >= CODE_MAX_ATTEMPTS:
            db.delete(row)
        db.commit()
        return CODE_WRONG
    db.delete(row)
    db.commit()
    return None
