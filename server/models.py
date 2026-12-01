"""Multi-tenant models: every table carries tenant_id, every query filters it.
v1.0 single-tenant experience: tenant_id defaults to 'default'."""
from datetime import datetime, timezone
from sqlalchemy import (
    Boolean, DateTime, Float, ForeignKey, Index, Integer, String,
    UniqueConstraint,
)
from sqlalchemy.orm import Mapped, mapped_column

from .db import Base

DEFAULT_TENANT = "default"


def _now():
    return datetime.now(timezone.utc)


class Host(Base):
    __tablename__ = "hosts"
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    tenant_id: Mapped[str] = mapped_column(String(64), index=True, default=DEFAULT_TENANT)
    agent_id: Mapped[str] = mapped_column(String(64), unique=True, index=True)
    name: Mapped[str] = mapped_column(String(128))
    os: Mapped[str] = mapped_column(String(64), default="")
    arch: Mapped[str] = mapped_column(String(32), default="")
    cpu_cores: Mapped[int] = mapped_column(Integer, default=0)
    mem_total_gb: Mapped[float] = mapped_column(Float, default=0.0)
    # 'host' = real machine, 'container' = container-local metrics only.
    metric_scope: Mapped[str] = mapped_column(String(16), default="host")
    # Static host facts from the Agent's host_info (updated on every
    # report; empty = an older Agent that does not send them yet).
    hostname: Mapped[str] = mapped_column(String(128), default="")
    cpu_model: Mapped[str] = mapped_column(String(128), default="")
    cpu_cores: Mapped[int] = mapped_column(Integer, default=0)
    cpu_threads: Mapped[int] = mapped_column(Integer, default=0)
    cpu_mhz: Mapped[float] = mapped_column(Float, default=0.0)
    swap_total_gb: Mapped[float] = mapped_column(Float, default=0.0)
    # Address the last report came from (first X-Forwarded-For hop, else
    # the direct peer): the "IP" shown in Server Info.
    last_report_ip: Mapped[str] = mapped_column(String(64), default="")
    bootstrap_token_hash: Mapped[str] = mapped_column(String(64), default="")
    bootstrap_used: Mapped[bool] = mapped_column(Boolean, default=False)
    agent_token_hash: Mapped[str] = mapped_column(String(64), default="")
    agent_version: Mapped[str] = mapped_column(String(32), default="")
    # Last upgrade event the Agent reported, e.g. "upgrade_failed:0.2.0"
    # (empty = none). Set by report(), surfaced in list/detail responses.
    upgrade_status: Mapped[str] = mapped_column(String(64), default="")
    restart_count: Mapped[int] = mapped_column(Integer, default=0)
    spool_backlog: Mapped[int] = mapped_column(Integer, default=0)
    report_interval_sec: Mapped[int] = mapped_column(Integer, default=120)
    sample_interval_sec: Mapped[int] = mapped_column(Integer, default=10)
    last_report_at: Mapped[datetime | None] = mapped_column(DateTime(timezone=True), nullable=True)
    # Lifecycle (Phase 5): soft-delete only, never a physical row delete.
    # deleted = user asked to delete; the Agent self-deletes on its next
    # report and then confirms, setting cleanup_confirmed.
    deleted: Mapped[bool] = mapped_column(Boolean, default=False)
    deleted_at: Mapped[datetime | None] = mapped_column(DateTime(timezone=True), nullable=True)
    cleanup_confirmed: Mapped[bool] = mapped_column(Boolean, default=False)
    created_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_now)


class MetricBatch(Base):
    """One report batch. (tenant_id, host_id, batch_id) unique = idempotency."""
    __tablename__ = "metric_batches"
    __table_args__ = (UniqueConstraint("tenant_id", "host_id", "batch_id"),
                      Index("ix_metric_batches_tenant_host_received",
                            "tenant_id", "host_id", "received_at"),)
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    tenant_id: Mapped[str] = mapped_column(String(64), index=True)
    host_id: Mapped[int] = mapped_column(Integer, ForeignKey("hosts.id"), index=True)
    batch_id: Mapped[str] = mapped_column(String(64), index=True)
    point_count: Mapped[int] = mapped_column(Integer, default=0)
    received_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_now)


class MetricPoint(Base):
    """One raw sample point. Raw points are always stored; p95 is computed server-side."""
    __tablename__ = "metric_points"
    __table_args__ = (Index("ix_metric_points_tenant_host_ts",
                            "tenant_id", "host_id", "ts"),
                      Index("ix_metric_points_tenant_host_batch_ts",
                            "tenant_id", "host_id", "batch_id", "ts"),)
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    tenant_id: Mapped[str] = mapped_column(String(64), index=True)
    host_id: Mapped[int] = mapped_column(Integer, ForeignKey("hosts.id"), index=True)
    batch_id: Mapped[str] = mapped_column(String(64), index=True)
    ts: Mapped[datetime] = mapped_column(DateTime(timezone=True), index=True)
    cpu_pct: Mapped[float | None] = mapped_column(Float, nullable=True)
    cpu_user_pct: Mapped[float | None] = mapped_column(Float, nullable=True)
    cpu_system_pct: Mapped[float | None] = mapped_column(Float, nullable=True)
    mem_pct: Mapped[float | None] = mapped_column(Float, nullable=True)
    mem_used_gb: Mapped[float | None] = mapped_column(Float, nullable=True)
    swap_pct: Mapped[float | None] = mapped_column(Float, nullable=True)
    load1: Mapped[float | None] = mapped_column(Float, nullable=True)
    load5: Mapped[float | None] = mapped_column(Float, nullable=True)
    load15: Mapped[float | None] = mapped_column(Float, nullable=True)
    steal_pct: Mapped[float | None] = mapped_column(Float, nullable=True)
    iowait_pct: Mapped[float | None] = mapped_column(Float, nullable=True)
    net_rx_mbps: Mapped[float | None] = mapped_column(Float, nullable=True)
    net_tx_mbps: Mapped[float | None] = mapped_column(Float, nullable=True)
    disk_read_mbps: Mapped[float | None] = mapped_column(Float, nullable=True)
    disk_write_mbps: Mapped[float | None] = mapped_column(Float, nullable=True)
    ping_ms: Mapped[float | None] = mapped_column(Float, nullable=True)
    ping_loss_pct: Mapped[float | None] = mapped_column(Float, nullable=True)
    uptime_sec: Mapped[int | None] = mapped_column(Integer, nullable=True)
    # Worst (most dangerous) mount of this sample, for the overview card.
    disk_mount: Mapped[str | None] = mapped_column(String(128), nullable=True)
    disk_pct: Mapped[float | None] = mapped_column(Float, nullable=True)
    disk_used_gb: Mapped[float | None] = mapped_column(Float, nullable=True)
    disk_total_gb: Mapped[float | None] = mapped_column(Float, nullable=True)


class DiskPoint(Base):
    """Per-mount capacity of one sample. Excludes tmpfs / virtual mounts at Agent side."""
    __tablename__ = "disk_points"
    __table_args__ = (Index("ix_disk_points_tenant_host_ts",
                            "tenant_id", "host_id", "ts"),
                      Index("ix_disk_points_tenant_host_batch_ts",
                            "tenant_id", "host_id", "batch_id", "ts"),)
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    tenant_id: Mapped[str] = mapped_column(String(64), index=True)
    host_id: Mapped[int] = mapped_column(Integer, ForeignKey("hosts.id"), index=True)
    batch_id: Mapped[str] = mapped_column(String(64), index=True)
    ts: Mapped[datetime] = mapped_column(DateTime(timezone=True), index=True)
    mount: Mapped[str] = mapped_column(String(128))
    pct: Mapped[float] = mapped_column(Float)
    used_gb: Mapped[float] = mapped_column(Float)
    total_gb: Mapped[float] = mapped_column(Float)


class ProcessPoint(Base):
    """Top-N process snapshot of one batch (not per-sample history in v1.0)."""
    __tablename__ = "process_points"
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    tenant_id: Mapped[str] = mapped_column(String(64), index=True)
    host_id: Mapped[int] = mapped_column(Integer, ForeignKey("hosts.id"), index=True)
    batch_id: Mapped[str] = mapped_column(String(64), index=True)
    ts: Mapped[datetime] = mapped_column(DateTime(timezone=True), index=True)
    pid: Mapped[int] = mapped_column(Integer)
    name: Mapped[str] = mapped_column(String(128))
    cpu_pct: Mapped[float] = mapped_column(Float)
    mem_mb: Mapped[float] = mapped_column(Float)


class Setting(Base):
    """Centre settings, key/value per tenant (e.g. sample/report intervals)."""
    __tablename__ = "settings"
    tenant_id: Mapped[str] = mapped_column(String(64), primary_key=True, default=DEFAULT_TENANT)
    key: Mapped[str] = mapped_column(String(64), primary_key=True)
    value: Mapped[str] = mapped_column(String(256), default="")


class User(Base):
    """Centre user. First registered user of a tenant is admin; after that
    self-registration is closed and only an admin can create users."""
    __tablename__ = "users"
    __table_args__ = (UniqueConstraint("tenant_id", "email"),)
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    tenant_id: Mapped[str] = mapped_column(String(64), index=True, default=DEFAULT_TENANT)
    email: Mapped[str] = mapped_column(String(128), index=True)
    # PBKDF2-HMAC-SHA256, format: pbkdf2$iterations$salt_hex$hash_hex
    password_hash: Mapped[str] = mapped_column(String(256))
    role: Mapped[str] = mapped_column(String(16), default="user")  # 'admin' | 'user'
    is_active: Mapped[bool] = mapped_column(Boolean, default=True)
    created_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_now)


class EmailCode(Base):
    """One active verification code per (tenant, email, purpose).
    Only the SHA-256 hash of the code is stored, never the code itself."""
    __tablename__ = "email_codes"
    __table_args__ = (UniqueConstraint("tenant_id", "email", "purpose"),)
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    tenant_id: Mapped[str] = mapped_column(String(64), index=True, default=DEFAULT_TENANT)
    email: Mapped[str] = mapped_column(String(128), index=True)
    purpose: Mapped[str] = mapped_column(String(32), default="register")
    code_hash: Mapped[str] = mapped_column(String(64))
    expires_at: Mapped[datetime] = mapped_column(DateTime(timezone=True))
    attempts: Mapped[int] = mapped_column(Integer, default=0)
    created_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_now)


class EmailCodeLog(Base):
    """Send log backing the per-email daily cap."""
    __tablename__ = "email_code_log"
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    tenant_id: Mapped[str] = mapped_column(String(64), index=True, default=DEFAULT_TENANT)
    email: Mapped[str] = mapped_column(String(128), index=True)
    purpose: Mapped[str] = mapped_column(String(32), default="register")
    sent_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_now)


class UserSession(Base):
    """Login session. Only the SHA-256 hash of the token is stored."""
    __tablename__ = "user_sessions"
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    tenant_id: Mapped[str] = mapped_column(String(64), index=True, default=DEFAULT_TENANT)
    user_id: Mapped[int] = mapped_column(Integer, ForeignKey("users.id"), index=True)
    token_hash: Mapped[str] = mapped_column(String(64), index=True)
    expires_at: Mapped[datetime] = mapped_column(DateTime(timezone=True))
    created_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_now)
