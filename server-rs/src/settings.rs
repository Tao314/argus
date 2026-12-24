//! Interval settings + tenant system settings, mirroring
//! server/settings.py and server/system_settings.py. Both live in the
//! settings key/value table. CONFIG STORAGE ONLY for alert knobs:
//! no alert engine runs here (same as the Python server).

use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};

pub const DEFAULT_SAMPLE_SEC: i64 = 10;
pub const DEFAULT_REPORT_SEC: i64 = 120;
const SAMPLE_MIN_SEC: i64 = 2;
const SAMPLE_MAX_SEC: i64 = 60;
const REPORT_MIN_SEC: i64 = 30;
const REPORT_MAX_SEC: i64 = 300;

pub fn validate_intervals(sample: i64, report: i64) -> Option<String> {
    if !(SAMPLE_MIN_SEC..=SAMPLE_MAX_SEC).contains(&sample) {
        return Some(format!("采样间隔须在 {SAMPLE_MIN_SEC}–{SAMPLE_MAX_SEC} 秒之间"));
    }
    if !(REPORT_MIN_SEC..=REPORT_MAX_SEC).contains(&report) {
        return Some(format!("上报间隔须在 {REPORT_MIN_SEC}–{REPORT_MAX_SEC} 秒之间"));
    }
    if report % sample != 0 {
        return Some("上报间隔必须是采样间隔的整数倍".into());
    }
    None
}

fn stored_settings(conn: &Connection, tenant: &str) -> Vec<(String, String)> {
    let mut stmt = match conn.prepare("SELECT \"key\", value FROM settings WHERE tenant_id = ?1") {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let rows = stmt.query_map(params![tenant], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    });
    match rows {
        Ok(it) => it.flatten().collect(),
        Err(_) => Vec::new(),
    }
}

pub fn get_setting(conn: &Connection, tenant: &str, key: &str) -> Option<String> {
    conn.query_row(
        "SELECT value FROM settings WHERE tenant_id = ?1 AND \"key\" = ?2",
        params![tenant, key],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

pub fn set_setting(conn: &Connection, tenant: &str, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO settings (tenant_id, \"key\", value) VALUES (?1, ?2, ?3)
         ON CONFLICT(tenant_id, \"key\") DO UPDATE SET value = excluded.value",
        params![tenant, key, value],
    )?;
    Ok(())
}

pub fn get_intervals(conn: &Connection, tenant: &str) -> (i64, i64) {
    let (mut sample, mut report) = (DEFAULT_SAMPLE_SEC, DEFAULT_REPORT_SEC);
    for (key, value) in stored_settings(conn, tenant) {
        if let Ok(v) = value.trim().parse::<i64>() {
            match key.as_str() {
                "sample_interval_sec" => sample = v,
                "report_interval_sec" => report = v,
                _ => {}
            }
        }
    }
    if validate_intervals(sample, report).is_some() {
        (DEFAULT_SAMPLE_SEC, DEFAULT_REPORT_SEC)
    } else {
        (sample, report)
    }
}

pub fn set_intervals(conn: &Connection, tenant: &str, sample: i64, report: i64) -> rusqlite::Result<()> {
    set_setting(conn, tenant, "sample_interval_sec", &sample.to_string())?;
    set_setting(conn, tenant, "report_interval_sec", &report.to_string())
}

// --- system settings ---

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Int,
    Num,
    Bool,
}

/// name -> (kind, min, max, default); order matches schemas.SystemSettings.
pub const SYSTEM_FIELDS: &[(&str, Kind, f64, f64, f64)] = &[
    ("mail_freq_min", Kind::Int, 1.0, 1440.0, 30.0),
    ("alert_debounce_min", Kind::Int, 0.0, 1440.0, 3.0),
    ("alert_dedup_min", Kind::Int, 0.0, 1440.0, 30.0),
    ("alert_rate_per_min", Kind::Int, 1.0, 1000.0, 10.0),
    ("alert_rate_per_hour", Kind::Int, 1.0, 10000.0, 100.0),
    ("alert_cpu_warn", Kind::Num, 0.0, 100.0, 80.0),
    ("alert_cpu_crit", Kind::Num, 0.0, 100.0, 95.0),
    ("alert_mem_warn", Kind::Num, 0.0, 100.0, 80.0),
    ("alert_mem_crit", Kind::Num, 0.0, 100.0, 95.0),
    ("alert_disk_warn", Kind::Num, 0.0, 100.0, 80.0),
    ("alert_disk_crit", Kind::Num, 0.0, 100.0, 95.0),
    ("monitor_cpu", Kind::Bool, 0.0, 0.0, 1.0),
    ("monitor_mem", Kind::Bool, 0.0, 0.0, 1.0),
    ("monitor_disk", Kind::Bool, 0.0, 0.0, 1.0),
    ("monitor_net", Kind::Bool, 0.0, 0.0, 1.0),
    ("monitor_load", Kind::Bool, 0.0, 0.0, 1.0),
    ("monitor_processes", Kind::Bool, 0.0, 0.0, 1.0),
    ("public_enabled", Kind::Bool, 0.0, 0.0, 0.0),
];

pub fn field_def(name: &str) -> Option<&'static (&'static str, Kind, f64, f64, f64)> {
    SYSTEM_FIELDS.iter().find(|f| f.0 == name)
}

fn coerce(kind: Kind, raw: &str, default: f64) -> Value {
    match kind {
        Kind::Int => raw
            .trim()
            .parse::<i64>()
            .map(|v| json!(v))
            .unwrap_or_else(|_| json!(default as i64)),
        Kind::Num => raw
            .trim()
            .parse::<f64>()
            .map(|v| json!(v))
            .unwrap_or_else(|_| json!(default)),
        Kind::Bool => json!(matches!(
            raw.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )),
    }
}

fn default_value(kind: Kind, default: f64) -> Value {
    match kind {
        Kind::Int => json!(default as i64),
        Kind::Num => json!(default),
        Kind::Bool => json!(default != 0.0),
    }
}

/// Effective settings as a JSON object in schema field order
/// (public_url is added by the handler).
pub fn get_system_settings(conn: &Connection, tenant: &str) -> Map<String, Value> {
    let stored: std::collections::HashMap<String, String> =
        stored_settings(conn, tenant).into_iter().collect();
    let mut out = Map::new();
    for (name, kind, _lo, _hi, default) in SYSTEM_FIELDS {
        let value = match stored.get(*name) {
            Some(raw) => coerce(*kind, raw, *default),
            None => default_value(*kind, *default),
        };
        out.insert(name.to_string(), value);
    }
    out
}

pub const KEY_PUBLIC_TOKEN: &str = "public_token";

pub fn get_public_token(conn: &Connection, tenant: &str) -> String {
    get_setting(conn, tenant, KEY_PUBLIC_TOKEN).unwrap_or_default()
}

pub fn find_public_tenant(conn: &Connection, token: &str) -> Option<String> {
    if token.is_empty() {
        return None;
    }
    conn.query_row(
        "SELECT tenant_id FROM settings WHERE \"key\" = ?1 AND value = ?2",
        params![KEY_PUBLIC_TOKEN, token],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

/// Range / warn<crit validation on an already type-checked patch.
/// Returns a zh reason, mirroring validate_system_update().
pub fn validate_system_update(patch: &Map<String, Value>, effective: &Map<String, Value>) -> Option<String> {
    for (name, value) in patch {
        let (_, kind, lo, hi, _) = match field_def(name) {
            Some(f) => f,
            None => return Some(format!("未知设置项：{name}")),
        };
        match kind {
            Kind::Bool => {
                if !value.is_boolean() {
                    return Some(format!("{name} 须为 true/false"));
                }
            }
            Kind::Int => {
                let v = value.as_i64().unwrap_or(i64::MIN);
                if (v as f64) < *lo || (v as f64) > *hi {
                    return Some(format!("{name} 须在 {}–{} 之间", *lo as i64, *hi as i64));
                }
            }
            Kind::Num => {
                let v = value.as_f64().unwrap_or(f64::NAN);
                if v < *lo || v > *hi {
                    return Some(format!("{name} 须在 {}–{} 之间", *lo as i64, *hi as i64));
                }
            }
        }
    }
    let mut merged = effective.clone();
    for (k, v) in patch {
        merged.insert(k.clone(), v.clone());
    }
    for metric in ["cpu", "mem", "disk"] {
        let warn = merged.get(&format!("alert_{metric}_warn")).and_then(|v| v.as_f64());
        let crit = merged.get(&format!("alert_{metric}_crit")).and_then(|v| v.as_f64());
        if let (Some(w), Some(c)) = (warn, crit) {
            if w >= c {
                return Some(format!("{metric} 的告警上限须大于下限"));
            }
        }
    }
    None
}

fn encode(kind: Kind, value: &Value) -> String {
    match kind {
        Kind::Bool => if value.as_bool().unwrap_or(false) { "1".into() } else { "0".into() },
        Kind::Int => value.as_i64().unwrap_or(0).to_string(),
        Kind::Num => {
            // Python str(value): int stays "70", float "70.0"/"70.5".
            if let Some(i) = value.as_i64() {
                i.to_string()
            } else {
                let f = value.as_f64().unwrap_or(0.0);
                if f == f.trunc() && f.abs() < 1e16 {
                    format!("{f:.1}")
                } else {
                    format!("{f}")
                }
            }
        }
    }
}

pub fn set_system_settings(
    conn: &Connection,
    tenant: &str,
    patch: &Map<String, Value>,
) -> rusqlite::Result<()> {
    for (name, value) in patch {
        if let Some((_, kind, _, _, _)) = field_def(name) {
            set_setting(conn, tenant, name, &encode(*kind, value))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals_validation() {
        assert!(validate_intervals(10, 120).is_none());
        assert!(validate_intervals(1, 120).is_some());
        assert!(validate_intervals(10, 125).is_some());
        assert!(validate_intervals(10, 301).is_some());
        assert!(validate_intervals(60, 300).is_none());
    }

    #[test]
    fn system_update_warn_crit_merged() {
        let conn = crate::db::open(":memory:").unwrap();
        crate::db::init_schema(&conn).unwrap();
        let eff = get_system_settings(&conn, "default");
        assert_eq!(eff["mail_freq_min"], json!(30));
        assert_eq!(eff["alert_cpu_warn"], json!(80.0));
        assert_eq!(eff["public_enabled"], json!(false));
        // Lowering crit below stored warn is caught via merged values.
        let mut patch = Map::new();
        patch.insert("alert_cpu_crit".into(), json!(70));
        assert!(validate_system_update(&patch, &eff).is_some());
        let mut patch2 = Map::new();
        patch2.insert("mail_freq_min".into(), json!(0));
        assert!(validate_system_update(&patch2, &eff).is_some());
        let mut patch3 = Map::new();
        patch3.insert("mail_freq_min".into(), json!(60));
        assert!(validate_system_update(&patch3, &eff).is_none());
        set_system_settings(&conn, "default", &patch3).unwrap();
        assert_eq!(get_system_settings(&conn, "default")["mail_freq_min"], json!(60));
    }
}
