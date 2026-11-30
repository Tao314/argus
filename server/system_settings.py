"""Tenant system settings, stored in the existing settings table
(key/value per tenant, same as the sampling/report intervals).

Covers: notification-mail frequency, alert-frequency knobs, alert
conditions (thresholds), monitoring-content toggles, and the public
status page switch + token.

CONFIG STORAGE ONLY: the alert-evaluation engine (background checks +
sending mail) and the Agent-side monitoring toggles are NOT
implemented here — this module only persists the operator's choices
and serves them back. The frontend must not present these as live
until the engine lands (see the settings-page handoff).
"""
from sqlalchemy.orm import Session

from .models import Setting

# name -> (kind, min, max, default). kind: "int" | "num" | "bool".
_FIELDS = {
    # Notification mail: shortest gap between mails, minutes.
    "mail_freq_min": ("int", 1, 1440, 30),
    # Alert frequency (previously localStorage-only in the browser).
    "alert_debounce_min": ("int", 0, 1440, 3),
    "alert_dedup_min": ("int", 0, 1440, 30),
    "alert_rate_per_min": ("int", 1, 1000, 10),
    "alert_rate_per_hour": ("int", 1, 10000, 100),
    # Alert conditions: warn/crit thresholds per metric (%).
    "alert_cpu_warn": ("num", 0, 100, 80),
    "alert_cpu_crit": ("num", 0, 100, 95),
    "alert_mem_warn": ("num", 0, 100, 80),
    "alert_mem_crit": ("num", 0, 100, 95),
    "alert_disk_warn": ("num", 0, 100, 80),
    "alert_disk_crit": ("num", 0, 100, 95),
    # Monitoring content: which metric groups the centre shows and
    # (once the Agent honours it) the Agent collects.
    "monitor_cpu": ("bool", None, None, True),
    "monitor_mem": ("bool", None, None, True),
    "monitor_disk": ("bool", None, None, True),
    "monitor_net": ("bool", None, None, True),
    "monitor_load": ("bool", None, None, True),
    "monitor_processes": ("bool", None, None, True),
    # Public status page (tenant-level switch; token stored separately).
    "public_enabled": ("bool", None, None, False),
}
_KEY_PUBLIC_TOKEN = "public_token"


def _coerce(kind, raw, default):
    try:
        if kind == "int":
            return int(raw)
        if kind == "num":
            return float(raw)
        if kind == "bool":
            return str(raw).strip().lower() in ("1", "true", "yes", "on")
    except (TypeError, ValueError):
        return default
    return default


def _encode(kind, value):
    if kind == "bool":
        return "1" if value else "0"
    return str(value)


def get_system_settings(db: Session, tenant: str) -> dict:
    """Effective settings for a tenant (defaults fill missing keys).
    The public token itself is never returned."""
    out = {}
    stored = {r.key: r.value for r in
              db.query(Setting).filter_by(tenant_id=tenant).all()}
    for name, (kind, _lo, _hi, default) in _FIELDS.items():
        out[name] = _coerce(kind, stored.get(name), default) \
            if name in stored else default
    return out


def get_public_token(db: Session, tenant: str) -> str:
    row = db.query(Setting).filter_by(
        tenant_id=tenant, key=_KEY_PUBLIC_TOKEN).one_or_none()
    return row.value if row else ""


def set_public_token(db: Session, tenant: str, token: str) -> None:
    row = db.query(Setting).filter_by(
        tenant_id=tenant, key=_KEY_PUBLIC_TOKEN).one_or_none()
    if row is None:
        db.add(Setting(tenant_id=tenant, key=_KEY_PUBLIC_TOKEN, value=token))
    else:
        row.value = token
    db.commit()


def find_public_tenant(db: Session, token: str) -> str | None:
    """Tenant id owning a public token, or None. The token alone
    proves nothing about the tenant: callers must still check
    public_enabled for that tenant."""
    if not token:
        return None
    row = db.query(Setting).filter_by(
        key=_KEY_PUBLIC_TOKEN, value=token).one_or_none()
    return row.tenant_id if row else None


def validate_system_update(patch: dict, effective: dict | None = None) -> str | None:
    """None when valid, otherwise a human-readable reason (zh).
    Unknown keys are rejected, never stored. warn<crit is checked
    against the merged (effective + patch) values, so a patch that
    only lowers crit below the stored warn is caught too."""
    if not isinstance(patch, dict):
        return "设置格式不正确"
    for name, value in patch.items():
        if name not in _FIELDS:
            return f"未知设置项：{name}"
        kind, lo, hi, _default = _FIELDS[name]
        if kind == "bool":
            if not isinstance(value, bool):
                return f"{name} 须为 true/false"
        elif kind == "int":
            if isinstance(value, bool) or not isinstance(value, int):
                return f"{name} 须为整数"
            if value < lo or value > hi:
                return f"{name} 须在 {lo}–{hi} 之间"
        else:  # num
            if isinstance(value, bool) or not isinstance(value, (int, float)):
                return f"{name} 须为数字"
            if value < lo or value > hi:
                return f"{name} 须在 {lo}–{hi} 之间"
    merged = dict(effective or {})
    merged.update(patch)
    for metric in ("cpu", "mem", "disk"):
        warn = merged.get(f"alert_{metric}_warn")
        crit = merged.get(f"alert_{metric}_crit")
        if warn is not None and crit is not None and warn >= crit:
            return f"{metric} 的告警上限须大于下限"
    return None


def set_system_settings(db: Session, tenant: str, patch: dict) -> dict:
    """Apply an already-validated patch; returns effective settings."""
    for name, value in patch.items():
        kind, _lo, _hi, _default = _FIELDS[name]
        row = db.query(Setting).filter_by(tenant_id=tenant, key=name).one_or_none()
        if row is None:
            db.add(Setting(tenant_id=tenant, key=name,
                           value=_encode(kind, value)))
        else:
            row.value = _encode(kind, value)
    db.commit()
    return get_system_settings(db, tenant)
