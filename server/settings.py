"""Global sampling/report intervals, set from the settings page.

Stored per tenant in the settings table; defaults are 10 s sampling /
120 s reporting. The centre sends the effective values back in every
report response, so Agents pick them up on their next report and
persist them locally. No per-host intervals in v1.0: one global
default for every host."""
from sqlalchemy.orm import Session

from .models import Setting

DEFAULT_SAMPLE_SEC = 10
DEFAULT_REPORT_SEC = 120
SAMPLE_MIN_SEC = 2
SAMPLE_MAX_SEC = 60
REPORT_MIN_SEC = 30
REPORT_MAX_SEC = 300
_KEY_SAMPLE = "sample_interval_sec"
_KEY_REPORT = "report_interval_sec"


def validate_intervals(sample: int, report: int) -> str | None:
    """None when valid, otherwise a human-readable reason (zh)."""
    if sample < SAMPLE_MIN_SEC or sample > SAMPLE_MAX_SEC:
        return f"采样间隔须在 {SAMPLE_MIN_SEC}–{SAMPLE_MAX_SEC} 秒之间"
    if report < REPORT_MIN_SEC or report > REPORT_MAX_SEC:
        return f"上报间隔须在 {REPORT_MIN_SEC}–{REPORT_MAX_SEC} 秒之间"
    if report % sample != 0:
        return "上报间隔必须是采样间隔的整数倍"
    return None


def get_intervals(db: Session, tenant: str) -> tuple[int, int]:
    sample, report = DEFAULT_SAMPLE_SEC, DEFAULT_REPORT_SEC
    for row in db.query(Setting).filter_by(tenant_id=tenant).all():
        try:
            value = int(row.value)
        except (TypeError, ValueError):
            continue
        if row.key == _KEY_SAMPLE:
            sample = value
        elif row.key == _KEY_REPORT:
            report = value
    if validate_intervals(sample, report) is not None:
        return DEFAULT_SAMPLE_SEC, DEFAULT_REPORT_SEC
    return sample, report


def set_intervals(db: Session, tenant: str, sample: int, report: int) -> None:
    for key, value in ((_KEY_SAMPLE, sample), (_KEY_REPORT, report)):
        row = db.query(Setting).filter_by(tenant_id=tenant, key=key).one_or_none()
        if row is None:
            db.add(Setting(tenant_id=tenant, key=key, value=str(value)))
        else:
            row.value = str(value)
    db.commit()
