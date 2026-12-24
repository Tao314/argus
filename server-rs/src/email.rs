//! Email verification codes, mirroring server/email_codes.py.
//! 6-digit code, 10 min TTL, 60 s cooldown, 10 sends/email/day,
//! max 5 verify attempts, only the SHA-256 hash is stored.
//! Real SMTP only when EMAIL_AUTH=1 and SMTP_HOST is set; otherwise
//! log mode (code written to the server log, never emailed).
//! Codes are never logged when real SMTP is configured.

use rusqlite::{params, Connection};

use crate::security::{rand_below, sha256_hex};
use crate::timeutil;

pub const CODE_TOO_SOON: &str = "send too soon";
pub const CODE_DAILY_LIMIT: &str = "daily limit reached";
pub const CODE_NOT_FOUND: &str = "code not found or expired";
pub const CODE_EXPIRED: &str = "code expired";
pub const CODE_TOO_MANY_ATTEMPTS: &str = "too many attempts";
pub const CODE_WRONG: &str = "wrong code";

const CODE_TTL_SEC: i64 = 600;
const CODE_COOLDOWN_SEC: i64 = 60;
const CODE_DAILY_MAX: i64 = 10;
const CODE_MAX_ATTEMPTS: i64 = 5;

pub fn norm_email(email: &str) -> Option<String> {
    let email = email.trim().to_lowercase();
    // ^[^@\s]+@[^@\s]+\.[^@\s]+$
    let mut parts = email.split('@');
    let local = parts.next()?;
    let domain = parts.next()?;
    if parts.next().is_some() || local.is_empty() || domain.is_empty() {
        return None;
    }
    if email.chars().any(|c| c.is_whitespace()) {
        return None;
    }
    let (host, tld) = domain.rsplit_once('.')?;
    if host.is_empty() || tld.is_empty() {
        return None;
    }
    Some(email)
}

fn code_hash(email: &str, purpose: &str, code: &str) -> String {
    sha256_hex(format!("{email}:{purpose}:{code}").as_bytes())
}

pub enum IssuePrep {
    Ready(String),
    Error(&'static str),
}

/// Rate-limit, generate and store a fresh code (replaces the old one),
/// committed before sending, exactly like issue_code(). The caller
/// sends the mail and calls rollback_issue() on send failure.
pub fn prepare_issue(conn: &Connection, tenant: &str, email: &str, purpose: &str) -> IssuePrep {
    let now = timeutil::now_unix();
    let existing: Option<String> = conn
        .query_row(
            "SELECT created_at FROM email_codes WHERE tenant_id=?1 AND email=?2 AND purpose=?3",
            params![tenant, email, purpose],
            |r| r.get(0),
        )
        .ok();
    if let Some(created) = &existing {
        if let Some((created_unix, _)) = timeutil::parse_db(created) {
            if now - created_unix < CODE_COOLDOWN_SEC {
                return IssuePrep::Error(CODE_TOO_SOON);
            }
        }
    }
    let sent_today: i64 = conn
        .query_row(
            "SELECT count(*) FROM email_code_log WHERE tenant_id=?1 AND email=?2 AND sent_at>=?3",
            params![tenant, email, timeutil::day_start_db()],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if sent_today >= CODE_DAILY_MAX {
        return IssuePrep::Error(CODE_DAILY_LIMIT);
    }
    let code = format!("{:06}", rand_below(1_000_000));
    let now_db = timeutil::now_db();
    let expires_db = timeutil::db_after(CODE_TTL_SEC);
    let _ = conn.execute(
        "INSERT INTO email_codes (tenant_id, email, purpose, code_hash, expires_at, attempts, created_at)
         VALUES (?1,?2,?3,?4,?5,0,?6)
         ON CONFLICT(tenant_id, email, purpose) DO UPDATE SET
           code_hash=excluded.code_hash, expires_at=excluded.expires_at,
           attempts=0, created_at=excluded.created_at",
        params![tenant, email, purpose, code_hash(email, purpose, &code), expires_db, now_db],
    );
    let _ = conn.execute(
        "INSERT INTO email_code_log (tenant_id, email, purpose, sent_at) VALUES (?1,?2,?3,?4)",
        params![tenant, email, purpose, now_db],
    );
    IssuePrep::Ready(code)
}

/// Undo prepare_issue() after a send failure (delete code + latest log).
pub fn rollback_issue(conn: &Connection, tenant: &str, email: &str, purpose: &str) {
    let _ = conn.execute(
        "DELETE FROM email_codes WHERE tenant_id=?1 AND email=?2 AND purpose=?3",
        params![tenant, email, purpose],
    );
    let _ = conn.execute(
        "DELETE FROM email_code_log WHERE id = (
           SELECT id FROM email_code_log
           WHERE tenant_id=?1 AND email=?2 AND purpose=?3
           ORDER BY id DESC LIMIT 1)",
        params![tenant, email, purpose],
    );
}

/// Verify a code; success consumes it. Wrong attempts are committed
/// immediately. Returns None on success, or an error key.
pub fn verify_code(
    conn: &Connection,
    tenant: &str,
    email: &str,
    purpose: &str,
    code: &str,
) -> Option<&'static str> {
    let code = code.trim();
    let row: Option<(String, String, i64)> = conn
        .query_row(
            "SELECT code_hash, expires_at, attempts FROM email_codes
             WHERE tenant_id=?1 AND email=?2 AND purpose=?3",
            params![tenant, email, purpose],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    let (stored_hash, expires_at, attempts) = match row {
        Some(r) => r,
        None => return Some(CODE_NOT_FOUND),
    };
    let delete = |conn: &Connection| {
        let _ = conn.execute(
            "DELETE FROM email_codes WHERE tenant_id=?1 AND email=?2 AND purpose=?3",
            params![tenant, email, purpose],
        );
    };
    if let Some((exp_unix, _)) = timeutil::parse_db(&expires_at) {
        if timeutil::now_unix() > exp_unix {
            delete(conn);
            return Some(CODE_EXPIRED);
        }
    }
    if attempts >= CODE_MAX_ATTEMPTS {
        delete(conn);
        return Some(CODE_TOO_MANY_ATTEMPTS);
    }
    if code_hash(email, purpose, code) != stored_hash {
        if attempts + 1 >= CODE_MAX_ATTEMPTS {
            delete(conn);
        } else {
            let _ = conn.execute(
                "UPDATE email_codes SET attempts = attempts + 1
                 WHERE tenant_id=?1 AND email=?2 AND purpose=?3",
                params![tenant, email, purpose],
            );
        }
        return Some(CODE_WRONG);
    }
    delete(conn);
    None
}

struct SmtpConfig {
    host: String,
    port: u16,
    user: String,
    pass: String,
    from: String,
    ssl: bool,
    enabled: bool,
}

fn smtp_config() -> SmtpConfig {
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let port: u16 = env("SMTP_PORT").trim().parse().unwrap_or(465);
    let ssl_env = env("SMTP_SSL");
    let ssl = if ssl_env.trim().is_empty() {
        port == 465
    } else {
        ssl_env.trim() == "1"
    };
    let user = env("SMTP_USER").trim().to_string();
    let from = env("SMTP_FROM").trim().to_string();
    SmtpConfig {
        host: env("SMTP_HOST").trim().to_string(),
        port,
        from: if from.is_empty() { user.clone() } else { from },
        user,
        pass: env("SMTP_PASS"),
        ssl,
        enabled: env("EMAIL_AUTH").trim() == "1",
    }
}

/// Blocking send (call via spawn_blocking). Log mode when EMAIL_AUTH
/// is off or SMTP_HOST is empty, mirroring _send_code_mail().
pub fn send_code_mail(email: &str, purpose: &str, code: &str) -> Result<(), String> {
    let cfg = smtp_config();
    if !cfg.enabled || cfg.host.is_empty() {
        eprintln!("[email-code] to={email} purpose={purpose} code={code} (log mode)");
        return Ok(());
    }
    use lettre::transport::smtp::authentication::Credentials;
    use lettre::{Message, SmtpTransport, Transport};

    let message = Message::builder()
        .from(cfg.from.parse().map_err(|e| format!("bad SMTP_FROM: {e}"))?)
        .to(email.parse().map_err(|e| format!("bad recipient: {e}"))?)
        .subject("【Argus 百眼】验证码")
        .body(format!(
            "您的验证码是：{code}\n\n验证码 10 分钟内有效，请勿泄露给他人。\n如非本人操作，请忽略本邮件。\n"
        ))
        .map_err(|e| e.to_string())?;

    // Python: SMTP_SSL (implicit TLS) when SMTP_SSL, else plain SMTP +
    // STARTTLS. lettre: relay() = implicit TLS, starttls_relay() = STARTTLS.
    let builder = if cfg.ssl {
        SmtpTransport::relay(&cfg.host).map_err(|e| e.to_string())?
    } else {
        SmtpTransport::starttls_relay(&cfg.host).map_err(|e| e.to_string())?
    };
    let mut builder = builder
        .port(cfg.port)
        .timeout(Some(std::time::Duration::from_secs(15)));
    if !cfg.user.is_empty() {
        builder = builder.credentials(Credentials::new(cfg.user.clone(), cfg.pass.clone()));
    }
    let mailer = builder.build();
    mailer.send(&message).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh() -> Connection {
        let conn = crate::db::open(":memory:").unwrap();
        crate::db::init_schema(&conn).unwrap();
        conn
    }

    #[test]
    fn email_norm() {
        assert_eq!(norm_email("  A@B.COM ").as_deref(), Some("a@b.com"));
        assert!(norm_email("nope").is_none());
        assert!(norm_email("a@b").is_none());
        assert!(norm_email("a b@c.d").is_none());
        assert!(norm_email("a@@b.c").is_none());
    }

    #[test]
    fn code_lifecycle_cooldown_attempts() {
        let conn = fresh();
        let code = match prepare_issue(&conn, "default", "a@b.com", "register") {
            IssuePrep::Ready(c) => c,
            IssuePrep::Error(e) => panic!("{e}"),
        };
        assert_eq!(code.len(), 6);
        // Immediate re-send hits the 60 s cooldown.
        match prepare_issue(&conn, "default", "a@b.com", "register") {
            IssuePrep::Error(e) => assert_eq!(e, CODE_TOO_SOON),
            IssuePrep::Ready(_) => panic!("cooldown not enforced"),
        }
        // Wrong codes burn attempts; the 5th deletes the code.
        for _ in 0..5 {
            assert_eq!(
                verify_code(&conn, "default", "a@b.com", "register", "xxxxxx"),
                Some(CODE_WRONG)
            );
        }
        assert_eq!(
            verify_code(&conn, "default", "a@b.com", "register", &code),
            Some(CODE_NOT_FOUND)
        );
    }

    #[test]
    fn code_verify_success_consumes() {
        let conn = fresh();
        let code = match prepare_issue(&conn, "default", "a@b.com", "register") {
            IssuePrep::Ready(c) => c,
            IssuePrep::Error(e) => panic!("{e}"),
        };
        assert_eq!(verify_code(&conn, "default", "a@b.com", "register", &code), None);
        assert_eq!(
            verify_code(&conn, "default", "a@b.com", "register", &code),
            Some(CODE_NOT_FOUND)
        );
    }
}
