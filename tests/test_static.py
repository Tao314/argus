"""T1: static hosting regressions (Phase 4B).
Root serves web/index.html when present, else a hint (never an error);
install scripts are served by the centre itself, before the static mount;
unknown API paths still 404 (no SPA fallback swallowing them)."""
import os
import tempfile

os.environ["ARGUS_DB_URL"] = "sqlite:///" + tempfile.NamedTemporaryFile(suffix=".db", delete=False).name

from fastapi.testclient import TestClient  # noqa: E402

from server.app import app  # noqa: E402
from server.db import Base, engine  # noqa: E402

Base.metadata.create_all(bind=engine)
client = TestClient(app)


def test_root_200():
    r = client.get("/")
    assert r.status_code == 200, r.text
    assert r.text  # index.html, or the "frontend not deployed yet" hint


def test_install_sh_200_and_has_centre_flag():
    r = client.get("/install.sh")
    assert r.status_code == 200, r.text
    assert "--centre" in r.text
    assert "text/x-sh" in r.headers["content-type"]


def test_install_ps1_200():
    r = client.get("/install.ps1")
    assert r.status_code == 200, r.text
    assert "Centre" in r.text


def test_unknown_api_path_still_404():
    r = client.get("/api/does-not-exist")
    assert r.status_code == 404
