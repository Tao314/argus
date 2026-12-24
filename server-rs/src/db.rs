//! SQLite (WAL) storage. Schema is byte-for-byte the SQLAlchemy schema
//! from server/models.py: the same argus.db file is used by either
//! server, no migration. Startup also runs the equivalent of
//! _ensure_host_lifecycle_columns() (add missing columns + composite
//! indexes on pre-existing databases).

use rusqlite::{Connection, OpenFlags};

pub const DEFAULT_TENANT: &str = "default";

/// ARGUS_DB_URL parsing, SQLAlchemy style:
///   sqlite:///./argus.db  -> ./argus.db (relative to cwd)
///   sqlite:////abs/path   -> /abs/path
///   sqlite://             -> :memory:
/// Anything else is taken as a plain filesystem path.
pub fn db_path_from_env() -> String {
    let url = std::env::var("ARGUS_DB_URL").unwrap_or_else(|_| "sqlite:///./argus.db".into());
    parse_db_url(&url)
}

pub fn parse_db_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("sqlite:///") {
        if rest.is_empty() {
            return ":memory:".into();
        }
        // sqlite:////abs -> rest = "/abs"; sqlite:///./rel -> "./rel"
        return rest.to_string();
    }
    if url == "sqlite://" || url == "sqlite:" {
        return ":memory:".into();
    }
    if let Some(rest) = url.strip_prefix("sqlite://") {
        return rest.to_string();
    }
    url.to_string()
}

pub fn open(path: &str) -> rusqlite::Result<Connection> {
    let conn = if path == ":memory:" {
        Connection::open_in_memory()?
    } else {
        Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
        )?
    };
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA busy_timeout=5000;",
    )?;
    Ok(conn)
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS hosts (
    id INTEGER NOT NULL,
    tenant_id VARCHAR(64) NOT NULL,
    agent_id VARCHAR(64) NOT NULL,
    name VARCHAR(128) NOT NULL,
    os VARCHAR(64) NOT NULL,
    arch VARCHAR(32) NOT NULL,
    cpu_cores INTEGER NOT NULL,
    mem_total_gb FLOAT NOT NULL,
    metric_scope VARCHAR(16) NOT NULL,
    hostname VARCHAR(128) NOT NULL,
    cpu_model VARCHAR(128) NOT NULL,
    cpu_threads INTEGER NOT NULL,
    cpu_mhz FLOAT NOT NULL,
    swap_total_gb FLOAT NOT NULL,
    last_report_ip VARCHAR(64) NOT NULL,
    bootstrap_token_hash VARCHAR(64) NOT NULL,
    bootstrap_used BOOLEAN NOT NULL,
    agent_token_hash VARCHAR(64) NOT NULL,
    agent_version VARCHAR(32) NOT NULL,
    upgrade_status VARCHAR(64) NOT NULL DEFAULT '',
    restart_count INTEGER NOT NULL,
    spool_backlog INTEGER NOT NULL,
    report_interval_sec INTEGER NOT NULL,
    sample_interval_sec INTEGER NOT NULL,
    last_report_at DATETIME,
    deleted BOOLEAN NOT NULL,
    deleted_at DATETIME,
    cleanup_confirmed BOOLEAN NOT NULL,
    created_at DATETIME NOT NULL,
    location VARCHAR(64) NOT NULL DEFAULT '',
    location_ip VARCHAR(64) NOT NULL DEFAULT '',
    location_manual BOOLEAN NOT NULL DEFAULT 0,
    net_rx_bytes INTEGER,
    net_tx_bytes INTEGER,
    os_distro VARCHAR(64) NOT NULL DEFAULT '',
    PRIMARY KEY (id)
);
CREATE UNIQUE INDEX IF NOT EXISTS ix_hosts_agent_id ON hosts (agent_id);
CREATE INDEX IF NOT EXISTS ix_hosts_tenant_id ON hosts (tenant_id);
CREATE TABLE IF NOT EXISTS metric_batches (
    id INTEGER NOT NULL,
    tenant_id VARCHAR(64) NOT NULL,
    host_id INTEGER NOT NULL,
    batch_id VARCHAR(64) NOT NULL,
    point_count INTEGER NOT NULL,
    received_at DATETIME NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (tenant_id, host_id, batch_id),
    FOREIGN KEY(host_id) REFERENCES hosts (id)
);
CREATE INDEX IF NOT EXISTS ix_metric_batches_batch_id ON metric_batches (batch_id);
CREATE INDEX IF NOT EXISTS ix_metric_batches_host_id ON metric_batches (host_id);
CREATE INDEX IF NOT EXISTS ix_metric_batches_tenant_id ON metric_batches (tenant_id);
CREATE INDEX IF NOT EXISTS ix_metric_batches_tenant_host_received ON metric_batches (tenant_id, host_id, received_at);
CREATE TABLE IF NOT EXISTS metric_points (
    id INTEGER NOT NULL,
    tenant_id VARCHAR(64) NOT NULL,
    host_id INTEGER NOT NULL,
    batch_id VARCHAR(64) NOT NULL,
    ts DATETIME NOT NULL,
    cpu_pct FLOAT,
    cpu_user_pct FLOAT,
    cpu_system_pct FLOAT,
    mem_pct FLOAT,
    mem_used_gb FLOAT,
    swap_pct FLOAT,
    load1 FLOAT,
    load5 FLOAT,
    load15 FLOAT,
    steal_pct FLOAT,
    iowait_pct FLOAT,
    net_rx_mbps FLOAT,
    net_tx_mbps FLOAT,
    disk_read_mbps FLOAT,
    disk_write_mbps FLOAT,
    ping_ms FLOAT,
    ping_loss_pct FLOAT,
    uptime_sec INTEGER,
    disk_mount VARCHAR(128),
    disk_pct FLOAT,
    disk_used_gb FLOAT,
    disk_total_gb FLOAT,
    PRIMARY KEY (id),
    FOREIGN KEY(host_id) REFERENCES hosts (id)
);
CREATE INDEX IF NOT EXISTS ix_metric_points_batch_id ON metric_points (batch_id);
CREATE INDEX IF NOT EXISTS ix_metric_points_host_id ON metric_points (host_id);
CREATE INDEX IF NOT EXISTS ix_metric_points_tenant_id ON metric_points (tenant_id);
CREATE INDEX IF NOT EXISTS ix_metric_points_ts ON metric_points (ts);
CREATE INDEX IF NOT EXISTS ix_metric_points_tenant_host_ts ON metric_points (tenant_id, host_id, ts);
CREATE INDEX IF NOT EXISTS ix_metric_points_tenant_host_batch_ts ON metric_points (tenant_id, host_id, batch_id, ts);
CREATE TABLE IF NOT EXISTS disk_points (
    id INTEGER NOT NULL,
    tenant_id VARCHAR(64) NOT NULL,
    host_id INTEGER NOT NULL,
    batch_id VARCHAR(64) NOT NULL,
    ts DATETIME NOT NULL,
    mount VARCHAR(128) NOT NULL,
    pct FLOAT NOT NULL,
    used_gb FLOAT NOT NULL,
    total_gb FLOAT NOT NULL,
    PRIMARY KEY (id),
    FOREIGN KEY(host_id) REFERENCES hosts (id)
);
CREATE INDEX IF NOT EXISTS ix_disk_points_batch_id ON disk_points (batch_id);
CREATE INDEX IF NOT EXISTS ix_disk_points_host_id ON disk_points (host_id);
CREATE INDEX IF NOT EXISTS ix_disk_points_tenant_id ON disk_points (tenant_id);
CREATE INDEX IF NOT EXISTS ix_disk_points_ts ON disk_points (ts);
CREATE INDEX IF NOT EXISTS ix_disk_points_tenant_host_ts ON disk_points (tenant_id, host_id, ts);
CREATE INDEX IF NOT EXISTS ix_disk_points_tenant_host_batch_ts ON disk_points (tenant_id, host_id, batch_id, ts);
CREATE TABLE IF NOT EXISTS process_points (
    id INTEGER NOT NULL,
    tenant_id VARCHAR(64) NOT NULL,
    host_id INTEGER NOT NULL,
    batch_id VARCHAR(64) NOT NULL,
    ts DATETIME NOT NULL,
    pid INTEGER NOT NULL,
    name VARCHAR(128) NOT NULL,
    cpu_pct FLOAT NOT NULL,
    mem_mb FLOAT NOT NULL,
    PRIMARY KEY (id),
    FOREIGN KEY(host_id) REFERENCES hosts (id)
);
CREATE INDEX IF NOT EXISTS ix_process_points_batch_id ON process_points (batch_id);
CREATE INDEX IF NOT EXISTS ix_process_points_host_id ON process_points (host_id);
CREATE INDEX IF NOT EXISTS ix_process_points_tenant_id ON process_points (tenant_id);
CREATE INDEX IF NOT EXISTS ix_process_points_ts ON process_points (ts);
CREATE TABLE IF NOT EXISTS settings (
    tenant_id VARCHAR(64) NOT NULL,
    "key" VARCHAR(64) NOT NULL,
    value VARCHAR(256) NOT NULL,
    PRIMARY KEY (tenant_id, "key")
);
CREATE TABLE IF NOT EXISTS users (
    id INTEGER NOT NULL,
    tenant_id VARCHAR(64) NOT NULL,
    email VARCHAR(128) NOT NULL,
    password_hash VARCHAR(256) NOT NULL,
    role VARCHAR(16) NOT NULL,
    is_active BOOLEAN NOT NULL,
    created_at DATETIME NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (tenant_id, email)
);
CREATE INDEX IF NOT EXISTS ix_users_email ON users (email);
CREATE INDEX IF NOT EXISTS ix_users_tenant_id ON users (tenant_id);
CREATE TABLE IF NOT EXISTS email_codes (
    id INTEGER NOT NULL,
    tenant_id VARCHAR(64) NOT NULL,
    email VARCHAR(128) NOT NULL,
    purpose VARCHAR(32) NOT NULL,
    code_hash VARCHAR(64) NOT NULL,
    expires_at DATETIME NOT NULL,
    attempts INTEGER NOT NULL,
    created_at DATETIME NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (tenant_id, email, purpose)
);
CREATE INDEX IF NOT EXISTS ix_email_codes_email ON email_codes (email);
CREATE INDEX IF NOT EXISTS ix_email_codes_tenant_id ON email_codes (tenant_id);
CREATE TABLE IF NOT EXISTS email_code_log (
    id INTEGER NOT NULL,
    tenant_id VARCHAR(64) NOT NULL,
    email VARCHAR(128) NOT NULL,
    purpose VARCHAR(32) NOT NULL,
    sent_at DATETIME NOT NULL,
    PRIMARY KEY (id)
);
CREATE INDEX IF NOT EXISTS ix_email_code_log_email ON email_code_log (email);
CREATE INDEX IF NOT EXISTS ix_email_code_log_tenant_id ON email_code_log (tenant_id);
CREATE TABLE IF NOT EXISTS user_sessions (
    id INTEGER NOT NULL,
    tenant_id VARCHAR(64) NOT NULL,
    user_id INTEGER NOT NULL,
    token_hash VARCHAR(64) NOT NULL,
    expires_at DATETIME NOT NULL,
    created_at DATETIME NOT NULL,
    PRIMARY KEY (id),
    FOREIGN KEY(user_id) REFERENCES users (id)
);
CREATE INDEX IF NOT EXISTS ix_user_sessions_tenant_id ON user_sessions (tenant_id);
CREATE INDEX IF NOT EXISTS ix_user_sessions_token_hash ON user_sessions (token_hash);
CREATE INDEX IF NOT EXISTS ix_user_sessions_user_id ON user_sessions (user_id);
"#;

/// create_all + _ensure_host_lifecycle_columns equivalent. Idempotent.
pub fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA)?;
    ensure_columns(conn, "hosts", &[
        ("deleted", "ALTER TABLE hosts ADD COLUMN deleted BOOLEAN NOT NULL DEFAULT 0"),
        ("deleted_at", "ALTER TABLE hosts ADD COLUMN deleted_at DATETIME"),
        ("cleanup_confirmed", "ALTER TABLE hosts ADD COLUMN cleanup_confirmed BOOLEAN NOT NULL DEFAULT 0"),
        ("upgrade_status", "ALTER TABLE hosts ADD COLUMN upgrade_status VARCHAR(64) NOT NULL DEFAULT ''"),
        ("hostname", "ALTER TABLE hosts ADD COLUMN hostname VARCHAR(128) NOT NULL DEFAULT ''"),
        ("cpu_model", "ALTER TABLE hosts ADD COLUMN cpu_model VARCHAR(128) NOT NULL DEFAULT ''"),
        ("cpu_cores", "ALTER TABLE hosts ADD COLUMN cpu_cores INTEGER NOT NULL DEFAULT 0"),
        ("cpu_threads", "ALTER TABLE hosts ADD COLUMN cpu_threads INTEGER NOT NULL DEFAULT 0"),
        ("cpu_mhz", "ALTER TABLE hosts ADD COLUMN cpu_mhz FLOAT NOT NULL DEFAULT 0"),
        ("swap_total_gb", "ALTER TABLE hosts ADD COLUMN swap_total_gb FLOAT NOT NULL DEFAULT 0"),
        ("last_report_ip", "ALTER TABLE hosts ADD COLUMN last_report_ip VARCHAR(64) NOT NULL DEFAULT ''"),
        ("location", "ALTER TABLE hosts ADD COLUMN location VARCHAR(64) NOT NULL DEFAULT ''"),
        ("location_ip", "ALTER TABLE hosts ADD COLUMN location_ip VARCHAR(64) NOT NULL DEFAULT ''"),
        ("location_manual", "ALTER TABLE hosts ADD COLUMN location_manual BOOLEAN NOT NULL DEFAULT 0"),
        ("net_rx_bytes", "ALTER TABLE hosts ADD COLUMN net_rx_bytes INTEGER"),
        ("net_tx_bytes", "ALTER TABLE hosts ADD COLUMN net_tx_bytes INTEGER"),
        ("os_distro", "ALTER TABLE hosts ADD COLUMN os_distro VARCHAR(64) NOT NULL DEFAULT ''"),
    ])?;
    ensure_columns(conn, "metric_points", &[
        ("cpu_user_pct", "ALTER TABLE metric_points ADD COLUMN cpu_user_pct FLOAT"),
        ("cpu_system_pct", "ALTER TABLE metric_points ADD COLUMN cpu_system_pct FLOAT"),
    ])?;
    // Composite indexes are in SCHEMA above (IF NOT EXISTS), which also
    // covers pre-existing databases the way the Python startup does.
    Ok(())
}

fn ensure_columns(conn: &Connection, table: &str, cols: &[(&str, &str)]) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let existing: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<_, _>>()?;
    for (col, ddl) in cols {
        if !existing.iter().any(|c| c == col) {
            conn.execute_batch(ddl)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_parsing() {
        assert_eq!(parse_db_url("sqlite:///./argus.db"), "./argus.db");
        assert_eq!(parse_db_url("sqlite:////opt/argus/argus.db"), "/opt/argus/argus.db");
        assert_eq!(parse_db_url("sqlite://"), ":memory:");
        assert_eq!(parse_db_url("/tmp/x.db"), "/tmp/x.db");
    }

    #[test]
    fn schema_init_idempotent() {
        let conn = open(":memory:").unwrap();
        init_schema(&conn).unwrap();
        init_schema(&conn).unwrap();
        let n: i64 = conn
            .query_row("SELECT count(*) FROM sqlite_master WHERE type='index' AND name LIKE 'ix_%_tenant_host%'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 5);
    }
}
