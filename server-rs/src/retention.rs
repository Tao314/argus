//! Retention / downsampling: tiered rollups + raw pruning.
//!
//! Why: the Python server never deletes anything; production argus.db
//! reached 1.40 GB (~1.18M metric / 1.70M disk / 0.98M process points,
//! ~23 days at 6 hosts x 10 s sampling) and cold-cache overview took
//! ~23 s on the memory-tight sj2. This module bounds the database:
//!
//!   raw metric_points / disk_points   7 days   (ARGUS_RETENTION_RAW_DAYS)
//!   raw process_points                48 hours (ARGUS_RETENTION_PROCESS_HOURS)
//!   metric_rollup / disk_rollup 5 min 90 days  (ARGUS_RETENTION_ROLLUP_5M_DAYS)
//!   metric_rollup / disk_rollup 1 h   forever  (ARGUS_RETENTION_ROLLUP_1H_DAYS, 0 = keep)
//!   metric_batches                    pruned once empty + past raw cutoff
//!
//! Rollups store per-metric SUM + COUNT (not AVG), so history buckets
//! rebuilt from rollups are count-weighted means, the same statistic
//! the raw `AVG(...)` bucket query produces. See docs/rust-retention.md
//! for the full policy, the sealing watermark design, and caveats
//! (latest-batch preservation, late spool points, manual VACUUM).
//!
//! Safety invariants:
//! * A raw point is deleted only in the same transaction that folds it
//!   into both rollup grains (or, for late points, additively merges
//!   it). Crash mid-chunk rolls back both sides: idempotent.
//! * `sealed_until` (retention_state) is the watermark: rollups cover
//!   bucket_start < sealed_until, raw covers ts >= sealed_until. The
//!   two never overlap, so history never double-counts.
//! * The latest batch per (tenant, host) is never pruned: overview /
//!   detail / mounts / processes read it even for long-dead hosts.
//!   Its points are still folded into rollups when sealed (recorded
//!   in retention_preserved so they are never merged twice).
//! * Work is chunked (6 h of data per transaction, pause between
//!   chunks, per-run row + time caps) on its own connection, off the
//!   request path, WAL-friendly. Freed pages go to the freelist and
//!   are reused; the file only shrinks after a manual VACUUM.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};

use crate::timeutil;
use crate::AppState;

/// The 18 history metrics, in history-response order. Single source
/// of truth: handlers::HISTORY_METRICS aliases this.
pub const METRICS: &[&str] = &[
    "cpu_pct", "cpu_user_pct", "cpu_system_pct", "steal_pct", "iowait_pct",
    "mem_pct", "mem_used_gb", "swap_pct",
    "load1", "load5", "load15",
    "net_rx_mbps", "net_tx_mbps",
    "disk_pct", "disk_read_mbps", "disk_write_mbps",
    "ping_ms", "ping_loss_pct",
];

pub const GRAIN_5M: i64 = 300;
pub const GRAIN_1H: i64 = 3600;
/// One transaction seals at most this much wall-clock data.
const CHUNK_SEC: i64 = 6 * 3600;

#[derive(Debug, Clone)]
pub struct RetentionConfig {
    pub enabled: bool,
    pub raw_days: f64,
    pub process_hours: f64,
    pub rollup_5m_days: f64,
    /// 0 = keep 1 h rollups forever.
    pub rollup_1h_days: f64,
    pub interval_sec: u64,
    pub initial_delay_sec: u64,
    pub max_rows_per_run: i64,
    pub max_run_sec: u64,
    pub chunk_pause_ms: u64,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        RetentionConfig {
            enabled: true,
            raw_days: 7.0,
            process_hours: 48.0,
            rollup_5m_days: 90.0,
            rollup_1h_days: 0.0,
            interval_sec: 3600,
            initial_delay_sec: 300,
            max_rows_per_run: 300_000,
            max_run_sec: 120,
            chunk_pause_ms: 50,
        }
    }
}

fn env_f64(name: &str, default: f64) -> f64 {
    match std::env::var(name) {
        Ok(v) => v.trim().parse::<f64>().ok().filter(|x| x.is_finite()).unwrap_or_else(|| {
            eprintln!("[retention] ignoring invalid {name}={v:?}, using {default}");
            default
        }),
        Err(_) => default,
    }
}

fn env_u64(name: &str, default: u64) -> u64 {
    match std::env::var(name) {
        Ok(v) => v.trim().parse::<u64>().unwrap_or_else(|_| {
            eprintln!("[retention] ignoring invalid {name}={v:?}, using {default}");
            default
        }),
        Err(_) => default,
    }
}

impl RetentionConfig {
    pub fn from_env() -> Self {
        let d = RetentionConfig::default();
        let enabled = match std::env::var("ARGUS_RETENTION_ENABLED") {
            Ok(v) => !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off" | ""
            ),
            Err(_) => true,
        };
        RetentionConfig {
            enabled,
            // Clamps are guardrails against typos nuking history:
            // raw at least 6 h, 5 m rollups at least a day.
            raw_days: env_f64("ARGUS_RETENTION_RAW_DAYS", d.raw_days).clamp(0.25, 3650.0),
            process_hours: env_f64("ARGUS_RETENTION_PROCESS_HOURS", d.process_hours)
                .clamp(1.0, 24.0 * 365.0),
            rollup_5m_days: env_f64("ARGUS_RETENTION_ROLLUP_5M_DAYS", d.rollup_5m_days)
                .clamp(1.0, 3650.0),
            rollup_1h_days: env_f64("ARGUS_RETENTION_ROLLUP_1H_DAYS", d.rollup_1h_days)
                .clamp(0.0, 36500.0),
            interval_sec: env_u64("ARGUS_RETENTION_INTERVAL_SEC", d.interval_sec).clamp(60, 7 * 86400),
            initial_delay_sec: env_u64("ARGUS_RETENTION_INITIAL_DELAY_SEC", d.initial_delay_sec)
                .min(86400),
            max_rows_per_run: env_u64(
                "ARGUS_RETENTION_MAX_ROWS_PER_RUN",
                d.max_rows_per_run as u64,
            )
            .clamp(1_000, 100_000_000) as i64,
            max_run_sec: env_u64("ARGUS_RETENTION_MAX_RUN_SEC", d.max_run_sec).clamp(5, 3600),
            chunk_pause_ms: d.chunk_pause_ms,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct RetentionStats {
    pub sealed_until: i64,
    pub pruned_5m_until: i64,
    pub metric_deleted: i64,
    pub disk_deleted: i64,
    pub process_deleted: i64,
    pub batches_deleted: i64,
    pub rollup_5m_deleted: i64,
    pub rollup_1h_deleted: i64,
    /// Raw points additively merged because they arrived after their
    /// bucket was already sealed (spool backlog).
    pub late_merged_points: i64,
    pub chunks: i64,
    /// True when a per-run cap stopped work early; next run continues.
    pub capped: bool,
}

impl RetentionStats {
    fn rows_touched(&self) -> i64 {
        self.metric_deleted
            + self.disk_deleted
            + self.process_deleted
            + self.batches_deleted
            + self.rollup_5m_deleted
            + self.rollup_1h_deleted
    }
}

// ---------- schema ----------

pub fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    let metric_cols = METRICS
        .iter()
        .map(|m| format!("sum_{m} REAL, cnt_{m} INTEGER NOT NULL DEFAULT 0"))
        .collect::<Vec<_>>()
        .join(",\n    ");
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS metric_rollup (
            tenant_id TEXT NOT NULL,
            host_id INTEGER NOT NULL,
            grain_sec INTEGER NOT NULL,
            bucket_start INTEGER NOT NULL,
            min_ts TEXT,
            n_points INTEGER NOT NULL DEFAULT 0,
            {metric_cols},
            PRIMARY KEY (tenant_id, host_id, grain_sec, bucket_start)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS disk_rollup (
            tenant_id TEXT NOT NULL,
            host_id INTEGER NOT NULL,
            grain_sec INTEGER NOT NULL,
            bucket_start INTEGER NOT NULL,
            mount TEXT NOT NULL,
            min_ts TEXT,
            n_points INTEGER NOT NULL DEFAULT 0,
            sum_pct REAL,
            cnt_pct INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (tenant_id, host_id, grain_sec, bucket_start, mount)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS retention_state (
            key TEXT NOT NULL PRIMARY KEY,
            value INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS retention_preserved (
            tenant_id TEXT NOT NULL,
            host_id INTEGER NOT NULL,
            batch_id TEXT NOT NULL,
            PRIMARY KEY (tenant_id, host_id, batch_id)
         ) WITHOUT ROWID;"
    ))
}

fn get_state(conn: &Connection, key: &str) -> Option<i64> {
    conn.query_row(
        "SELECT value FROM retention_state WHERE key=?1",
        params![key],
        |r| r.get(0),
    )
    .ok()
}

fn set_state(conn: &Connection, key: &str, value: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO retention_state(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// (sealed_until, pruned_5m_until) epoch seconds; (0, 0) when
/// retention has never run (history then reads raw only, as before).
pub fn watermarks(conn: &Connection) -> (i64, i64) {
    (
        get_state(conn, "sealed_until").unwrap_or(0),
        get_state(conn, "pruned_5m_until").unwrap_or(0),
    )
}

// ---------- SQL fragments ----------

/// Epoch-second bucket start for a stored ts. strftime('%s') is exact
/// integer arithmetic (unlike the julianday float path in the legacy
/// raw history query, which we keep untouched for the raw-only path).
fn bucket_expr(grain: i64) -> String {
    format!("CAST(strftime('%s', p.ts) AS INTEGER) / {grain} * {grain}")
}

const NOT_LATEST: &str = "NOT EXISTS (SELECT 1 FROM retention_latest l
    WHERE l.tenant_id = p.tenant_id AND l.host_id = p.host_id
      AND l.batch_id = p.batch_id)";
const NOT_PRESERVED: &str = "NOT EXISTS (SELECT 1 FROM retention_preserved rp
    WHERE rp.tenant_id = p.tenant_id AND rp.host_id = p.host_id
      AND rp.batch_id = p.batch_id)";

/// Same predicates qualified by table name, for DELETE statements
/// (SQLite DELETE takes no table alias).
fn not_latest_of(table: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM retention_latest l
         WHERE l.tenant_id = {table}.tenant_id AND l.host_id = {table}.host_id
           AND l.batch_id = {table}.batch_id)"
    )
}
fn not_preserved_of(table: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM retention_preserved rp
         WHERE rp.tenant_id = {table}.tenant_id AND rp.host_id = {table}.host_id
           AND rp.batch_id = {table}.batch_id)"
    )
}

fn refresh_latest(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS retention_latest (
            tenant_id TEXT NOT NULL, host_id INTEGER NOT NULL,
            batch_id TEXT NOT NULL, PRIMARY KEY (tenant_id, host_id));
         DELETE FROM retention_latest;
         INSERT INTO retention_latest
         SELECT tenant_id, host_id, batch_id FROM metric_batches b
         WHERE b.id = (SELECT id FROM metric_batches
                       WHERE tenant_id = b.tenant_id AND host_id = b.host_id
                       ORDER BY received_at DESC, id DESC LIMIT 1);",
    )
}

/// Fold metric_points in [start_db, end_db) into metric_rollup at one
/// grain. `additive=false`: REPLACE (transition: raw is complete).
/// `additive=true`: add sums/counts (late points into a sealed bucket).
/// `extra` is an additional WHERE fragment over alias p (may be "").
fn fold_metric(
    conn: &Connection,
    grain: i64,
    start_db: &str,
    end_db: &str,
    additive: bool,
    extra: &str,
) -> rusqlite::Result<()> {
    let cols = METRICS
        .iter()
        .map(|m| format!("sum_{m}, cnt_{m}"))
        .collect::<Vec<_>>()
        .join(", ");
    let aggs = METRICS
        .iter()
        .map(|m| format!("SUM(p.{m}), COUNT(p.{m})"))
        .collect::<Vec<_>>()
        .join(", ");
    let bucket = bucket_expr(grain);
    let verb = if additive { "INSERT" } else { "INSERT OR REPLACE" };
    let conflict = if additive {
        let sums = METRICS
            .iter()
            .map(|m| {
                format!(
                    "sum_{m} = CASE WHEN cnt_{m} + excluded.cnt_{m} = 0 THEN NULL \
                     ELSE COALESCE(sum_{m}, 0) + COALESCE(excluded.sum_{m}, 0) END"
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let cnts = METRICS
            .iter()
            .map(|m| format!("cnt_{m} = cnt_{m} + excluded.cnt_{m}"))
            .collect::<Vec<_>>()
            .join(", ");
        // sums before cnts: the CASE reads the pre-update cnt either way.
        format!(
            "ON CONFLICT(tenant_id, host_id, grain_sec, bucket_start) DO UPDATE SET \
             min_ts = MIN(COALESCE(min_ts, excluded.min_ts), COALESCE(excluded.min_ts, min_ts)), \
             n_points = n_points + excluded.n_points, {sums}, {cnts}"
        )
    } else {
        String::new()
    };
    let sql = format!(
        "{verb} INTO metric_rollup
            (tenant_id, host_id, grain_sec, bucket_start, min_ts, n_points, {cols})
         SELECT p.tenant_id, p.host_id, {grain}, {bucket} AS b, MIN(p.ts), COUNT(*), {aggs}
         FROM metric_points p
         WHERE p.ts >= ?1 AND p.ts < ?2 {extra}
         GROUP BY p.tenant_id, p.host_id, b
         {conflict}"
    );
    conn.execute(&sql, params![start_db, end_db])?;
    Ok(())
}

fn fold_disk(
    conn: &Connection,
    grain: i64,
    start_db: &str,
    end_db: &str,
    additive: bool,
    extra: &str,
) -> rusqlite::Result<()> {
    let bucket = bucket_expr(grain);
    let verb = if additive { "INSERT" } else { "INSERT OR REPLACE" };
    let conflict = if additive {
        "ON CONFLICT(tenant_id, host_id, grain_sec, bucket_start, mount) DO UPDATE SET \
         min_ts = MIN(COALESCE(min_ts, excluded.min_ts), COALESCE(excluded.min_ts, min_ts)), \
         n_points = n_points + excluded.n_points, \
         sum_pct = CASE WHEN cnt_pct + excluded.cnt_pct = 0 THEN NULL \
                        ELSE COALESCE(sum_pct, 0) + COALESCE(excluded.sum_pct, 0) END, \
         cnt_pct = cnt_pct + excluded.cnt_pct"
            .to_string()
    } else {
        String::new()
    };
    let sql = format!(
        "{verb} INTO disk_rollup
            (tenant_id, host_id, grain_sec, bucket_start, mount, min_ts, n_points, sum_pct, cnt_pct)
         SELECT p.tenant_id, p.host_id, {grain}, {bucket} AS b, p.mount,
                MIN(p.ts), COUNT(*), SUM(p.pct), COUNT(p.pct)
         FROM disk_points p
         WHERE p.ts >= ?1 AND p.ts < ?2 {extra}
         GROUP BY p.tenant_id, p.host_id, b, p.mount
         {conflict}"
    );
    conn.execute(&sql, params![start_db, end_db])?;
    Ok(())
}

fn fold_both_grains(
    conn: &Connection,
    start_db: &str,
    end_db: &str,
    additive: bool,
    extra: &str,
) -> rusqlite::Result<()> {
    for grain in [GRAIN_5M, GRAIN_1H] {
        fold_metric(conn, grain, start_db, end_db, additive, extra)?;
        fold_disk(conn, grain, start_db, end_db, additive, extra)?;
    }
    Ok(())
}

/// Run `f` in one IMMEDIATE transaction; roll back on error.
fn txn<T>(
    conn: &Connection,
    f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    match f(conn) {
        Ok(v) => {
            conn.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

fn floor_to(epoch: i64, grain: i64) -> i64 {
    epoch.div_euclid(grain) * grain
}

fn db_str(epoch: i64) -> String {
    timeutil::fmt_db(epoch, 0)
}

/// Oldest raw epoch in [lo_db, hi_db) across metric+disk, optionally
/// excluding latest/preserved batches. None when empty.
fn oldest_raw_epoch(
    conn: &Connection,
    lo_db: &str,
    hi_db: &str,
    exclude_kept: bool,
) -> Option<i64> {
    let extra = if exclude_kept {
        format!("AND {NOT_LATEST} AND {NOT_PRESERVED}")
    } else {
        String::new()
    };
    let sql = format!(
        "SELECT MIN(e) FROM (
            SELECT MIN(CAST(strftime('%s', p.ts) AS INTEGER)) AS e
              FROM metric_points p WHERE p.ts >= ?1 AND p.ts < ?2 {extra}
            UNION ALL
            SELECT MIN(CAST(strftime('%s', p.ts) AS INTEGER))
              FROM disk_points p WHERE p.ts >= ?1 AND p.ts < ?2 {extra})"
    );
    conn.query_row(&sql, params![lo_db, hi_db], |r| r.get::<_, Option<i64>>(0))
        .ok()
        .flatten()
}

// ---------- one retention pass ----------

pub fn run_once(
    conn: &Connection,
    cfg: &RetentionConfig,
    now_epoch: i64,
) -> rusqlite::Result<RetentionStats> {
    let started = Instant::now();
    let mut stats = RetentionStats::default();
    ensure_schema(conn)?;
    refresh_latest(conn)?;

    // Sealing frontier: raw older than this gets folded + deleted.
    // Hour-aligned so a 1 h rollup bucket is never half-sealed.
    let merge_cutoff = floor_to(now_epoch - (cfg.raw_days * 86400.0) as i64, GRAIN_1H);
    let mut sealed = match get_state(conn, "sealed_until") {
        Some(v) => v,
        None => {
            // First run: start at the oldest raw point (nothing older
            // exists to seal); late points older than that are handled
            // by the additive path from then on.
            let init = oldest_raw_epoch(conn, "", &db_str(now_epoch + 86400), false)
                .map(|e| floor_to(e, GRAIN_1H))
                .unwrap_or(merge_cutoff);
            txn(conn, |c| set_state(c, "sealed_until", init))?;
            init
        }
    };
    let mut pruned_5m = get_state(conn, "pruned_5m_until").unwrap_or(0);

    let budget_left = |stats: &RetentionStats| -> bool {
        stats.rows_touched() < cfg.max_rows_per_run
            && started.elapsed() < Duration::from_secs(cfg.max_run_sec)
    };
    let pause = || {
        if cfg.chunk_pause_ms > 0 {
            std::thread::sleep(Duration::from_millis(cfg.chunk_pause_ms));
        }
    };

    // 0. Preserved batches that are no longer latest: their sealed
    //    points are already in the rollups; drop the kept raw copies.
    //    Only ts < sealed (unmerged points must survive to transition).
    {
        let sealed_db = db_str(sealed);
        let (m, d, p) = txn(conn, |c| {
            let del = |table: &str| {
                format!(
                    "DELETE FROM {table} WHERE {table}.ts < ?1
                       AND EXISTS (SELECT 1 FROM retention_preserved rp
                           WHERE rp.tenant_id = {table}.tenant_id
                             AND rp.host_id = {table}.host_id
                             AND rp.batch_id = {table}.batch_id)
                       AND {}",
                    not_latest_of(table)
                )
            };
            let m = c.execute(&del("metric_points"), params![sealed_db])? as i64;
            let d = c.execute(&del("disk_points"), params![sealed_db])? as i64;
            let p = c.execute(&del("process_points"), params![sealed_db])? as i64;
            // Forget preserved rows whose points are fully gone.
            c.execute(
                "DELETE FROM retention_preserved
                 WHERE NOT EXISTS (SELECT 1 FROM retention_latest l
                     WHERE l.tenant_id = retention_preserved.tenant_id
                       AND l.host_id = retention_preserved.host_id
                       AND l.batch_id = retention_preserved.batch_id)
                   AND NOT EXISTS (SELECT 1 FROM metric_points p
                     WHERE p.tenant_id = retention_preserved.tenant_id
                       AND p.host_id = retention_preserved.host_id
                       AND p.batch_id = retention_preserved.batch_id)
                   AND NOT EXISTS (SELECT 1 FROM disk_points p
                     WHERE p.tenant_id = retention_preserved.tenant_id
                       AND p.host_id = retention_preserved.host_id
                       AND p.batch_id = retention_preserved.batch_id)",
                [],
            )?;
            Ok((m, d, p))
        })?;
        stats.metric_deleted += m;
        stats.disk_deleted += d;
        stats.process_deleted += p;
    }

    // 1. Late points: raw ts < sealed that is neither latest-batch nor
    //    already-merged preserved data (spool backlog arriving after
    //    sealing). Additively merge, then delete, same transaction.
    loop {
        if !budget_left(&stats) {
            stats.capped = true;
            break;
        }
        let Some(oldest) = oldest_raw_epoch(conn, "", &db_str(sealed), true) else {
            break;
        };
        let chunk_start = floor_to(oldest, GRAIN_1H);
        let chunk_end = (chunk_start + CHUNK_SEC).min(sealed);
        let (s_db, e_db) = (db_str(chunk_start), db_str(chunk_end));
        let extra = format!("AND {NOT_LATEST} AND {NOT_PRESERVED}");
        let (m, d) = txn(conn, |c| {
            fold_both_grains(c, &s_db, &e_db, true, &extra)?;
            let m = c.execute(
                &format!(
                    "DELETE FROM metric_points WHERE ts >= ?1 AND ts < ?2 AND {} AND {}",
                    not_latest_of("metric_points"),
                    not_preserved_of("metric_points")
                ),
                params![s_db, e_db],
            )? as i64;
            let d = c.execute(
                &format!(
                    "DELETE FROM disk_points WHERE ts >= ?1 AND ts < ?2 AND {} AND {}",
                    not_latest_of("disk_points"),
                    not_preserved_of("disk_points")
                ),
                params![s_db, e_db],
            )? as i64;
            Ok((m, d))
        })?;
        stats.late_merged_points += m + d;
        stats.metric_deleted += m;
        stats.disk_deleted += d;
        stats.chunks += 1;
        if m + d == 0 {
            break; // cannot progress (should not happen); avoid spinning
        }
        pause();
    }

    // 2. Transition: seal [sealed, merge_cutoff) chunk by chunk.
    //    Aggregate REPLACE from complete raw + delete (except latest
    //    batch) + advance watermark, all in one transaction per chunk.
    while sealed < merge_cutoff {
        if !budget_left(&stats) {
            stats.capped = true;
            break;
        }
        // Skip empty stretches (new install, ancient stray point).
        match oldest_raw_epoch(conn, &db_str(sealed), &db_str(merge_cutoff), false) {
            None => {
                txn(conn, |c| set_state(c, "sealed_until", merge_cutoff))?;
                sealed = merge_cutoff;
                break;
            }
            Some(oldest) if floor_to(oldest, GRAIN_1H) > sealed => {
                sealed = floor_to(oldest, GRAIN_1H).min(merge_cutoff);
                txn(conn, |c| set_state(c, "sealed_until", sealed))?;
                continue;
            }
            _ => {}
        }
        let chunk_end = (sealed + CHUNK_SEC).min(merge_cutoff);
        let (s_db, e_db) = (db_str(sealed), db_str(chunk_end));
        let (m, d) = txn(conn, |c| {
            fold_both_grains(c, &s_db, &e_db, false, "")?;
            // Record latest batches folded-but-kept in this chunk.
            c.execute(
                "INSERT OR IGNORE INTO retention_preserved
                 SELECT p.tenant_id, p.host_id, p.batch_id FROM metric_points p
                 WHERE p.ts >= ?1 AND p.ts < ?2
                   AND EXISTS (SELECT 1 FROM retention_latest l
                     WHERE l.tenant_id = p.tenant_id AND l.host_id = p.host_id
                       AND l.batch_id = p.batch_id)
                 UNION
                 SELECT p.tenant_id, p.host_id, p.batch_id FROM disk_points p
                 WHERE p.ts >= ?1 AND p.ts < ?2
                   AND EXISTS (SELECT 1 FROM retention_latest l
                     WHERE l.tenant_id = p.tenant_id AND l.host_id = p.host_id
                       AND l.batch_id = p.batch_id)",
                params![s_db, e_db],
            )?;
            let m = c.execute(
                &format!(
                    "DELETE FROM metric_points WHERE ts >= ?1 AND ts < ?2 AND {}",
                    not_latest_of("metric_points")
                ),
                params![s_db, e_db],
            )? as i64;
            let d = c.execute(
                &format!(
                    "DELETE FROM disk_points WHERE ts >= ?1 AND ts < ?2 AND {}",
                    not_latest_of("disk_points")
                ),
                params![s_db, e_db],
            )? as i64;
            set_state(c, "sealed_until", chunk_end)?;
            Ok((m, d))
        })?;
        stats.metric_deleted += m;
        stats.disk_deleted += d;
        stats.chunks += 1;
        sealed = chunk_end;
        pause();
    }

    // 3. Process points: short-lived, no rollup (overview only ever
    //    shows the latest batch's processes).
    {
        let cutoff_db = db_str(now_epoch - (cfg.process_hours * 3600.0) as i64);
        loop {
            if !budget_left(&stats) {
                stats.capped = true;
                break;
            }
            let n = txn(conn, |c| {
                c.execute(
                    &format!(
                        "DELETE FROM process_points WHERE id IN (
                            SELECT p.id FROM process_points p
                            WHERE p.ts < ?1 AND {NOT_LATEST} LIMIT 20000)"
                    ),
                    params![cutoff_db],
                )
                .map(|n| n as i64)
            })?;
            stats.process_deleted += n;
            if n < 20000 {
                break;
            }
            stats.chunks += 1;
            pause();
        }
    }

    // 4. Expire 5 m rollups past their horizon (1 h rollups already
    //    cover the same span, folded from raw at seal time). Never
    //    prune past sealed_until: history partitions at pruned_5m.
    {
        let target = floor_to(
            now_epoch - (cfg.rollup_5m_days * 86400.0) as i64,
            GRAIN_1H,
        )
        .min(sealed);
        if pruned_5m == 0 {
            // First run: start at the oldest 5 m bucket, not epoch 0
            // (chunking up from 0 would spin thousands of empty rounds).
            let oldest: Option<i64> = conn
                .query_row(
                    "SELECT MIN(bucket_start) FROM (
                        SELECT MIN(bucket_start) AS bucket_start FROM metric_rollup
                         WHERE grain_sec = ?1
                        UNION ALL
                        SELECT MIN(bucket_start) FROM disk_rollup
                         WHERE grain_sec = ?1)",
                    params![GRAIN_5M],
                    |r| r.get::<_, Option<i64>>(0),
                )
                .ok()
                .flatten();
            pruned_5m = oldest
                .map(|e| floor_to(e, GRAIN_1H))
                .unwrap_or(target)
                .min(target);
            txn(conn, |c| set_state(c, "pruned_5m_until", pruned_5m))?;
        }
        if target > pruned_5m {
            loop {
                if !budget_left(&stats) {
                    stats.capped = true;
                    break;
                }
                let chunk_end = (pruned_5m + 7 * 86400).min(target);
                let n = txn(conn, |c| {
                    let a = c.execute(
                        "DELETE FROM metric_rollup WHERE grain_sec = ?1 AND bucket_start < ?2",
                        params![GRAIN_5M, chunk_end],
                    )? as i64;
                    let b = c.execute(
                        "DELETE FROM disk_rollup WHERE grain_sec = ?1 AND bucket_start < ?2",
                        params![GRAIN_5M, chunk_end],
                    )? as i64;
                    set_state(c, "pruned_5m_until", chunk_end)?;
                    Ok(a + b)
                })?;
                stats.rollup_5m_deleted += n;
                stats.chunks += 1;
                pruned_5m = chunk_end;
                if pruned_5m >= target {
                    break;
                }
                pause();
            }
        }
        // Late merges may have recreated 5 m rows below the watermark;
        // the 1 h grain already includes them, so sweep them up.
        if pruned_5m > 0 && budget_left(&stats) {
            let n = txn(conn, |c| {
                let a = c.execute(
                    "DELETE FROM metric_rollup WHERE grain_sec = ?1 AND bucket_start < ?2",
                    params![GRAIN_5M, pruned_5m],
                )? as i64;
                let b = c.execute(
                    "DELETE FROM disk_rollup WHERE grain_sec = ?1 AND bucket_start < ?2",
                    params![GRAIN_5M, pruned_5m],
                )? as i64;
                Ok(a + b)
            })?;
            stats.rollup_5m_deleted += n;
        }
    }

    // 5. Expire 1 h rollups only if a finite horizon is configured.
    if cfg.rollup_1h_days > 0.0 {
        let target = floor_to(now_epoch - (cfg.rollup_1h_days * 86400.0) as i64, GRAIN_1H);
        loop {
            if !budget_left(&stats) {
                stats.capped = true;
                break;
            }
            let oldest: Option<i64> = conn
                .query_row(
                    "SELECT MIN(bucket_start) FROM (
                        SELECT MIN(bucket_start) AS bucket_start FROM metric_rollup
                         WHERE grain_sec = ?1 AND bucket_start < ?2
                        UNION ALL
                        SELECT MIN(bucket_start) FROM disk_rollup
                         WHERE grain_sec = ?1 AND bucket_start < ?2)",
                    params![GRAIN_1H, target],
                    |r| r.get::<_, Option<i64>>(0),
                )
                .ok()
                .flatten();
            let Some(oldest) = oldest else { break };
            let chunk_end = (oldest + 30 * 86400).min(target);
            let n = txn(conn, |c| {
                let a = c.execute(
                    "DELETE FROM metric_rollup
                     WHERE grain_sec = ?1 AND bucket_start >= ?2 AND bucket_start < ?3",
                    params![GRAIN_1H, oldest, chunk_end],
                )? as i64;
                let b = c.execute(
                    "DELETE FROM disk_rollup
                     WHERE grain_sec = ?1 AND bucket_start >= ?2 AND bucket_start < ?3",
                    params![GRAIN_1H, oldest, chunk_end],
                )? as i64;
                Ok(a + b)
            })?;
            stats.rollup_1h_deleted += n;
            stats.chunks += 1;
            if chunk_end >= target {
                break;
            }
            pause();
        }
    }

    // 6. Empty batches past the raw cutoff (never the latest batch;
    //    a batch with any surviving point is kept, which also covers
    //    future-ts / preserved points).
    {
        let cutoff_db = db_str(merge_cutoff);
        loop {
            if !budget_left(&stats) {
                stats.capped = true;
                break;
            }
            let n = txn(conn, |c| {
                c.execute(
                    "DELETE FROM metric_batches WHERE id IN (
                        SELECT b.id FROM metric_batches b
                        WHERE b.received_at < ?1
                          AND NOT EXISTS (SELECT 1 FROM retention_latest l
                              WHERE l.tenant_id = b.tenant_id AND l.host_id = b.host_id
                                AND l.batch_id = b.batch_id)
                          AND NOT EXISTS (SELECT 1 FROM metric_points p
                              WHERE p.tenant_id = b.tenant_id AND p.host_id = b.host_id
                                AND p.batch_id = b.batch_id)
                          AND NOT EXISTS (SELECT 1 FROM disk_points p
                              WHERE p.tenant_id = b.tenant_id AND p.host_id = b.host_id
                                AND p.batch_id = b.batch_id)
                          AND NOT EXISTS (SELECT 1 FROM process_points p
                              WHERE p.tenant_id = b.tenant_id AND p.host_id = b.host_id
                                AND p.batch_id = b.batch_id)
                        LIMIT 20000)",
                    params![cutoff_db],
                )
                .map(|n| n as i64)
            })?;
            stats.batches_deleted += n;
            if n < 20000 {
                break;
            }
            stats.chunks += 1;
            pause();
        }
    }

    stats.sealed_until = sealed;
    stats.pruned_5m_until = pruned_5m;
    let _ = txn(conn, |c| set_state(c, "last_run_at", now_epoch));
    // Passive checkpoint: fold the WAL back without blocking readers.
    let _ = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
        r.get::<_, i64>(0)
    });
    Ok(stats)
}

// ---------- history over rollups + raw ----------

/// History points for a window that reaches before sealed_until:
/// three disjoint segments (1 h rollup < pruned_5m <= 5 m rollup <
/// sealed_until <= raw), each contributing SUM/COUNT per history
/// bucket; the outer query takes the count-weighted mean. Bucket
/// assignment is by segment bucket_start (rollup) / point ts (raw),
/// so a rollup bucket straddling a history-bucket boundary lands
/// wholly in the bucket containing its start — the only deviation
/// from the raw AVG, bounded by one rollup grain (5 m / 1 h) of
/// phase shift at boundaries. `ts` is the earliest contributing
/// min_ts, as in the raw query.
pub fn merged_history_main(
    conn: &Connection,
    bucket_sec: i64,
    tenant: &str,
    host_id: i64,
    start_epoch: i64,
    sealed_until: i64,
    pruned_5m_until: i64,
) -> Vec<Value> {
    let seg_rollup = |grain: i64| {
        let cols = METRICS
            .iter()
            .map(|m| format!("sum_{m} AS s_{m}, cnt_{m} AS c_{m}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "SELECT bucket_start / {bucket_sec} AS b, min_ts AS mts, {cols}
             FROM metric_rollup
             WHERE tenant_id = ?1 AND host_id = ?2 AND grain_sec = {grain}
               AND bucket_start >= ?3 AND bucket_start < ?4"
        )
    };
    let raw_cols = METRICS
        .iter()
        .map(|m| format!("SUM({m}) AS s_{m}, COUNT({m}) AS c_{m}"))
        .collect::<Vec<_>>()
        .join(", ");
    let outer = METRICS
        .iter()
        .map(|m| {
            format!(
                "CASE WHEN SUM(c_{m}) > 0 THEN SUM(s_{m}) / SUM(c_{m}) END AS {m}"
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    // ?1 tenant ?2 host ?3 1h-lo ?4 pruned ?5 5m-lo ?6 sealed ?7 sealed-db
    let sql = format!(
        "WITH seg AS (
            {h1}
            UNION ALL
            SELECT bucket_start / {bucket_sec} AS b, min_ts AS mts, {cols5}
            FROM metric_rollup
            WHERE tenant_id = ?1 AND host_id = ?2 AND grain_sec = {GRAIN_5M}
              AND bucket_start >= ?5 AND bucket_start < ?6
            UNION ALL
            SELECT CAST(strftime('%s', ts) AS INTEGER) / {bucket_sec} AS b,
                   MIN(ts) AS mts, {raw_cols}
            FROM metric_points
            WHERE tenant_id = ?1 AND host_id = ?2 AND ts >= ?7
            GROUP BY b
         )
         SELECT b, MIN(mts) AS ts, {outer} FROM seg GROUP BY b ORDER BY b ASC",
        h1 = seg_rollup(GRAIN_1H),
        cols5 = METRICS
            .iter()
            .map(|m| format!("sum_{m} AS s_{m}, cnt_{m} AS c_{m}"))
            .collect::<Vec<_>>()
            .join(", "),
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let rows = stmt.query_map(
        params![
            tenant,
            host_id,
            floor_to(start_epoch, GRAIN_1H),
            pruned_5m_until,
            floor_to(start_epoch, GRAIN_5M).max(pruned_5m_until),
            sealed_until,
            db_str(sealed_until),
        ],
        |r| {
            let ts: Option<String> = r.get(1)?;
            let mut obj = Map::new();
            obj.insert(
                "ts".into(),
                match ts {
                    Some(t) if !t.ends_with('Z') => json!(format!("{t}Z")),
                    Some(t) => json!(t),
                    None => Value::Null,
                },
            );
            for (i, m) in METRICS.iter().enumerate() {
                obj.insert(m.to_string(), json!(r.get::<_, Option<f64>>(2 + i)?));
            }
            Ok(Value::Object(obj))
        },
    );
    match rows {
        Ok(it) => it.flatten().collect(),
        Err(_) => Vec::new(),
    }
}

/// Disk-mount counterpart of merged_history_main (pct only).
pub fn merged_history_disk(
    conn: &Connection,
    bucket_sec: i64,
    tenant: &str,
    host_id: i64,
    start_epoch: i64,
    sealed_until: i64,
    pruned_5m_until: i64,
) -> Vec<Value> {
    let sql = format!(
        "WITH seg AS (
            SELECT mount, bucket_start / {bucket_sec} AS b, min_ts AS mts,
                   sum_pct AS s, cnt_pct AS c
            FROM disk_rollup
            WHERE tenant_id = ?1 AND host_id = ?2 AND grain_sec = {GRAIN_1H}
              AND bucket_start >= ?3 AND bucket_start < ?4
            UNION ALL
            SELECT mount, bucket_start / {bucket_sec} AS b, min_ts AS mts,
                   sum_pct AS s, cnt_pct AS c
            FROM disk_rollup
            WHERE tenant_id = ?1 AND host_id = ?2 AND grain_sec = {GRAIN_5M}
              AND bucket_start >= ?5 AND bucket_start < ?6
            UNION ALL
            SELECT mount,
                   CAST(strftime('%s', ts) AS INTEGER) / {bucket_sec} AS b,
                   MIN(ts) AS mts, SUM(pct) AS s, COUNT(pct) AS c
            FROM disk_points
            WHERE tenant_id = ?1 AND host_id = ?2 AND ts >= ?7
            GROUP BY mount, b
         )
         SELECT mount, b, MIN(mts) AS ts,
                CASE WHEN SUM(c) > 0 THEN SUM(s) / SUM(c) END AS pct
         FROM seg GROUP BY mount, b ORDER BY mount, b ASC"
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let rows = stmt.query_map(
        params![
            tenant,
            host_id,
            floor_to(start_epoch, GRAIN_1H),
            pruned_5m_until,
            floor_to(start_epoch, GRAIN_5M).max(pruned_5m_until),
            sealed_until,
            db_str(sealed_until),
        ],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<f64>>(3)?,
            ))
        },
    );
    let mut by_mount: Vec<(String, Vec<Value>)> = Vec::new();
    if let Ok(it) = rows {
        for (mount, ts, pct) in it.flatten() {
            let point = json!({
                "ts": match ts {
                    Some(t) if !t.ends_with('Z') => json!(format!("{t}Z")),
                    Some(t) => json!(t),
                    None => Value::Null,
                },
                "pct": pct,
            });
            match by_mount.iter_mut().find(|(m, _)| *m == mount) {
                Some((_, pts)) => pts.push(point),
                None => by_mount.push((mount, vec![point])),
            }
        }
    }
    by_mount
        .into_iter()
        .map(|(mount, points)| json!({"mount": mount, "points": points}))
        .collect()
}

// ---------- background task ----------

pub fn spawn(state: Arc<AppState>) {
    let cfg = RetentionConfig::from_env();
    // Create rollup/state tables up front even when disabled: if a
    // previous run already sealed raw data, history must keep reading
    // rollups after the operator turns pruning off.
    if let Ok(conn) = state.db.lock() {
        if let Err(e) = ensure_schema(&conn) {
            eprintln!("[retention] schema init failed: {e}");
        }
    }
    if !cfg.enabled {
        eprintln!("[retention] disabled via ARGUS_RETENTION_ENABLED");
        return;
    }
    if state.db_path == ":memory:" {
        eprintln!("[retention] in-memory database, background task skipped");
        return;
    }
    eprintln!(
        "[retention] raw {}d, process {}h, 5m rollup {}d, 1h rollup {}, \
         every {}s after {}s delay, cap {} rows / {}s per run",
        cfg.raw_days,
        cfg.process_hours,
        cfg.rollup_5m_days,
        if cfg.rollup_1h_days > 0.0 {
            format!("{}d", cfg.rollup_1h_days)
        } else {
            "forever".to_string()
        },
        cfg.interval_sec,
        cfg.initial_delay_sec,
        cfg.max_rows_per_run,
        cfg.max_run_sec,
    );
    let db_path = state.db_path.clone();
    std::thread::Builder::new()
        .name("argus-retention".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_secs(cfg.initial_delay_sec));
            loop {
                match crate::db::open(&db_path) {
                    Ok(conn) => {
                        let t0 = Instant::now();
                        match run_once(&conn, &cfg, timeutil::now_unix()) {
                            Ok(s) => eprintln!(
                                "[retention] sealed_until={} pruned_5m_until={} \
                                 deleted metric={} disk={} process={} batches={} \
                                 rollup5m={} rollup1h={} late_merged={} chunks={} \
                                 capped={} in {:.1}s",
                                s.sealed_until,
                                s.pruned_5m_until,
                                s.metric_deleted,
                                s.disk_deleted,
                                s.process_deleted,
                                s.batches_deleted,
                                s.rollup_5m_deleted,
                                s.rollup_1h_deleted,
                                s.late_merged_points,
                                s.chunks,
                                s.capped,
                                t0.elapsed().as_secs_f64(),
                            ),
                            Err(e) => eprintln!("[retention] run failed: {e}"),
                        }
                    }
                    Err(e) => eprintln!("[retention] cannot open db: {e}"),
                }
                std::thread::sleep(Duration::from_secs(cfg.interval_sec));
            }
        })
        .expect("spawn retention thread");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    // Fixed "now": 2026-12-24T12:00:00Z.
    const NOW: i64 = 1_798_142_400;

    fn test_cfg() -> RetentionConfig {
        RetentionConfig {
            chunk_pause_ms: 0,
            ..RetentionConfig::default()
        }
    }

    fn seed_db() -> Connection {
        let conn = db::open(":memory:").unwrap();
        db::init_schema(&conn).unwrap();
        ensure_schema(&conn).unwrap();
        for id in [1i64, 2] {
            conn.execute(
                "INSERT INTO hosts(id, tenant_id, agent_id, name, os, arch, cpu_cores,
                    mem_total_gb, metric_scope, hostname, cpu_model, cpu_threads, cpu_mhz,
                    swap_total_gb, last_report_ip, bootstrap_token_hash, bootstrap_used,
                    agent_token_hash, agent_version, upgrade_status, restart_count,
                    spool_backlog, report_interval_sec, sample_interval_sec, deleted,
                    cleanup_confirmed, created_at)
                 VALUES(?1, 'default', ?2, 'h', '', '', 0, 0, 'host', '', '', 0, 0, 0, '',
                        '', 0, '', '', '', 0, 0, 120, 10, 0, 0, ?3)",
                params![id, format!("agt_{id}"), db_str(NOW - 30 * 86400)],
            )
            .unwrap();
        }
        conn
    }

    fn add_batch(conn: &Connection, host: i64, batch: &str, received_epoch: i64) {
        conn.execute(
            "INSERT INTO metric_batches(tenant_id, host_id, batch_id, point_count, received_at)
             VALUES('default', ?1, ?2, 0, ?3)",
            params![host, batch, db_str(received_epoch)],
        )
        .unwrap();
    }

    fn add_point(conn: &Connection, host: i64, batch: &str, epoch: i64, cpu: Option<f64>) {
        conn.execute(
            "INSERT INTO metric_points(tenant_id, host_id, batch_id, ts, cpu_pct, mem_pct)
             VALUES('default', ?1, ?2, ?3, ?4, ?5)",
            params![host, batch, db_str(epoch), cpu, cpu.map(|c| c + 10.0)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO disk_points(tenant_id, host_id, batch_id, ts, mount, pct, used_gb, total_gb)
             VALUES('default', ?1, ?2, ?3, '/', ?4, 50.0, 100.0)",
            params![host, batch, db_str(epoch), cpu.unwrap_or(40.0)],
        )
        .unwrap();
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// Host 1: points every 10 min for 20 days ending at NOW, in
    /// daily batches; cpu = (epoch/600 % 50), every 7th point NULL.
    fn seed_host1(conn: &Connection) {
        let start = NOW - 20 * 86400;
        for day in 0..20 {
            let batch = format!("b{day}");
            add_batch(conn, 1, &batch, start + day * 86400 + 86399);
            for i in 0..144 {
                let epoch = start + day * 86400 + i * 600;
                let cpu = if (epoch / 600) % 7 == 0 {
                    None
                } else {
                    Some(((epoch / 600) % 50) as f64)
                };
                add_point(conn, 1, &batch, epoch, cpu);
            }
        }
        add_batch(conn, 1, "latest", NOW);
        add_point(conn, 1, "latest", NOW, Some(33.0));
        // Processes: old batch + latest batch.
        conn.execute(
            "INSERT INTO process_points(tenant_id, host_id, batch_id, ts, pid, name, cpu_pct, mem_mb)
             VALUES('default', 1, 'b0', ?1, 1, 'old', 1.0, 1.0)",
            params![db_str(NOW - 10 * 86400)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO process_points(tenant_id, host_id, batch_id, ts, pid, name, cpu_pct, mem_mb)
             VALUES('default', 1, 'latest', ?1, 2, 'new', 2.0, 2.0)",
            params![db_str(NOW)],
        )
        .unwrap();
    }

    #[test]
    fn seals_old_raw_keeps_recent_and_latest() {
        let conn = seed_db();
        seed_host1(&conn);
        // Dead host 2: only an old batch, which is its latest.
        add_batch(&conn, 2, "dead", NOW - 15 * 86400);
        add_point(&conn, 2, "dead", NOW - 15 * 86400, Some(11.0));
        conn.execute(
            "INSERT INTO process_points(tenant_id, host_id, batch_id, ts, pid, name, cpu_pct, mem_mb)
             VALUES('default', 2, 'dead', ?1, 3, 'x', 1.0, 1.0)",
            params![db_str(NOW - 15 * 86400)],
        )
        .unwrap();

        let stats = run_once(&conn, &test_cfg(), NOW).unwrap();
        // Raw kept: last 7 days of host 1 (7*144 + latest) + dead host point.
        let raw = count(&conn, "SELECT count(*) FROM metric_points WHERE host_id=1");
        assert_eq!(raw, 7 * 144 + 1, "stats={stats:?}");
        assert_eq!(count(&conn, "SELECT count(*) FROM metric_points WHERE host_id=2"), 1);
        assert_eq!(count(&conn, "SELECT count(*) FROM disk_points WHERE host_id=2"), 1);
        // Sealed frontier is hour-aligned, ~7 days ago.
        assert_eq!(stats.sealed_until % 3600, 0);
        assert!(stats.sealed_until <= NOW - 7 * 86400);
        assert!(stats.sealed_until > NOW - 7 * 86400 - 3600);
        // Rollups exist at both grains covering the sealed span.
        assert!(count(&conn, "SELECT count(*) FROM metric_rollup WHERE grain_sec=300") > 0);
        assert!(count(&conn, "SELECT count(*) FROM metric_rollup WHERE grain_sec=3600") > 0);
        // Old process pruned, latest-batch processes kept (both hosts).
        assert_eq!(count(&conn, "SELECT count(*) FROM process_points"), 2);
        // Empty old batches pruned; latest + recent kept.
        assert_eq!(
            count(&conn, "SELECT count(*) FROM metric_batches WHERE host_id=1 AND batch_id='b0'"),
            0
        );
        assert_eq!(
            count(&conn, "SELECT count(*) FROM metric_batches WHERE batch_id IN ('latest','dead')"),
            2
        );
    }

    #[test]
    fn rollup_weighted_mean_matches_raw() {
        let conn = seed_db();
        seed_host1(&conn);
        // Ground truth from raw before pruning: 30 d window, bucket
        // 5184 s (the 30d history bucket), plain AVG like legacy SQL.
        let bucket = 5184i64;
        let truth: Vec<(i64, Option<f64>)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT CAST(strftime('%s', ts) AS INTEGER) / ?1 AS b, AVG(cpu_pct)
                     FROM metric_points WHERE host_id=1 GROUP BY b ORDER BY b",
                )
                .unwrap();
            stmt.query_map(params![bucket], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<f64>>(1)?))
            })
            .unwrap()
            .flatten()
            .collect()
        };
        run_once(&conn, &test_cfg(), NOW).unwrap();
        let (sealed, pruned) = watermarks(&conn);
        let pts = merged_history_main(
            &conn, bucket, "default", 1, NOW - 30 * 86400, sealed, pruned,
        );
        assert_eq!(pts.len(), truth.len());
        let mut max_dev = 0.0f64;
        for (p, (_, want)) in pts.iter().zip(truth.iter()) {
            let got = p["cpu_pct"].as_f64();
            match (got, want) {
                (Some(g), Some(w)) => max_dev = max_dev.max((g - w).abs()),
                (None, None) => {}
                _ => panic!("null mismatch got={got:?} want={want:?}"),
            }
        }
        // Only boundary phase shift (<=5 m grain vs 5184 s bucket on a
        // sawtooth signal) may deviate; weighted means are exact.
        assert!(max_dev < 1.0, "max_dev={max_dev}");
    }

    #[test]
    fn idempotent_and_late_point_merges_once() {
        let conn = seed_db();
        seed_host1(&conn);
        run_once(&conn, &test_cfg(), NOW).unwrap();
        let sums = |c: &Connection| -> (f64, i64) {
            c.query_row(
                "SELECT COALESCE(SUM(sum_cpu_pct),0), COALESCE(SUM(cnt_cpu_pct),0)
                 FROM metric_rollup WHERE grain_sec=300 AND host_id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        let before = sums(&conn);
        let stats2 = run_once(&conn, &test_cfg(), NOW).unwrap();
        assert_eq!(stats2.metric_deleted, 0);
        assert_eq!(sums(&conn), before);

        // Late spool point 10 days old in a non-latest batch
        // (received before the current latest batch): merged once.
        add_batch(&conn, 1, "spool", NOW - 3600);
        add_point(&conn, 1, "spool", NOW - 10 * 86400, Some(100.0));
        let stats3 = run_once(&conn, &test_cfg(), NOW).unwrap();
        assert_eq!(stats3.late_merged_points, 2); // metric + disk
        let after = sums(&conn);
        assert_eq!(after.1, before.1 + 1);
        assert!((after.0 - before.0 - 100.0).abs() < 1e-9);
        assert_eq!(
            count(&conn, "SELECT count(*) FROM metric_points WHERE batch_id='spool'"),
            0
        );
        // Rerun: no double merge.
        run_once(&conn, &test_cfg(), NOW).unwrap();
        assert_eq!(sums(&conn), after);
    }

    #[test]
    fn long_range_reads_1h_after_5m_pruned() {
        let conn = seed_db();
        seed_host1(&conn);
        // 5 m horizon shorter than the data age: forces 1 h segment.
        let cfg = RetentionConfig {
            rollup_5m_days: 8.0,
            ..test_cfg()
        };
        let stats = run_once(&conn, &cfg, NOW).unwrap();
        // Chunk count stays proportional to data span, not epoch age.
        assert!(stats.chunks < 200, "chunks={}", stats.chunks);
        let (sealed, pruned) = watermarks(&conn);
        assert!(pruned > NOW - 9 * 86400 && pruned <= sealed);
        assert_eq!(
            count(
                &conn,
                &format!(
                    "SELECT count(*) FROM metric_rollup WHERE grain_sec=300 AND bucket_start < {pruned}"
                )
            ),
            0
        );
        let pts = merged_history_main(
            &conn, 5184, "default", 1, NOW - 30 * 86400, sealed, pruned,
        );
        // ~20 days of data still visible through 1 h + 5 m + raw.
        assert!(pts.len() > 300, "pts={}", pts.len());
        assert!(pts.iter().all(|p| p["cpu_pct"].is_number() || p["cpu_pct"].is_null()));
        let disk = merged_history_disk(
            &conn, 5184, "default", 1, NOW - 30 * 86400, sealed, pruned,
        );
        assert_eq!(disk.len(), 1);
        assert_eq!(disk[0]["mount"], "/");
        assert!(disk[0]["points"].as_array().unwrap().len() > 300);
    }

    #[test]
    fn dead_host_revives_without_double_count() {
        let conn = seed_db();
        add_batch(&conn, 2, "dead", NOW - 15 * 86400);
        add_point(&conn, 2, "dead", NOW - 15 * 86400, Some(11.0));
        run_once(&conn, &test_cfg(), NOW).unwrap();
        // Point kept raw (latest) and folded once.
        assert_eq!(count(&conn, "SELECT count(*) FROM metric_points WHERE host_id=2"), 1);
        let cnt = count(
            &conn,
            "SELECT COALESCE(SUM(cnt_cpu_pct),0) FROM metric_rollup WHERE grain_sec=300 AND host_id=2",
        );
        assert_eq!(cnt, 1);
        // Host revives: old batch no longer latest; kept copy dropped,
        // rollup count unchanged.
        add_batch(&conn, 2, "alive", NOW);
        add_point(&conn, 2, "alive", NOW, Some(22.0));
        run_once(&conn, &test_cfg(), NOW).unwrap();
        assert_eq!(
            count(&conn, "SELECT count(*) FROM metric_points WHERE batch_id='dead'"),
            0
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COALESCE(SUM(cnt_cpu_pct),0) FROM metric_rollup WHERE grain_sec=300 AND host_id=2"
            ),
            1
        );
    }

    #[test]
    fn config_defaults_and_clamps() {
        let d = RetentionConfig::default();
        assert_eq!(d.raw_days, 7.0);
        assert_eq!(d.process_hours, 48.0);
        assert_eq!(d.rollup_5m_days, 90.0);
        assert_eq!(d.rollup_1h_days, 0.0);
        // from_env with no vars set in the test environment equals
        // defaults (clamps keep typos from nuking history).
        let c = RetentionConfig::from_env();
        assert!(c.raw_days >= 0.25 && c.interval_sec >= 60);
    }
}
