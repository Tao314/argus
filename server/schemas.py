"""Pydantic contracts for registration, report and overview."""
from datetime import datetime
from pydantic import BaseModel, Field


class HostCreate(BaseModel):
    name: str = Field(min_length=1, max_length=128)
    os: str = ""
    arch: str = ""
    cpu_cores: int = 0
    mem_total_gb: float = 0.0
    metric_scope: str = "host"  # 'host' | 'container' (container = local only)


class HostRegistered(BaseModel):
    agent_id: str
    name: str
    bootstrap_token: str  # shown once only; server stores only its hash
    install_command: str


class DiskSample(BaseModel):
    mount: str
    pct: float
    used_gb: float = 0.0
    total_gb: float = 0.0


class HostInfo(BaseModel):
    """Static host facts, collected once by the Agent (gopsutil) and sent
    with every report. All optional: an older Agent sends nothing and
    the detail page shows N/A instead of invented values."""
    hostname: str = ""
    os: str = ""
    platform: str = ""
    platform_version: str = ""
    cpu_model: str = ""
    cpu_cores: int = 0
    cpu_threads: int = 0
    cpu_mhz: float = 0.0
    mem_total_gb: float = 0.0
    swap_total_gb: float = 0.0


class MetricSample(BaseModel):
    ts: datetime
    cpu_pct: float | None = None
    cpu_user_pct: float | None = None
    cpu_system_pct: float | None = None
    mem_pct: float | None = None
    mem_used_gb: float | None = None
    swap_pct: float | None = None
    load1: float | None = None
    load5: float | None = None
    load15: float | None = None
    steal_pct: float | None = None
    iowait_pct: float | None = None
    net_rx_mbps: float | None = None
    net_tx_mbps: float | None = None
    disk_read_mbps: float | None = None
    disk_write_mbps: float | None = None
    ping_ms: float | None = None
    ping_loss_pct: float | None = None
    uptime_sec: int | None = None
    disks: list[DiskSample] = []


class ProcessSample(BaseModel):
    pid: int
    name: str
    cpu_pct: float = 0.0
    mem_mb: float = 0.0


class ReportBatch(BaseModel):
    batch_id: str = Field(min_length=1, max_length=64)
    agent_version: str = ""
    restart_count: int = 0
    # Upgrade event the Agent reports once after a rollback, e.g.
    # "upgrade_failed:0.2.0". Empty on a normal report.
    upgrade_status: str = ""
    spool_backlog: int = 0
    host_info: HostInfo | None = None
    points: list[MetricSample] = Field(default_factory=list, max_length=120)
    processes: list[ProcessSample] = Field(default_factory=list, max_length=10)


class SendCodeRequest(BaseModel):
    email: str
    purpose: str = "register"


class RegisterRequest(BaseModel):
    email: str
    code: str = Field(min_length=6, max_length=6)
    password: str = Field(min_length=8, max_length=128)


class LoginRequest(BaseModel):
    email: str
    password: str = Field(min_length=1, max_length=128)


class IntervalSettings(BaseModel):
    """Global Agent intervals. Sample 2-60 s, report 30-300 s, and the
    report interval must be a whole multiple of the sample interval."""
    sample_interval_sec: int
    report_interval_sec: int


class AdminCreateUserRequest(BaseModel):
    email: str
    password: str = Field(min_length=8, max_length=128)
    role: str = "user"  # 'user' | 'admin'


class UserOut(BaseModel):
    id: int
    email: str
    role: str
    created_at: datetime


class TokenOut(BaseModel):
    token: str
    user: UserOut
