"""Single version source: repo-root VERSION file (0.1.0, do not bump)."""
import os
from pathlib import Path

_DEFAULT = "0.1.0"


def get_version() -> str:
    path = Path(__file__).resolve().parent.parent / "VERSION"
    try:
        value = path.read_text(encoding="utf-8").strip()
    except OSError:
        return _DEFAULT
    return value or _DEFAULT


APP_VERSION = get_version()


def get_desired_agent_version() -> str:
    """Version the centre wants Agents to run. Explicit env override wins
    (lets an operator pin or hold back a rollout); otherwise the centre's
    own version, so a centre upgrade automatically pulls Agents along."""
    return os.environ.get("ARGUS_DESIRED_AGENT_VERSION", "").strip() or APP_VERSION


def rollout_percent() -> int:
    """Grayscale percentage (0-100) for the desired version. Default 100:
    every Agent upgrades. Read at request time so tests and operators can
    change it without restarting the process."""
    try:
        pct = int(os.environ.get("ARGUS_ROLLOUT_PERCENT", "100"))
    except ValueError:
        return 100
    return max(0, min(100, pct))
