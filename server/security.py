"""Per-host tokens. Plaintext is returned once at registration / first report;
only SHA-256 hashes are stored. A leak affects one host only."""
import hashlib
import ipaddress
import os
import secrets
from urllib.parse import urlparse

_PBKDF2_ITERATIONS = 210_000


def _host_is_local(host: str) -> bool:
    """True when a Host value is loopback, localhost, or a private address.

    This is the case when the reverse proxy in front of the centre does not
    forward the real Host header: the centre then sees its own upstream
    address (127.0.0.1) instead of the public domain, and an install
    command built from it would be useless on any other machine."""
    host = (host or "").strip().split(":")[0].strip("[]").lower()
    if not host or host in ("localhost",):
        return True
    try:
        ip = ipaddress.ip_address(host)
        return ip.is_loopback or ip.is_private or ip.is_link_local
    except ValueError:
        return False


def _origin_from_header(value: str) -> str:
    """Scheme + host taken from an Origin/Referer header value, or "".

    Only the origin is kept (no path, query, or fragment), so a crafted
    header cannot smuggle anything else into the install command. The
    result is only used to build that command, never for redirects."""
    try:
        parsed = urlparse((value or "").strip())
    except ValueError:
        return ""
    if parsed.scheme not in ("http", "https") or not parsed.netloc:
        return ""
    return f"{parsed.scheme}://{parsed.netloc}"


def public_centre_url(request=None) -> str:
    """Centre's own public address, for install commands.

    Auto-detected at runtime from the incoming request (Host header plus
    X-Forwarded-Proto, both set by the nginx sample), so the deployer does
    not have to configure it. ARGUS_PUBLIC_URL is only an explicit
    override; without it, and without a request to read from, the local
    default is http://127.0.0.1:7000. No domain is hard-coded anywhere.

    If the Host header is only a loopback/private address (the reverse
    proxy did not forward the real Host), fall back to the browser's
    Origin header, then Referer -- both carry the public domain the page
    was actually opened from. Still nothing usable: the local default."""
    override = os.environ.get("ARGUS_PUBLIC_URL", "").strip().rstrip("/")
    if override:
        return override
    if request is not None:
        host = request.headers.get("host", "").strip()
        if host and not _host_is_local(host):
            scheme = request.headers.get("x-forwarded-proto", "").strip()
            scheme = scheme.split(",")[0].strip() or request.url.scheme
            return f"{scheme}://{host}"
        for header in ("origin", "referer"):
            origin = _origin_from_header(request.headers.get(header, ""))
            if origin:
                return origin
    return "http://127.0.0.1:7000"


def new_agent_id() -> str:
    return "agt_" + secrets.token_hex(8)


def new_token() -> str:
    return secrets.token_urlsafe(24)


def token_hash(token: str) -> str:
    return hashlib.sha256(token.encode("utf-8")).hexdigest()


def token_matches(token: str, stored_hash: str) -> bool:
    if not token or not stored_hash:
        return False
    return secrets.compare_digest(token_hash(token), stored_hash)


def hash_password(password: str) -> str:
    """PBKDF2-HMAC-SHA256 (stdlib only; no bcrypt/passlib in requirements).
    Format: pbkdf2$iterations$salt_hex$hash_hex."""
    salt = secrets.token_bytes(16)
    digest = hashlib.pbkdf2_hmac("sha256", password.encode("utf-8"), salt,
                                 _PBKDF2_ITERATIONS)
    return f"pbkdf2${_PBKDF2_ITERATIONS}${salt.hex()}${digest.hex()}"


def verify_password(password: str, stored: str) -> bool:
    try:
        _, iterations, salt_hex, hash_hex = stored.split("$")
        digest = hashlib.pbkdf2_hmac("sha256", password.encode("utf-8"),
                                     bytes.fromhex(salt_hex), int(iterations))
        return secrets.compare_digest(digest.hex(), hash_hex)
    except (ValueError, TypeError):
        return False


def install_command(agent_id: str, token: str, request=None) -> str:
    # Centre address is auto-detected from the request at runtime
    # (ARGUS_PUBLIC_URL only overrides it); never hard-coded, so each
    # deployment's command carries its own address.
    base = public_centre_url(request)
    # 不加 sudo：脚本内已要求 root（id -u 检查），非 root 会明确提示
    # 用 root 或 sudo 运行；最小化系统常无 sudo，硬编码 sudo 会让
    # root 用户第一步就失败。
    return (f"curl -fsSL {base}/install-sh.sh | sh -s -- "
            f"--centre {base} {agent_id} {token}")
