"""Single version source: repo-root VERSION file (0.1.0, do not bump)."""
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
