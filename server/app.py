"""Argus centre: FastAPI + SQLite. All queries filter tenant_id (default)."""
import os
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import asynccontextmanager
from datetime import datetime, timedelta, timezone
from pathlib import Path
from fastapi import Depends, FastAPI, Header, HTTPException, Request
from fastapi.responses import FileResponse, PlainTextResponse
from fastapi.staticfiles import StaticFiles
from sqlalchemy import select
from sqlalchemy.orm import Session

from .db import Base, engine, get_session
from .email_codes import (
    CODE_DAILY_LIMIT, CODE_TOO_SOON,
    issue_code, norm_email, verify_code,
)
from .models import (
    DEFAULT_TENANT, DiskPoint, Host, MetricBatch, MetricPoint, ProcessPoint,
    Setting, User, UserSession,
)
from .schemas import (
    AdminCreateUserRequest, ChangeEmailRequest, ChangePasswordRequest,
    HostCreate, HostRegistered, HostRename, IntervalSettings,
    LoginRequest, RegisterRequest, SendCodeRequest, SystemSettings,
    SystemSettingsUpdate, TokenOut, UserOut,
    ReportBatch,
)
from .settings import get_intervals, set_intervals, validate_intervals
from .security import (
    hash_password, install_command, new_agent_id, new_token, token_hash,
    token_matches, verify_password, public_centre_url,
)
from .system_settings import (
    find_public_tenant, get_public_token, get_system_settings,
    set_public_token, set_system_settings, validate_system_update,
)
from .status import (
    STATUS_ORDER, compute_status, is_excluded_disk_mount, p95,
    sanitize_rate_mbps, summarize,
)
from .version import APP_VERSION, get_desired_agent_version, rollout_percent

SESSION_TTL = timedelta(days=30)
_GENERIC_LOGIN_FAIL = "邮箱或密码不正确"


def _iso_utc(dt):
    """Serialize a datetime as ISO-8601 with an explicit UTC offset.

    SQLite drops tzinfo on read, so a value read back is naive UTC
    without a marker; a naive ISO string makes the browser parse it
    as local time and Last Seen drifts by the UTC offset (live showed
    "8 小时前" on hosts that had just reported, in CST = UTC+8).
    Same fix as compute_status's naive handling and the history
    endpoint's trailing "Z" — applied here to every ORM-serialized
    timestamp the frontend consumes."""
    if dt is None:
        return None
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.isoformat()


def _desired_version_for(agent_id: str, agent_version: str) -> str:
    """Desired Agent version for one host, with stable-hash grayscale.

    Rollout percent comes from ARGUS_ROLLOUT_PERCENT (default 100). The
    hash is SHA-256(agent_id) so the same host always gets the same
    answer; hosts outside this round are told to stay on their current
    version (their own reported version, or the desired one when they
    reported nothing usable)."""
    desired = get_desired_agent_version()
    pct = rollout_percent()
    if pct >= 100:
        return desired
    if pct <= 0:
        return agent_version or desired
    import hashlib
    bucket = int(hashlib.sha256(agent_id.encode()).hexdigest()[:8], 16) % 100
    return desired if bucket < pct else (agent_version or desired)


def _user_out(user: User) -> UserOut:
    return UserOut(id=user.id, email=user.email, role=user.role,
                   created_at=user.created_at)


def _create_session(db: Session, tenant: str, user: User) -> str:
    token = new_token()
    db.add(UserSession(tenant_id=tenant, user_id=user.id,
                       token_hash=token_hash(token),
                       expires_at=datetime.now(timezone.utc) + SESSION_TTL))
    db.commit()
    return token


def _registration_open(db: Session, tenant: str) -> bool:
    return db.query(User).filter_by(tenant_id=tenant).count() == 0


def _current_user(authorization: str | None = Header(default=None),
                  db: Session = Depends(get_session),
                  x_tenant_id: str | None = Header(default=None)) -> User:
    if not authorization or not authorization.startswith("Bearer "):
        raise HTTPException(status_code=401, detail="未登录")
    tenant = _tenant(x_tenant_id)
    token = authorization[len("Bearer "):].strip()
    session = db.query(UserSession).filter_by(
        tenant_id=tenant, token_hash=token_hash(token)).one_or_none()
    if session is None:
        raise HTTPException(status_code=401, detail="未登录")
    # SQLite returns naive datetimes for timezone-aware columns.
    expires = session.expires_at
    if expires.tzinfo is None:
        expires = expires.replace(tzinfo=timezone.utc)
    if expires < datetime.now(timezone.utc):
        raise HTTPException(status_code=401, detail="未登录")
    user = db.get(User, session.user_id)
    if user is None or not user.is_active:
        raise HTTPException(status_code=401, detail="未登录")
    return user


def _require_admin(user: User = Depends(_current_user)) -> User:
    if user.role != "admin":
        raise HTTPException(status_code=403, detail="需要管理员权限")
    return user


def _optional_user(authorization: str | None = Header(default=None),
                   db: Session = Depends(get_session),
                   x_tenant_id: str | None = Header(default=None)) -> User | None:
    """Logged-in user, or None when no (valid) token is presented.
    Never raises: used by endpoints that serve both authed and
    anonymous purposes (send-code)."""
    if not authorization or not authorization.startswith("Bearer "):
        return None
    try:
        return _current_user(authorization, db, x_tenant_id)
    except HTTPException:
        return None

@asynccontextmanager
async def _lifespan(_app):
    Base.metadata.create_all(bind=engine)
    _ensure_host_lifecycle_columns()
    yield


def _ensure_host_lifecycle_columns():
    """No Alembic yet: add columns missing from pre-existing tables.
    Idempotent; create_all already handles fresh databases."""
    from sqlalchemy import text
    with engine.begin() as conn:
        existing = {row[1] for row in conn.execute(text("PRAGMA table_info(hosts)"))}
        for col, ddl in (
            ("deleted", "ALTER TABLE hosts ADD COLUMN deleted BOOLEAN NOT NULL DEFAULT 0"),
            ("deleted_at", "ALTER TABLE hosts ADD COLUMN deleted_at DATETIME"),
            ("cleanup_confirmed", "ALTER TABLE hosts ADD COLUMN cleanup_confirmed BOOLEAN NOT NULL DEFAULT 0"),
            ("upgrade_status", "ALTER TABLE hosts ADD COLUMN upgrade_status VARCHAR(64) NOT NULL DEFAULT ''"),
            ("hostname", "ALTER TABLE hosts ADD COLUMN hostname VARCHAR(128) NOT NULL DEFAULT ''"),
            ("cpu_model", "ALTER TABLE hosts ADD COLUMN cpu_model VARCHAR(128) NOT NULL DEFAULT ''"),
            ("cpu_cores", "ALTER TABLE hosts ADD COLUMN cpu_cores INTEGER NOT NULL DEFAULT 0"),
            ("cpu_threads", "ALTER TABLE hosts ADD COLUMN cpu_threads INTEGER NOT NULL DEFAULT 0"),
            ("cpu_mhz", "ALTER TABLE hosts ADD COLUMN cpu_mhz FLOAT NOT NULL DEFAULT 0"),
            ("swap_total_gb", "ALTER TABLE hosts ADD COLUMN swap_total_gb FLOAT NOT NULL DEFAULT 0"),
            ("last_report_ip", "ALTER TABLE hosts ADD COLUMN last_report_ip VARCHAR(64) NOT NULL DEFAULT ''"),
        ):
            if col not in existing:
                conn.execute(text(ddl))
        existing_mp = {row[1] for row in conn.execute(text("PRAGMA table_info(metric_points)"))}
        for col, ddl in (
            ("cpu_user_pct", "ALTER TABLE metric_points ADD COLUMN cpu_user_pct FLOAT"),
            ("cpu_system_pct", "ALTER TABLE metric_points ADD COLUMN cpu_system_pct FLOAT"),
        ):
            if col not in existing_mp:
                conn.execute(text(ddl))
        # Composite indexes for the history hot path (2026-12-01: detail
        # range switching was seconds slow on month-scale data without
        # them). create_all only creates indexes for new tables, so
        # deployed databases need these explicitly; IF NOT EXISTS
        # keeps the startup idempotent.
        for ddl in (
            "CREATE INDEX IF NOT EXISTS ix_metric_points_tenant_host_ts"
            " ON metric_points (tenant_id, host_id, ts)",
            "CREATE INDEX IF NOT EXISTS ix_disk_points_tenant_host_ts"
            " ON disk_points (tenant_id, host_id, ts)",
            "CREATE INDEX IF NOT EXISTS ix_metric_batches_tenant_host_received"
            " ON metric_batches (tenant_id, host_id, received_at)",
            "CREATE INDEX IF NOT EXISTS ix_metric_points_tenant_host_batch_ts"
            " ON metric_points (tenant_id, host_id, batch_id, ts)",
            "CREATE INDEX IF NOT EXISTS ix_disk_points_tenant_host_batch_ts"
            " ON disk_points (tenant_id, host_id, batch_id, ts)",
        ):
            conn.execute(text(ddl))


app = FastAPI(title="Argus", version=APP_VERSION, lifespan=_lifespan)


def _tenant(x_tenant_id: str | None) -> str:
    return x_tenant_id or DEFAULT_TENANT


def _get_host(db: Session, tenant: str, agent_id: str) -> Host:
    host = db.execute(
        select(Host).where(Host.tenant_id == tenant, Host.agent_id == agent_id)
    ).scalar_one_or_none()
    if host is None:
        raise HTTPException(status_code=404, detail="host not found")
    return host


@app.get("/health")
def health():
    return {"ok": True}


@app.get("/api/version")
def version():
    return {"version": APP_VERSION}


@app.post("/api/auth/send-code")
def send_code(body: SendCodeRequest, db: Session = Depends(get_session),
              x_tenant_id: str | None = Header(default=None),
              user: User | None = Depends(_optional_user)):
    tenant = _tenant(x_tenant_id)
    if body.purpose == "change-email":
        # New-email verification: only for a logged-in user, and the
        # new address must not already belong to another user here.
        if user is None:
            raise HTTPException(status_code=401, detail="未登录")
        email = norm_email(body.email)
        if email is None:
            raise HTTPException(status_code=400, detail="邮箱格式不正确")
        if email == user.email:
            raise HTTPException(status_code=400, detail="新邮箱与当前邮箱相同")
        taken = db.query(User).filter_by(tenant_id=tenant, email=email).one_or_none()
        if taken is not None:
            raise HTTPException(status_code=409, detail="该邮箱已被使用")
    elif body.purpose == "register":
        if not _registration_open(db, tenant):
            raise HTTPException(status_code=403, detail="注册已关闭")
        email = norm_email(body.email)
        if email is None:
            raise HTTPException(status_code=400, detail="邮箱格式不正确")
    else:
        raise HTTPException(status_code=400, detail="不支持的用途")
    try:
        err = issue_code(db, tenant, email, body.purpose)
    except Exception:
        raise HTTPException(status_code=502, detail="邮件发送失败，请稍后重试")
    if err == CODE_TOO_SOON:
        raise HTTPException(status_code=429, detail="发送太频繁，请稍后再试")
    if err == CODE_DAILY_LIMIT:
        raise HTTPException(status_code=429, detail="今日验证码发送次数已达上限，请明天再试")
    return {"sent": True}


@app.post("/api/auth/register", response_model=TokenOut, status_code=201)
def register(body: RegisterRequest, db: Session = Depends(get_session),
             x_tenant_id: str | None = Header(default=None)):
    tenant = _tenant(x_tenant_id)
    if not _registration_open(db, tenant):
        raise HTTPException(status_code=403, detail="注册已关闭")
    email = norm_email(body.email)
    if email is None:
        raise HTTPException(status_code=400, detail="邮箱格式不正确")
    err = verify_code(db, tenant, email, "register", body.code)
    if err is not None:
        detail = {
            "code not found or expired": "验证码不存在或已失效，请重新获取",
            "code expired": "验证码已过期，请重新获取",
            "too many attempts": "验证码错误次数过多，请重新获取",
            "wrong code": "验证码不正确",
        }.get(err, "验证码不正确")
        raise HTTPException(status_code=400, detail=detail)
    # First user of the tenant is admin by definition.
    user = User(tenant_id=tenant, email=email,
                password_hash=hash_password(body.password), role="admin")
    db.add(user)
    db.commit()
    db.refresh(user)
    return TokenOut(token=_create_session(db, tenant, user),
                    user=_user_out(user))


@app.post("/api/auth/login", response_model=TokenOut)
def login(body: LoginRequest, db: Session = Depends(get_session),
          x_tenant_id: str | None = Header(default=None)):
    tenant = _tenant(x_tenant_id)
    email = norm_email(body.email)
    user = db.query(User).filter_by(tenant_id=tenant, email=email).one_or_none() \
        if email else None
    if user is None or not user.is_active \
            or not verify_password(body.password, user.password_hash):
        # Same message whether the email exists or not.
        raise HTTPException(status_code=401, detail=_GENERIC_LOGIN_FAIL)
    return TokenOut(token=_create_session(db, tenant, user),
                    user=_user_out(user))


@app.get("/api/auth/me", response_model=UserOut)
def me(user: User = Depends(_current_user)):
    return _user_out(user)


@app.post("/api/auth/change-password")
def change_password(body: ChangePasswordRequest,
                    db: Session = Depends(get_session),
                    user: User = Depends(_current_user),
                    authorization: str | None = Header(default=None)):
    """Change my password: current password must match. Other sessions
    of this user are revoked (the caller keeps theirs)."""
    if not verify_password(body.current_password, user.password_hash):
        raise HTTPException(status_code=401, detail="当前密码不正确")
    user.password_hash = hash_password(body.new_password)
    # Revoke every other session; keep the one making this call.
    current_hash = ""
    if authorization and authorization.startswith("Bearer "):
        current_hash = token_hash(authorization[len("Bearer "):].strip())
    db.query(UserSession).filter(
        UserSession.user_id == user.id,
        UserSession.token_hash != current_hash).delete(synchronize_session=False)
    db.commit()
    return {"ok": True}


@app.post("/api/auth/change-email", response_model=UserOut)
def change_email(body: ChangeEmailRequest,
                 db: Session = Depends(get_session),
                 user: User = Depends(_current_user)):
    """Change my email after verifying a code sent to the NEW address
    (purpose "change-email", same email_codes mechanism as register).
    Sessions stay valid: they are keyed by token, not by email."""
    tenant = user.tenant_id
    email = norm_email(body.new_email)
    if email is None:
        raise HTTPException(status_code=400, detail="邮箱格式不正确")
    if email == user.email:
        raise HTTPException(status_code=400, detail="新邮箱与当前邮箱相同")
    taken = db.query(User).filter_by(tenant_id=tenant, email=email).one_or_none()
    if taken is not None:
        raise HTTPException(status_code=409, detail="该邮箱已被使用")
    err = verify_code(db, tenant, email, "change-email", body.code)
    if err is not None:
        detail = {
            "code not found or expired": "验证码不存在或已失效，请重新获取",
            "code expired": "验证码已过期，请重新获取",
            "too many attempts": "验证码错误次数过多，请重新获取",
            "wrong code": "验证码不正确",
        }.get(err, "验证码不正确")
        raise HTTPException(status_code=400, detail=detail)
    user.email = email
    db.commit()
    db.refresh(user)
    return _user_out(user)


@app.post("/api/admin/users", response_model=UserOut, status_code=201)
def admin_create_user(body: AdminCreateUserRequest,
                      db: Session = Depends(get_session),
                      admin: User = Depends(_require_admin),
                      x_tenant_id: str | None = Header(default=None)):
    tenant = _tenant(x_tenant_id)
    email = norm_email(body.email)
    if email is None:
        raise HTTPException(status_code=400, detail="邮箱格式不正确")
    if body.role not in ("user", "admin"):
        raise HTTPException(status_code=400, detail="角色不正确")
    if db.query(User).filter_by(tenant_id=tenant, email=email).one_or_none():
        raise HTTPException(status_code=409, detail="邮箱已存在")
    user = User(tenant_id=tenant, email=email,
                password_hash=hash_password(body.password), role=body.role)
    db.add(user)
    db.commit()
    db.refresh(user)
    return _user_out(user)


@app.get("/api/settings/intervals", response_model=IntervalSettings)
def get_interval_settings(db: Session = Depends(get_session),
                          user: User = Depends(_current_user),
                          x_tenant_id: str | None = Header(default=None)):
    """Global Agent intervals (any logged-in user can read)."""
    sample, report = get_intervals(db, _tenant(x_tenant_id))
    return IntervalSettings(sample_interval_sec=sample,
                            report_interval_sec=report)


@app.put("/api/settings/intervals", response_model=IntervalSettings)
def put_interval_settings(body: IntervalSettings,
                          db: Session = Depends(get_session),
                          admin: User = Depends(_require_admin),
                          x_tenant_id: str | None = Header(default=None)):
    """Set the global Agent intervals (admin only). Agents pick the new
    values up in their next report response; illegal values are
    rejected with a reason, never stored."""
    err = validate_intervals(body.sample_interval_sec, body.report_interval_sec)
    if err is not None:
        raise HTTPException(status_code=400, detail=err)
    set_intervals(db, _tenant(x_tenant_id),
                  body.sample_interval_sec, body.report_interval_sec)
    return body


def _system_settings_out(db: Session, tenant: str, request: Request) -> SystemSettings:
    """Effective system settings + the public URL (only while the
    public page is enabled; the token itself is never returned)."""
    values = get_system_settings(db, tenant)
    url = None
    if values["public_enabled"] and get_public_token(db, tenant):
        url = public_centre_url(request) + "/public/" + get_public_token(db, tenant)
    return SystemSettings(**values, public_url=url)


@app.get("/api/settings/system", response_model=SystemSettings)
def get_system_settings_endpoint(request: Request,
                                 db: Session = Depends(get_session),
                                 user: User = Depends(_current_user),
                                 x_tenant_id: str | None = Header(default=None)):
    """Tenant system settings (any logged-in user can read)."""
    return _system_settings_out(db, _tenant(x_tenant_id), request)


@app.put("/api/settings/system", response_model=SystemSettings)
def put_system_settings(body: SystemSettingsUpdate,
                        request: Request,
                        db: Session = Depends(get_session),
                        admin: User = Depends(_require_admin),
                        x_tenant_id: str | None = Header(default=None)):
    """Update tenant system settings (admin only). Partial: only the
    fields present are changed; illegal values are rejected, never
    stored. Enabling the public page mints its token on first use;
    disabling it makes the old link stop working at once.

    CONFIG STORAGE ONLY: alert conditions and monitoring toggles are
    stored here, but the alert-evaluation engine and the Agent-side
    toggles are not implemented yet — nothing here executes an alert."""
    tenant = _tenant(x_tenant_id)
    patch = body.model_dump(exclude_unset=True)
    current = get_system_settings(db, tenant)
    err = validate_system_update(patch, current)
    if err is not None:
        raise HTTPException(status_code=400, detail=err)
    if patch.get("public_enabled") is True and not get_public_token(db, tenant):
        import secrets as _secrets
        set_public_token(db, tenant, _secrets.token_hex(16))
    set_system_settings(db, tenant, patch)
    return _system_settings_out(db, tenant, request)


@app.post("/api/settings/system/public/regenerate", response_model=SystemSettings)
def regenerate_public_token(request: Request,
                            db: Session = Depends(get_session),
                            admin: User = Depends(_require_admin),
                            x_tenant_id: str | None = Header(default=None)):
    """Mint a fresh public-page token; the old link stops working at
    once. Only while the public page is enabled."""
    import secrets as _secrets
    tenant = _tenant(x_tenant_id)
    if not get_system_settings(db, tenant)["public_enabled"]:
        raise HTTPException(status_code=400, detail="公开状态页未开启")
    set_public_token(db, tenant, _secrets.token_hex(16))
    return _system_settings_out(db, tenant, request)


@app.post("/api/hosts", response_model=HostRegistered, status_code=201)
def register_host(body: HostCreate, request: Request,
                  db: Session = Depends(get_session),
                  x_tenant_id: str | None = Header(default=None)):
    tenant = _tenant(x_tenant_id)
    agent_id, token = new_agent_id(), new_token()
    host = Host(tenant_id=tenant, agent_id=agent_id, name=body.name,
                os=body.os, arch=body.arch, cpu_cores=body.cpu_cores,
                mem_total_gb=body.mem_total_gb,
                metric_scope=body.metric_scope if body.metric_scope in ("host", "container") else "host",
                bootstrap_token_hash=token_hash(token))
    db.add(host)
    db.commit()
    return HostRegistered(agent_id=agent_id, name=body.name,
                          bootstrap_token=token,
                          install_command=install_command(agent_id, token,
                                                          request))


def _authenticate(host: Host, token: str) -> str | None:
    """Bootstrap token: one-time, consumed on first report, returns a new
    persistent agent token. Agent token: used for later reports."""
    if not host.bootstrap_used and token_matches(token, host.bootstrap_token_hash):
        new = new_token()
        host.bootstrap_used = True
        host.agent_token_hash = token_hash(new)
        return new
    if token_matches(token, host.agent_token_hash):
        return None
    raise HTTPException(status_code=401, detail="bad token")


@app.post("/api/hosts/{agent_id}/report")
def report(agent_id: str, body: ReportBatch, request: Request,
           db: Session = Depends(get_session),
           x_agent_token: str = Header(default=""),
           x_tenant_id: str | None = Header(default=None)):
    tenant = _tenant(x_tenant_id)
    host = _get_host(db, tenant, agent_id)
    issued = _authenticate(host, x_agent_token)
    # Effective global intervals: the Agent applies them on its next
    # report (and persists them locally). Sent on every response, even
    # for deleted / duplicate reports.
    sample_sec, report_sec = get_intervals(db, tenant)
    if host.deleted:
        # Deleted host: no points stored, tell the Agent to self-delete.
        db.commit()  # persist any bootstrap consumption above
        return {"accepted": False, "duplicate": False, "points_stored": 0,
                "agent_token": issued, "desired_version": _desired_version_for(agent_id, body.agent_version),
                "sample_interval_sec": sample_sec, "report_interval_sec": report_sec,
                "action": "delete"}
    existing = db.execute(
        select(MetricBatch).where(MetricBatch.tenant_id == tenant,
                                  MetricBatch.host_id == host.id,
                                  MetricBatch.batch_id == body.batch_id)
    ).scalar_one_or_none()
    if existing is not None:
        db.commit()  # persist bootstrap consumption, not the duplicate points
        return {"accepted": True, "duplicate": True, "points_stored": 0,
                "agent_token": issued, "desired_version": _desired_version_for(agent_id, body.agent_version),
                "sample_interval_sec": sample_sec, "report_interval_sec": report_sec,
                "action": "none"}
    now = datetime.now(timezone.utc)
    db.add(MetricBatch(tenant_id=tenant, host_id=host.id,
                       batch_id=body.batch_id, point_count=len(body.points)))
    stored = 0
    for point in body.points:
        # Snap / squashfs 只读镜像挂载不计入磁盘：总览磁盘百分比、
        # 详情页磁盘图表、历史数据都从这里来，入库前滤掉三处就一致；
        # 只剩这类挂载时 disks 为空，磁盘就是 None（前端显示 N/A），
        # 不造 0。
        disks = [d for d in point.disks
                 if not is_excluded_disk_mount(d.mount)]
        worst = None
        if disks:
            worst = max(disks, key=lambda d: d.pct)
        db.add(MetricPoint(
            tenant_id=tenant, host_id=host.id, batch_id=body.batch_id,
            ts=point.ts, cpu_pct=point.cpu_pct,
            cpu_user_pct=point.cpu_user_pct,
            cpu_system_pct=point.cpu_system_pct,
            mem_pct=point.mem_pct,
            mem_used_gb=point.mem_used_gb, swap_pct=point.swap_pct,
            load1=point.load1, load5=point.load5, load15=point.load15,
            steal_pct=point.steal_pct, iowait_pct=point.iowait_pct,
            # Counter-derived rates pass a plausibility ceiling at
            # ingest: an old Agent whose interface counters dropped
            # reports a uint64-underflow rate (~1e13 Mbps); store
            # None for that field instead of poisoning history.
            net_rx_mbps=sanitize_rate_mbps(point.net_rx_mbps),
            net_tx_mbps=sanitize_rate_mbps(point.net_tx_mbps),
            disk_read_mbps=sanitize_rate_mbps(point.disk_read_mbps),
            disk_write_mbps=sanitize_rate_mbps(point.disk_write_mbps),
            ping_ms=point.ping_ms, ping_loss_pct=point.ping_loss_pct,
            uptime_sec=point.uptime_sec,
            disk_mount=worst.mount if worst else None,
            disk_pct=worst.pct if worst else None,
            disk_used_gb=worst.used_gb if worst else None,
            disk_total_gb=worst.total_gb if worst else None))
        for disk in disks:
            db.add(DiskPoint(tenant_id=tenant, host_id=host.id,
                             batch_id=body.batch_id, ts=point.ts,
                             mount=disk.mount, pct=disk.pct,
                             used_gb=disk.used_gb, total_gb=disk.total_gb))
        stored += 1
    for proc in body.processes:
        ts = body.points[-1].ts if body.points else now
        db.add(ProcessPoint(tenant_id=tenant, host_id=host.id,
                            batch_id=body.batch_id, ts=ts, pid=proc.pid,
                            name=proc.name, cpu_pct=proc.cpu_pct, mem_mb=proc.mem_mb))
    host.last_report_at = now
    host.agent_version = body.agent_version or host.agent_version
    # Address this report came from: first X-Forwarded-For hop (our own
    # nginx sets it), else the direct peer. Shown as the host's IP.
    xff = request.headers.get("x-forwarded-for", "")
    host.last_report_ip = (xff.split(",")[0].strip()
                           if xff else (request.client.host if request.client else "")) or host.last_report_ip
    # Static host facts (an older Agent sends none; keep the old values).
    if body.host_info is not None:
        hi = body.host_info
        host.hostname = hi.hostname or host.hostname
        host.cpu_model = hi.cpu_model or host.cpu_model
        host.cpu_cores = hi.cpu_cores or host.cpu_cores
        host.cpu_threads = hi.cpu_threads or host.cpu_threads
        host.cpu_mhz = hi.cpu_mhz or host.cpu_mhz
        host.mem_total_gb = hi.mem_total_gb or host.mem_total_gb
        host.swap_total_gb = hi.swap_total_gb or host.swap_total_gb
    # Remember the intervals this host was told to use, so the offline
    # threshold (3 x report interval) follows the global setting.
    host.sample_interval_sec = sample_sec
    host.report_interval_sec = report_sec
    if body.upgrade_status.startswith("upgrade_failed:"):
        # The Agent rolled back after a bad upgrade; keep the event so
        # the operator can see it in the host list/detail.
        host.upgrade_status = body.upgrade_status
    host.restart_count = body.restart_count
    host.spool_backlog = body.spool_backlog
    db.commit()
    return {"accepted": True, "duplicate": False, "points_stored": stored,
            "agent_token": issued, "desired_version": _desired_version_for(agent_id, body.agent_version),
            "sample_interval_sec": sample_sec, "report_interval_sec": report_sec,
            "action": "none"}


@app.post("/api/hosts/{agent_id}/reissue-install", response_model=HostRegistered)
def reissue_install(agent_id: str, request: Request,
                    db: Session = Depends(get_session),
                    user: User = Depends(_current_user),
                    x_tenant_id: str | None = Header(default=None)):
    """Re-issue the install command for a host: a fresh one-time bootstrap
    token (the old bootstrap AND persistent tokens stop working at once);
    agent_id stays the same, centre address is auto-detected as usual."""
    tenant = _tenant(x_tenant_id)
    host = _get_host(db, tenant, agent_id)
    if host.deleted:
        raise HTTPException(status_code=404, detail="host not found")
    token = new_token()
    host.bootstrap_token_hash = token_hash(token)
    host.bootstrap_used = False
    host.agent_token_hash = ""
    db.commit()
    return HostRegistered(agent_id=host.agent_id, name=host.name,
                          bootstrap_token=token,
                          install_command=install_command(host.agent_id, token,
                                                          request))


@app.put("/api/hosts/{agent_id}")
def rename_host(agent_id: str, body: HostRename,
                db: Session = Depends(get_session),
                user: User = Depends(_current_user),
                x_tenant_id: str | None = Header(default=None)):
    """Rename a host (login required). Only the display name changes;
    agent_id, tokens and history are untouched."""
    tenant = _tenant(x_tenant_id)
    host = _get_host(db, tenant, agent_id)
    if host.deleted:
        raise HTTPException(status_code=404, detail="host not found")
    host.name = body.name.strip()
    db.commit()
    return {"agent_id": host.agent_id, "name": host.name}


@app.delete("/api/hosts/{agent_id}")
def delete_host(agent_id: str, db: Session = Depends(get_session),
                user: User = Depends(_current_user),
                x_tenant_id: str | None = Header(default=None)):
    """Soft-delete a host. The row and its last-known data are kept for
    reference; the Agent self-deletes when it next reports. Unknown ids
    and already-deleted hosts return the exact same response, so the
    endpoint never reveals whether a host exists."""
    tenant = _tenant(x_tenant_id)
    host = db.execute(
        select(Host).where(Host.tenant_id == tenant, Host.agent_id == agent_id)
    ).scalar_one_or_none()
    if host is not None and not host.deleted:
        host.deleted = True
        host.deleted_at = datetime.now(timezone.utc)
        host.cleanup_confirmed = False
        db.commit()
    return {"deleted": True, "agent_id": agent_id}


@app.post("/api/hosts/{agent_id}/cleanup-confirm")
def cleanup_confirm(agent_id: str, db: Session = Depends(get_session),
                    x_agent_token: str = Header(default=""),
                    x_tenant_id: str | None = Header(default=None)):
    """The Agent's last message before self-deleting: confirm it removed
    itself. Idempotent; also returns ok for unknown / not-deleted hosts
    so the endpoint reveals nothing."""
    tenant = _tenant(x_tenant_id)
    host = db.execute(
        select(Host).where(Host.tenant_id == tenant, Host.agent_id == agent_id)
    ).scalar_one_or_none()
    if host is None:
        raise HTTPException(status_code=404, detail="host not found")
    _authenticate(host, x_agent_token)
    if host.deleted and not host.cleanup_confirmed:
        host.cleanup_confirmed = True
        db.commit()
    return {"ok": True}


def _latest_batch_points(db: Session, tenant: str, host_id: int):
    """Points of the host's latest report batch, oldest first (<=12).

    The Agent samples every 10 s but reports once every 2 minutes, so the
    overview only sees a new latest value once every 2 minutes. Returning the
    whole latest batch lets the frontend play the points back one per
    sample interval, so the card looks live between reports. No points
    are invented here: only stored samples, in stored order.

    The latest batch is the most recently *received* one (MetricBatch
    received order), not the one holding the max timestamp: two batches
    can share timestamps, and a spooled re-send must not outrank a
    newer batch."""
    batch = db.execute(
        select(MetricBatch).where(MetricBatch.tenant_id == tenant,
                                  MetricBatch.host_id == host_id)
        .order_by(MetricBatch.received_at.desc(), MetricBatch.id.desc())
        .limit(1)
    ).scalar_one_or_none()
    if batch is None:
        return None, []
    pts = db.execute(
        select(MetricPoint).where(MetricPoint.tenant_id == tenant,
                                  MetricPoint.host_id == host_id,
                                  MetricPoint.batch_id == batch.batch_id)
        .order_by(MetricPoint.ts.asc(), MetricPoint.id.asc()).limit(12)
    ).scalars().all()
    return batch.batch_id, [{
        "ts": _iso_utc(p.ts),
        "cpu_pct": p.cpu_pct, "mem_pct": p.mem_pct,
        "disk_pct": p.disk_pct, "disk_mount": p.disk_mount,
        "net_rx_mbps": p.net_rx_mbps, "net_tx_mbps": p.net_tx_mbps,
        "load1": p.load1, "load5": p.load5, "load15": p.load15,
        "uptime_sec": p.uptime_sec,
        # Swap + disk I/O are stored per sample and shown in the
        # overview's second row; the 1 s playback interpolates them
        # like the other rates (see web/app.js interpPoint).
        "swap_pct": p.swap_pct,
        "disk_read_mbps": p.disk_read_mbps, "disk_write_mbps": p.disk_write_mbps,
        "disk_total_gb": p.disk_total_gb,
    } for p in pts]


@app.get("/api/hosts")
def list_hosts(db: Session = Depends(get_session),
               user: User = Depends(_current_user),
               deleted: bool = False,
               x_tenant_id: str | None = Header(default=None)):
    tenant = _tenant(x_tenant_id)
    now = datetime.now(timezone.utc)
    sample_sec, report_sec = get_intervals(db, tenant)
    hosts = db.execute(
        select(Host).where(Host.tenant_id == tenant,
                           Host.deleted == deleted)
        .order_by(Host.created_at)).scalars().all()
    rows = []
    for host in hosts:
        batch_id, points = _latest_batch_points(db, tenant, host.id)
        # Top processes of the latest batch (per-batch snapshot, not
        # per-sample history): the detail page shows them as-is and
        # refreshes only when a new batch arrives, never interpolates.
        procs = []
        if batch_id:
            procs = [{"pid": p.pid, "name": p.name,
                      "cpu_pct": p.cpu_pct, "mem_mb": p.mem_mb}
                     for p in db.execute(
                         select(ProcessPoint).where(
                             ProcessPoint.tenant_id == tenant,
                             ProcessPoint.host_id == host.id,
                             ProcessPoint.batch_id == batch_id)
                         .order_by(ProcessPoint.cpu_pct.desc())
                     ).scalars().all()]
        # Latest scalars come from the last point of the latest batch,
        # so they always agree with the points being played back.
        latest = points[-1] if points else None
        cpu = latest["cpu_pct"] if latest else None
        mem = latest["mem_pct"] if latest else None
        disk = latest["disk_pct"] if latest else None
        swap = latest["swap_pct"] if latest else None
        disk_read = latest["disk_read_mbps"] if latest else None
        disk_write = latest["disk_write_mbps"] if latest else None
        status = compute_status(host.last_report_at, host.report_interval_sec,
                                cpu, mem, disk, now=now)
        rows.append({
            "agent_id": host.agent_id, "name": host.name, "os": host.os,
            "arch": host.arch, "status": status,
            "metric_scope": host.metric_scope,  # 'container' = local only, never host
            "cpu_pct": cpu, "mem_pct": mem,
            "disk_pct": disk, "disk_mount": latest["disk_mount"] if latest else None,
            "net_rx_mbps": latest["net_rx_mbps"] if latest else None,
            "net_tx_mbps": latest["net_tx_mbps"] if latest else None,
            "load1": latest["load1"] if latest else None,
            "load5": latest["load5"] if latest else None,
            "load15": latest["load15"] if latest else None,
            "uptime_sec": latest["uptime_sec"] if latest else None,
            "agent_version": host.agent_version,
            "upgrade_status": host.upgrade_status,
            # Overview table columns: IP + Swap + disk I/O live in the
            # row / second row; the Agent never reports a total process
            # count or cumulative traffic, so those are not here.
            "last_report_ip": host.last_report_ip or None,
            "swap_pct": swap,
            "disk_read_mbps": disk_read, "disk_write_mbps": disk_write,
            # Expand layer (specs): host-reported once, shown on demand.
            # Missing on old Agents -> None, the frontend omits the item.
            "cpu_cores": host.cpu_cores or None,
            "cpu_model": host.cpu_model or None,
            "mem_total_gb": host.mem_total_gb or None,
            "swap_total_gb": host.swap_total_gb or None,
            "disk_total_gb": latest["disk_total_gb"] if latest else None,
            # Latest batch id + its points, for the overview's 10 s
            # playback. Empty when the host never reported.
            "batch_id": batch_id,
            "points": points,
            "processes": procs,
            "last_report_at": _iso_utc(host.last_report_at),
            "deleted": host.deleted,
            "deleted_at": _iso_utc(host.deleted_at),
            "cleanup_confirmed": host.cleanup_confirmed,
        })
    rows.sort(key=lambda r: (STATUS_ORDER[r["status"]],
                             r["last_report_at"] or ""))
    return {"hosts": rows, "total": len(rows),
            "sample_interval_sec": sample_sec,
            "report_interval_sec": report_sec}


@app.get("/api/hosts/{agent_id}/status")
def host_status(agent_id: str, db: Session = Depends(get_session),
                x_tenant_id: str | None = Header(default=None)):
    """Public per-host liveness probe, for the install script only:
    agent_id / online / last_report_at, the same information the
    public status page shows. No metrics, no tokens, no login. Unknown
    or deleted hosts are 404, so the installer can never mistake
    another host's report for this one's (the old check grepped the
    whole unauthenticated /api/hosts list and matched other hosts)."""
    tenant = _tenant(x_tenant_id)
    host = _get_host(db, tenant, agent_id)
    if host.deleted:
        raise HTTPException(status_code=404, detail="host not found")
    online = compute_status(host.last_report_at, host.report_interval_sec,
                            None, None, None) != "Offline"
    return {"agent_id": host.agent_id, "online": online,
            "last_report_at": _iso_utc(host.last_report_at)}


@app.get("/api/hosts/{agent_id}")
def host_detail(agent_id: str, db: Session = Depends(get_session),
                user: User = Depends(_current_user),
                x_tenant_id: str | None = Header(default=None)):
    tenant = _tenant(x_tenant_id)
    host = _get_host(db, tenant, agent_id)
    if host.deleted:
        # Deleted hosts are gone from the normal detail view; see the
        # deleted list (?deleted=1) instead.
        raise HTTPException(status_code=404, detail="host not found")
    now = datetime.now(timezone.utc)
    points = db.execute(
        select(MetricPoint).where(MetricPoint.tenant_id == tenant,
                                  MetricPoint.host_id == host.id)
        .order_by(MetricPoint.ts.desc()).limit(720)).scalars().all()
    points = list(reversed(points))
    cpu_values = [p.cpu_pct for p in points]
    avg, maximum, latest = summarize(cpu_values)
    latest_point = points[-1] if points else None
    status = compute_status(
        host.last_report_at, host.report_interval_sec,
        latest_point.cpu_pct if latest_point else None,
        latest_point.mem_pct if latest_point else None,
        latest_point.disk_pct if latest_point else None, now=now)
    return {
        "agent_id": host.agent_id, "name": host.name, "os": host.os,
        "arch": host.arch, "status": status,
        "metric_scope": host.metric_scope,
        "agent_version": host.agent_version,
        "upgrade_status": host.upgrade_status,
        "restart_count": host.restart_count, "spool_backlog": host.spool_backlog,
        "last_report_at": _iso_utc(host.last_report_at),
        "last_report_ip": host.last_report_ip or None,
        "host_info": {
            "hostname": host.hostname or None,
            "cpu_model": host.cpu_model or None,
            "cpu_cores": host.cpu_cores or None,
            "cpu_threads": host.cpu_threads or None,
            "cpu_mhz": host.cpu_mhz or None,
            "mem_total_gb": host.mem_total_gb or None,
            "swap_total_gb": host.swap_total_gb or None,
        },
        "cpu": {"avg": avg, "max": maximum, "latest": latest,
                "p95": p95(cpu_values)},
        "latest": {
            "cpu_pct": latest_point.cpu_pct if latest_point else None,
            "mem_pct": latest_point.mem_pct if latest_point else None,
            "disk_pct": latest_point.disk_pct if latest_point else None,
            "disk_mount": latest_point.disk_mount if latest_point else None,
            "load1": latest_point.load1 if latest_point else None,
            "load5": latest_point.load5 if latest_point else None,
            "load15": latest_point.load15 if latest_point else None,
            "uptime_sec": latest_point.uptime_sec if latest_point else None,
        },
    }


# --- history (detail charts) ---
HISTORY_RANGES = {
    "1h": 1 * 3600,
    "3h": 3 * 3600, "6h": 6 * 3600, "12h": 12 * 3600, "24h": 24 * 3600,
    "72h": 72 * 3600, "7d": 7 * 86400, "15d": 15 * 86400, "30d": 30 * 86400,
    "3m": 90 * 86400, "6m": 180 * 86400, "1y": 365 * 86400,
    "3y": 3 * 365 * 86400, "6y": 6 * 365 * 86400,
}
MAX_HISTORY_POINTS = 500
# Every metric the history endpoint serves, in series.
HISTORY_METRICS = (
    "cpu_pct", "cpu_user_pct", "cpu_system_pct", "steal_pct", "iowait_pct",
    "mem_pct", "mem_used_gb", "swap_pct",
    "load1", "load5", "load15",
    "net_rx_mbps", "net_tx_mbps",
    "disk_pct", "disk_read_mbps", "disk_write_mbps",
    "ping_ms", "ping_loss_pct",
)


# History payload cache: keyed by (tenant, host_id, range, latest
# batch_id). New data arrives at most once per report interval
# (default 120 s), so a 60 s TTL can never serve a batch the
# frontend hasn't already seen; the batch_id in the key means a new
# batch can never be shadowed by an older cached payload. Bounded
# to 512 entries (FIFO eviction); guarded by a lock because the sync
# endpoints run on a thread pool. Only the range-independent payload
# (points / mounts / disk_mounts / bucket_sec) is cached; from/to
# are stamped fresh on every response.
_history_cache: dict = {}
_history_cache_lock = threading.Lock()
_HISTORY_CACHE_TTL_SEC = 60
_HISTORY_CACHE_MAX = 512


def _latest_batch_id(db: Session, tenant: str, host_id: int):
    """Latest received batch id (or None); one indexed lookup."""
    batch = db.execute(
        select(MetricBatch).where(MetricBatch.tenant_id == tenant,
                                  MetricBatch.host_id == host_id)
        .order_by(MetricBatch.received_at.desc(), MetricBatch.id.desc())
        .limit(1)
    ).scalar_one_or_none()
    return batch.batch_id if batch is not None else None


# The two history bucket scans (main series + per-mount disk) are
# independent full-range aggregations; on month-scale data each is
# ~0.8 s, so they run concurrently in two threads, each on its own
# connection (SQLite releases the GIL while stepping, and two
# readers never block each other). The mounts lookup is sub-ms
# with the batch index, so it stays on the request session.
_history_executor = ThreadPoolExecutor(max_workers=2,
                                       thread_name_prefix="argus-hist")


def _history_bucket_main(bucket_sec, tenant, host_id, start):
    from sqlalchemy import text
    cols = ", ".join(f"AVG({m}) AS {m}" for m in HISTORY_METRICS)
    with engine.connect() as conn:
        return conn.execute(text(
            "SELECT CAST((julianday(ts) - 2440587.5) * 86400 / :bucket AS INTEGER) AS b,"
            " MIN(ts) AS ts, " + cols +
            " FROM metric_points WHERE tenant_id = :tenant AND host_id = :host"
            " AND ts >= :start GROUP BY b ORDER BY b ASC"
        ), {"bucket": bucket_sec, "tenant": tenant, "host": host_id,
            "start": start}).mappings().all()


def _history_bucket_disk(bucket_sec, tenant, host_id, start):
    from sqlalchemy import text
    with engine.connect() as conn:
        return conn.execute(text(
            "SELECT mount,"
            " CAST((julianday(ts) - 2440587.5) * 86400 / :bucket AS INTEGER) AS b,"
            " MIN(ts) AS ts, AVG(pct) AS pct"
            " FROM disk_points WHERE tenant_id = :tenant AND host_id = :host"
            " AND ts >= :start GROUP BY mount, b ORDER BY mount, b ASC"
        ), {"bucket": bucket_sec, "tenant": tenant, "host": host_id,
            "start": start}).mappings().all()


@app.get("/api/hosts/{agent_id}/history")
def host_history(agent_id: str, range: str = "3h",
                 db: Session = Depends(get_session),
                 user: User = Depends(_current_user),
                 x_tenant_id: str | None = Header(default=None)):
    """History series for the detail charts, over real stored points only.

    One bucket per time slice (bucketed averages, never invented points);
    buckets are 120 s wide (one point per 2 min, Hetrix-like), and for
    very long ranges the bucket widens to range/500 so the point count
    stays capped at ~500 and a 6y range stays drawable. Buckets with
    no data simply do not appear, so the frontend leaves a gap instead
    of bridging a missing stretch. No stats are computed here: the
    stats table under the charts was removed 2026-11-30 and nothing
    reads them, so the raw-point aggregates were pure waste."""
    import math
    tenant = _tenant(x_tenant_id)
    host = _get_host(db, tenant, agent_id)
    if host.deleted:
        raise HTTPException(status_code=404, detail="host not found")
    range_sec = HISTORY_RANGES.get(range)
    if range_sec is None:
        raise HTTPException(status_code=400, detail="不支持的时间范围")
    now = datetime.now(timezone.utc)
    start = now - timedelta(seconds=range_sec)
    bucket_sec = max(120, math.ceil(range_sec / MAX_HISTORY_POINTS))
    latest_batch_id = _latest_batch_id(db, tenant, host.id)
    cache_key = (tenant, host.id, range, latest_batch_id)
    with _history_cache_lock:
        entry = _history_cache.get(cache_key)
        if entry is not None and time.monotonic() - entry[0] < _HISTORY_CACHE_TTL_SEC:
            payload = entry[1]
            return {"agent_id": host.agent_id, "range": range,
                    "from": start.isoformat(), "to": now.isoformat(),
                    "bucket_sec": payload["bucket_sec"],
                    "points": payload["points"], "mounts": payload["mounts"],
                    "disk_mounts": payload["disk_mounts"]}
    fut_main = _history_executor.submit(
        _history_bucket_main, bucket_sec, tenant, host.id, start)
    fut_disk = _history_executor.submit(
        _history_bucket_disk, bucket_sec, tenant, host.id, start)
    rows = fut_main.result()
    dm_rows = fut_disk.result()
    points = [{"ts": (r["ts"] + "Z" if isinstance(r["ts"], str) and not r["ts"].endswith("Z") else r["ts"]),
               **{m: r[m] for m in HISTORY_METRICS}} for r in rows]
    # Latest per-mount capacities (latest batch): one row per mount —
    # the batch stores one DiskPoint per sample, so take the newest
    # row of each mount, not all of them.
    mounts = []
    batch_id, _pts = _latest_batch_points(db, tenant, host.id)
    if batch_id:
        seen_mounts: dict = {}
        for d in db.execute(
                select(DiskPoint).where(
                    DiskPoint.tenant_id == tenant,
                    DiskPoint.host_id == host.id,
                    DiskPoint.batch_id == batch_id)
                .order_by(DiskPoint.ts.desc(), DiskPoint.id.desc())
        ).scalars().all():
            if d.mount not in seen_mounts:
                seen_mounts[d.mount] = {"mount": d.mount, "pct": d.pct,
                                        "used_gb": d.used_gb, "total_gb": d.total_gb}
        mounts = sorted(seen_mounts.values(), key=lambda m: m["pct"], reverse=True)
    # Per-mount usage history (one chart per mount): same bucketing as
    # the main series.
    disk_mounts = []
    by_mount: dict = {}
    for r in dm_rows:
        by_mount.setdefault(r["mount"], []).append({
            "ts": (r["ts"] + "Z" if isinstance(r["ts"], str) and not r["ts"].endswith("Z") else r["ts"]),
            "pct": r["pct"]})
    for mount, pts in by_mount.items():
        disk_mounts.append({"mount": mount, "points": pts})
    payload = {"bucket_sec": bucket_sec, "points": points,
               "mounts": mounts, "disk_mounts": disk_mounts}
    with _history_cache_lock:
        if len(_history_cache) >= _HISTORY_CACHE_MAX:
            _history_cache.pop(next(iter(_history_cache)))
        _history_cache[cache_key] = (time.monotonic(), payload)
    return {"agent_id": host.agent_id, "range": range,
            "from": start.isoformat(), "to": now.isoformat(),
            "bucket_sec": bucket_sec, "points": points,
            "mounts": mounts, "disk_mounts": disk_mounts}


# --- 公开状态页：无需登录，只读基础指标 ---
# A valid token proves the tenant enabled the page; a wrong token,
# or a disabled page, is a plain 404 — never a hint that the tenant
# or the token exists. The rows carry status + basic metrics only:
# no IP, no Agent version, no processes, no specs. The latest batch's
# points ride along (same shape as the overview, latest batch only),
# so the public cards play back at 1 s like the overview; nothing
# older is exposed.
def _public_host_rows(db: Session, tenant: str):
    now = datetime.now(timezone.utc)
    hosts = db.execute(
        select(Host).where(Host.tenant_id == tenant, Host.deleted == False)
        .order_by(Host.created_at)).scalars().all()
    rows = []
    for host in hosts:
        _batch_id, points = _latest_batch_points(db, tenant, host.id)
        latest = points[-1] if points else None
        cpu = latest["cpu_pct"] if latest else None
        mem = latest["mem_pct"] if latest else None
        disk = latest["disk_pct"] if latest else None
        status = compute_status(host.last_report_at, host.report_interval_sec,
                                cpu, mem, disk, now=now)
        rows.append({
            "agent_id": host.agent_id, "name": host.name, "os": host.os,
            "status": status,
            "cpu_pct": cpu, "mem_pct": mem, "disk_pct": disk,
            "disk_mount": latest["disk_mount"] if latest else None,
            "net_rx_mbps": latest["net_rx_mbps"] if latest else None,
            "net_tx_mbps": latest["net_tx_mbps"] if latest else None,
            "load1": latest["load1"] if latest else None,
            "load5": latest["load5"] if latest else None,
            "load15": latest["load15"] if latest else None,
            "uptime_sec": latest["uptime_sec"] if latest else None,
            # Latest batch id + its points, for the public cards' 1 s
            # playback — same shape as the overview, latest batch only.
            "batch_id": _batch_id,
            "points": points,
            "last_report_at": _iso_utc(host.last_report_at),
        })
    rows.sort(key=lambda r: (STATUS_ORDER[r["status"]],
                             r["last_report_at"] or ""))
    return rows


@app.get("/api/public/{token}/hosts")
def public_hosts(token: str, db: Session = Depends(get_session)):
    tenant = find_public_tenant(db, token)
    if tenant is None or not get_system_settings(db, tenant)["public_enabled"]:
        raise HTTPException(status_code=404, detail="not found")
    sample_sec, report_sec = get_intervals(db, tenant)
    return {"hosts": _public_host_rows(db, tenant),
            "sample_interval_sec": sample_sec,
            "report_interval_sec": report_sec}


@app.get("/public/{token}")
def public_page(token: str, db: Session = Depends(get_session)):
    tenant = find_public_tenant(db, token)
    if tenant is None or not get_system_settings(db, tenant)["public_enabled"]:
        raise HTTPException(status_code=404, detail="not found")
    index_html = _WEB_DIR / "index.html"
    if index_html.is_file():
        return FileResponse(index_html, media_type="text/html")
    raise HTTPException(status_code=404, detail="not found")


# --- 静态托管：API 路由之后、静态挂载之前注册，勿调顺序 ---
# /install.sh 与 /install.ps1 必须先于 StaticFiles 挂载，否则会被静态
# 文件抢走；根路径 / 同理。安装命令仍走 security.install_command，
# 中心地址运行时自动从请求里取（Host 头 + X-Forwarded-Proto），不写死，
# ARGUS_PUBLIC_URL 只在需要强制指定时才配。
_ROOT_DIR = Path(__file__).resolve().parent.parent
_WEB_DIR = _ROOT_DIR / "web"
_SCRIPTS_DIR = _ROOT_DIR / "scripts"


@app.get("/")
def index():
    index_html = _WEB_DIR / "index.html"
    if index_html.is_file():
        return FileResponse(index_html, media_type="text/html")
    # 前端另一路在做；web/ 为空时也不报错，只给一句提示。
    return PlainTextResponse(
        "Argus 中心端已运行，前端尚未部署（web/index.html 不存在）。"
        "API 见 /api/version、/api/hosts，安装脚本见 /install.sh、/install.ps1。"
    )


@app.get("/install.sh")
def install_sh():
    path = _SCRIPTS_DIR / "install.sh"
    if not path.is_file():
        raise HTTPException(status_code=404, detail="install.sh not found")
    return FileResponse(path, media_type="text/x-sh", filename="install.sh")


@app.get("/install.ps1")
def install_ps1():
    path = _SCRIPTS_DIR / "install.ps1"
    if not path.is_file():
        raise HTTPException(status_code=404, detail="install.ps1 not found")
    return FileResponse(path, media_type="text/plain", filename="install.ps1")


# 静态前端放最后：只兜底 web/ 下的真实文件；未知 API 路径仍 404
# （StaticFiles 对不存在的文件返回 404，不会回退到 index.html）。
# JS/CSS 加 Cache-Control: no-cache：浏览器每次加载都向服务端确认，
# 没变回 304、变了拿新的——手机端曾缓存旧 app.js（旧阈值 80/95），
# 推 main 后条还是绿色、徽章已是黄色警告；no-cache 让下次刷新就生效，
# 不用手动清缓存。
class NoCacheStaticFiles(StaticFiles):
    async def get_response(self, path, scope):
        response = await super().get_response(path, scope)
        if path.endswith((".js", ".css")):
            response.headers["Cache-Control"] = "no-cache"
        return response


if _WEB_DIR.is_dir():
    app.mount("/", NoCacheStaticFiles(directory=_WEB_DIR, html=True), name="web")


if __name__ == "__main__":
    # 反代端口：7000。
    import uvicorn

    uvicorn.run(app, host=os.environ.get("HOST", "127.0.0.1"),
                port=int(os.environ.get("PORT", "7000")))
