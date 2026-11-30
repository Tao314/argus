"""Argus centre: FastAPI + SQLite. All queries filter tenant_id (default)."""
import os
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
    User, UserSession,
)
from .schemas import (
    AdminCreateUserRequest, HostCreate, HostRegistered, IntervalSettings,
    LoginRequest, RegisterRequest, SendCodeRequest, TokenOut, UserOut,
    ReportBatch,
)
from .settings import get_intervals, set_intervals, validate_intervals
from .security import (
    hash_password, install_command, new_agent_id, new_token, token_hash,
    token_matches, verify_password,
)
from .status import STATUS_ORDER, compute_status, p95, summarize
from .version import APP_VERSION, get_desired_agent_version, rollout_percent

SESSION_TTL = timedelta(days=30)
_GENERIC_LOGIN_FAIL = "邮箱或密码不正确"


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

@asynccontextmanager
async def _lifespan(_app):
    Base.metadata.create_all(bind=engine)
    _ensure_host_lifecycle_columns()
    yield


def _ensure_host_lifecycle_columns():
    """No Alembic yet: add the Phase 5 lifecycle columns to a pre-existing
    hosts table. Idempotent; create_all already handles fresh databases."""
    from sqlalchemy import text
    with engine.begin() as conn:
        existing = {row[1] for row in conn.execute(text("PRAGMA table_info(hosts)"))}
        for col, ddl in (
            ("deleted", "ALTER TABLE hosts ADD COLUMN deleted BOOLEAN NOT NULL DEFAULT 0"),
            ("deleted_at", "ALTER TABLE hosts ADD COLUMN deleted_at DATETIME"),
            ("cleanup_confirmed", "ALTER TABLE hosts ADD COLUMN cleanup_confirmed BOOLEAN NOT NULL DEFAULT 0"),
            ("upgrade_status", "ALTER TABLE hosts ADD COLUMN upgrade_status VARCHAR(64) NOT NULL DEFAULT ''"),
        ):
            if col not in existing:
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
              x_tenant_id: str | None = Header(default=None)):
    tenant = _tenant(x_tenant_id)
    if body.purpose != "register":
        raise HTTPException(status_code=400, detail="不支持的用途")
    email = norm_email(body.email)
    if email is None:
        raise HTTPException(status_code=400, detail="邮箱格式不正确")
    if not _registration_open(db, tenant):
        raise HTTPException(status_code=403, detail="注册已关闭")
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
def report(agent_id: str, body: ReportBatch, db: Session = Depends(get_session),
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
        worst = None
        if point.disks:
            worst = max(point.disks, key=lambda d: d.pct)
        db.add(MetricPoint(
            tenant_id=tenant, host_id=host.id, batch_id=body.batch_id,
            ts=point.ts, cpu_pct=point.cpu_pct, mem_pct=point.mem_pct,
            mem_used_gb=point.mem_used_gb, swap_pct=point.swap_pct,
            load1=point.load1, load5=point.load5, load15=point.load15,
            steal_pct=point.steal_pct, iowait_pct=point.iowait_pct,
            net_rx_mbps=point.net_rx_mbps, net_tx_mbps=point.net_tx_mbps,
            disk_read_mbps=point.disk_read_mbps, disk_write_mbps=point.disk_write_mbps,
            ping_ms=point.ping_ms, ping_loss_pct=point.ping_loss_pct,
            uptime_sec=point.uptime_sec,
            disk_mount=worst.mount if worst else None,
            disk_pct=worst.pct if worst else None,
            disk_used_gb=worst.used_gb if worst else None,
            disk_total_gb=worst.total_gb if worst else None))
        for disk in point.disks:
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
        "ts": p.ts.isoformat() if p.ts else None,
        "cpu_pct": p.cpu_pct, "mem_pct": p.mem_pct,
        "disk_pct": p.disk_pct, "disk_mount": p.disk_mount,
        "net_rx_mbps": p.net_rx_mbps, "net_tx_mbps": p.net_tx_mbps,
        "load1": p.load1, "load5": p.load5, "load15": p.load15,
        "uptime_sec": p.uptime_sec,
    } for p in pts]


@app.get("/api/hosts")
def list_hosts(db: Session = Depends(get_session),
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
        # per-sample history): the detail page interpolates these
        # between two real snapshots, never invents rows.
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
            # Latest batch id + its points, for the overview's 10 s
            # playback. Empty when the host never reported.
            "batch_id": batch_id,
            "points": points,
            "processes": procs,
            "last_report_at": host.last_report_at.isoformat() if host.last_report_at else None,
            "deleted": host.deleted,
            "deleted_at": host.deleted_at.isoformat() if host.deleted_at else None,
            "cleanup_confirmed": host.cleanup_confirmed,
        })
    rows.sort(key=lambda r: (STATUS_ORDER[r["status"]],
                             r["last_report_at"] or ""))
    return {"hosts": rows, "total": len(rows),
            "sample_interval_sec": sample_sec,
            "report_interval_sec": report_sec}


@app.get("/api/hosts/{agent_id}")
def host_detail(agent_id: str, db: Session = Depends(get_session),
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
        "last_report_at": host.last_report_at.isoformat() if host.last_report_at else None,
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
if _WEB_DIR.is_dir():
    app.mount("/", StaticFiles(directory=_WEB_DIR, html=True), name="web")


if __name__ == "__main__":
    # 反代端口：7000。
    import uvicorn

    uvicorn.run(app, host=os.environ.get("HOST", "127.0.0.1"),
                port=int(os.environ.get("PORT", "7000")))
