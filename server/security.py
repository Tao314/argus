"""Per-host tokens. Plaintext is returned once at registration / first report;
only SHA-256 hashes are stored. A leak affects one host only."""
import hashlib
import os
import secrets

_PBKDF2_ITERATIONS = 210_000


def public_centre_url(request=None) -> str:
    """Centre's own public address, for install commands.

    Auto-detected at runtime from the incoming request (Host header plus
    X-Forwarded-Proto, both set by the nginx sample), so the deployer does
    not have to configure it. ARGUS_PUBLIC_URL is only an explicit
    override; without it, and without a request to read from, the local
    default is http://127.0.0.1:7000. No domain is hard-coded anywhere."""
    override = os.environ.get("ARGUS_PUBLIC_URL", "").strip().rstrip("/")
    if override:
        return override
    if request is not None:
        host = request.headers.get("host", "").strip()
        if host:
            scheme = request.headers.get("x-forwarded-proto", "").strip()
            scheme = scheme.split(",")[0].strip() or request.url.scheme
            return f"{scheme}://{host}"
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
    return (f"curl -fsSL {base}/install.sh | sudo bash -s -- "
            f"--centre {base} {agent_id} {token}")
