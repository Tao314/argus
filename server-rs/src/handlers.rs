//! HTTP handlers: all endpoints, behaviour-compatible with
//! server/app.py (paths, methods, fields, status codes, error text).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};

use crate::db::DEFAULT_TENANT;
use crate::retention;
use crate::email;
use crate::security::{self, Headers};
use crate::settings;
use crate::status;
use crate::timeutil;
use crate::AppState;

// ---------- errors / responses ----------

pub enum ApiErr {
    Detail(StatusCode, String),
    /// FastAPI/pydantic 422 shape: {"detail":[{type,loc,msg,input},...]}
    Validation(Vec<Value>),
}

impl ApiErr {
    fn new(code: u16, detail: impl Into<String>) -> Self {
        ApiErr::Detail(StatusCode::from_u16(code).unwrap(), detail.into())
    }
    fn validation(field: &str, msg: &str, input: Value) -> Self {
        ApiErr::Validation(vec![json!({
            "type": "value_error",
            "loc": ["body", field],
            "msg": msg,
            "input": input,
        })])
    }
}

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        match self {
            ApiErr::Detail(code, detail) => (code, axum::Json(json!({"detail": detail}))).into_response(),
            ApiErr::Validation(items) => {
                (StatusCode::UNPROCESSABLE_ENTITY, axum::Json(json!({"detail": items}))).into_response()
            }
        }
    }
}

type ApiResult = Result<Response, ApiErr>;

fn json_ok(value: Value) -> ApiResult {
    Ok(axum::Json(value).into_response())
}

fn json_status(code: u16, value: Value) -> ApiResult {
    Ok((StatusCode::from_u16(code).unwrap(), axum::Json(value)).into_response())
}

fn err(code: u16, detail: &str) -> ApiErr {
    ApiErr::new(code, detail.to_string())
}

// ---------- request helpers ----------

fn headers_map(h: &HeaderMap) -> Headers {
    let mut out = Headers::new();
    for (k, v) in h.iter() {
        if let Ok(s) = v.to_str() {
            out.insert(k.as_str().to_lowercase(), s.to_string());
        }
    }
    out
}

fn tenant_of(h: &Headers) -> String {
    match h.get("x-tenant-id") {
        Some(v) if !v.is_empty() => v.clone(),
        _ => DEFAULT_TENANT.to_string(),
    }
}

fn body_obj(bytes: &Bytes) -> Result<Map<String, Value>, ApiErr> {
    if bytes.is_empty() {
        return Err(ApiErr::Validation(vec![json!({
            "type": "missing", "loc": ["body"], "msg": "Field required", "input": null
        })]));
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(other) => Err(ApiErr::validation("", "Input should be a valid dictionary", other)),
        Err(_) => Err(ApiErr::Validation(vec![json!({
            "type": "json_invalid", "loc": ["body", 0],
            "msg": "JSON decode error", "input": {}
        })])),
    }
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

fn req_str(m: &Map<String, Value>, field: &str, min: usize, max: usize) -> Result<String, ApiErr> {
    match m.get(field) {
        Some(Value::String(s)) => {
            let n = char_len(s);
            if n < min {
                Err(ApiErr::validation(field, &format!("String should have at least {min} characters"), json!(s)))
            } else if n > max {
                Err(ApiErr::validation(field, &format!("String should have at most {max} characters"), json!(s)))
            } else {
                Ok(s.clone())
            }
        }
        Some(other) => Err(ApiErr::validation(field, "Input should be a valid string", other.clone())),
        None => Err(ApiErr::validation(field, "Field required", Value::Null)),
    }
}

fn opt_str(m: &Map<String, Value>, field: &str, default: &str) -> Result<String, ApiErr> {
    match m.get(field) {
        None => Ok(default.to_string()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(other) => Err(ApiErr::validation(field, "Input should be a valid string", other.clone())),
    }
}

/// Pydantic lax int: JSON int, or integral float; bool is not an int.
fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(f) = n.as_f64() {
                if f == f.trunc() && f.abs() < 9.3e18 {
                    Some(f as i64)
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

fn req_int(m: &Map<String, Value>, field: &str) -> Result<i64, ApiErr> {
    match m.get(field) {
        Some(v) => as_int(v)
            .ok_or_else(|| ApiErr::validation(field, "Input should be a valid integer", v.clone())),
        None => Err(ApiErr::validation(field, "Field required", Value::Null)),
    }
}

fn opt_int(m: &Map<String, Value>, field: &str, default: i64) -> Result<i64, ApiErr> {
    match m.get(field) {
        None => Ok(default),
        Some(v) => as_int(v)
            .ok_or_else(|| ApiErr::validation(field, "Input should be a valid integer", v.clone())),
    }
}

fn opt_float(m: &Map<String, Value>, field: &str, default: f64) -> Result<f64, ApiErr> {
    match m.get(field) {
        None => Ok(default),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(default)),
        Some(other) => Err(ApiErr::validation(field, "Input should be a valid number", other.clone())),
    }
}

/// Optional nullable float (MetricSample fields): missing/null -> None.
fn opt_nullable_float(m: &Map<String, Value>, field: &str) -> Result<Option<f64>, ApiErr> {
    match m.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(other) => Err(ApiErr::validation(field, "Input should be a valid number", other.clone())),
    }
}

// ---------- users / auth ----------

#[derive(Clone)]
pub struct User {
    pub id: i64,
    pub tenant_id: String,
    pub email: String,
    pub password_hash: String,
    pub role: String,
    pub is_active: bool,
    pub created_at: String,
}

fn user_out(u: &User) -> Value {
    json!({
        "id": u.id,
        "email": u.email,
        "role": u.role,
        "created_at": timeutil::db_to_iso_naive(&u.created_at).unwrap_or_else(|| u.created_at.clone()),
    })
}

fn fetch_user(conn: &Connection, tenant: &str, email: &str) -> Option<User> {
    conn.query_row(
        "SELECT id, tenant_id, email, password_hash, role, is_active, created_at
         FROM users WHERE tenant_id=?1 AND email=?2",
        params![tenant, email],
        |r| {
            Ok(User {
                id: r.get(0)?,
                tenant_id: r.get(1)?,
                email: r.get(2)?,
                password_hash: r.get(3)?,
                role: r.get(4)?,
                is_active: r.get::<_, i64>(5)? != 0,
                created_at: r.get(6)?,
            })
        },
    )
    .ok()
}

fn fetch_user_by_id(conn: &Connection, id: i64) -> Option<User> {
    conn.query_row(
        "SELECT id, tenant_id, email, password_hash, role, is_active, created_at
         FROM users WHERE id=?1",
        params![id],
        |r| {
            Ok(User {
                id: r.get(0)?,
                tenant_id: r.get(1)?,
                email: r.get(2)?,
                password_hash: r.get(3)?,
                role: r.get(4)?,
                is_active: r.get::<_, i64>(5)? != 0,
                created_at: r.get(6)?,
            })
        },
    )
    .ok()
}

fn current_user(conn: &Connection, h: &Headers) -> Result<User, ApiErr> {
    let auth = h.get("authorization").map(|s| s.as_str()).unwrap_or("");
    let token = match auth.strip_prefix("Bearer ") {
        Some(t) => t.trim(),
        None => return Err(err(401, "未登录")),
    };
    let tenant = tenant_of(h);
    let row: Option<(i64, String)> = conn
        .query_row(
            "SELECT user_id, expires_at FROM user_sessions WHERE tenant_id=?1 AND token_hash=?2",
            params![tenant, security::token_hash(token)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let (user_id, expires_at) = row.ok_or_else(|| err(401, "未登录"))?;
    if let Some((exp, _)) = timeutil::parse_db(&expires_at) {
        if exp < timeutil::now_unix() {
            return Err(err(401, "未登录"));
        }
    }
    let user = fetch_user_by_id(conn, user_id).ok_or_else(|| err(401, "未登录"))?;
    if !user.is_active {
        return Err(err(401, "未登录"));
    }
    Ok(user)
}

fn optional_user(conn: &Connection, h: &Headers) -> Option<User> {
    current_user(conn, h).ok()
}

fn require_admin(conn: &Connection, h: &Headers) -> Result<User, ApiErr> {
    let user = current_user(conn, h)?;
    if user.role != "admin" {
        return Err(err(403, "需要管理员权限"));
    }
    Ok(user)
}

fn create_session(conn: &Connection, tenant: &str, user_id: i64) -> String {
    let token = security::new_token();
    let _ = conn.execute(
        "INSERT INTO user_sessions (tenant_id, user_id, token_hash, expires_at, created_at)
         VALUES (?1,?2,?3,?4,?5)",
        params![
            tenant,
            user_id,
            security::token_hash(&token),
            timeutil::db_after(30 * 86_400),
            timeutil::now_db()
        ],
    );
    token
}

fn registration_open(conn: &Connection, tenant: &str) -> bool {
    let n: i64 = conn
        .query_row("SELECT count(*) FROM users WHERE tenant_id=?1", params![tenant], |r| r.get(0))
        .unwrap_or(0);
    n == 0
}

fn code_error_detail(key: &str) -> &'static str {
    match key {
        email::CODE_NOT_FOUND => "验证码不存在或已失效，请重新获取",
        email::CODE_EXPIRED => "验证码已过期，请重新获取",
        email::CODE_TOO_MANY_ATTEMPTS => "验证码错误次数过多，请重新获取",
        _ => "验证码不正确",
    }
}

// ---------- hosts ----------

#[derive(Clone, Default)]
#[allow(dead_code)] // full row mirror of models.Host
pub struct Host {
    pub id: i64,
    pub tenant_id: String,
    pub agent_id: String,
    pub name: String,
    pub os: String,
    pub arch: String,
    pub cpu_cores: f64,
    pub mem_total_gb: f64,
    pub metric_scope: String,
    pub hostname: String,
    pub cpu_model: String,
    pub cpu_threads: f64,
    pub cpu_mhz: f64,
    pub swap_total_gb: f64,
    pub last_report_ip: String,
    pub bootstrap_token_hash: String,
    pub bootstrap_used: bool,
    pub agent_token_hash: String,
    pub agent_version: String,
    pub restart_count: i64,
    pub spool_backlog: i64,
    pub report_interval_sec: i64,
    pub sample_interval_sec: i64,
    pub last_report_at: Option<String>,
    pub deleted: bool,
    pub deleted_at: Option<String>,
    pub cleanup_confirmed: bool,
    pub created_at: String,
    pub location: String,
    pub location_ip: String,
    pub location_manual: bool,
    pub net_rx_bytes: Option<i64>,
    pub net_tx_bytes: Option<i64>,
    pub os_distro: String,
}

const HOST_COLS: &str = "id, tenant_id, agent_id, name, os, arch, cpu_cores, mem_total_gb, \
    metric_scope, hostname, cpu_model, cpu_threads, cpu_mhz, swap_total_gb, last_report_ip, \
    bootstrap_token_hash, bootstrap_used, agent_token_hash, agent_version, \
    restart_count, spool_backlog, report_interval_sec, sample_interval_sec, last_report_at, \
    deleted, deleted_at, cleanup_confirmed, created_at, location, location_ip, \
    location_manual, net_rx_bytes, net_tx_bytes, os_distro";

fn host_from_row(r: &rusqlite::Row) -> rusqlite::Result<Host> {
    Ok(Host {
        id: r.get(0)?,
        tenant_id: r.get(1)?,
        agent_id: r.get(2)?,
        name: r.get(3)?,
        os: r.get(4)?,
        arch: r.get(5)?,
        cpu_cores: r.get(6)?,
        mem_total_gb: r.get(7)?,
        metric_scope: r.get(8)?,
        hostname: r.get(9)?,
        cpu_model: r.get(10)?,
        cpu_threads: r.get(11)?,
        cpu_mhz: r.get(12)?,
        swap_total_gb: r.get(13)?,
        last_report_ip: r.get(14)?,
        bootstrap_token_hash: r.get(15)?,
        bootstrap_used: r.get::<_, i64>(16)? != 0,
        agent_token_hash: r.get(17)?,
        agent_version: r.get(18)?,
        restart_count: r.get(19)?,
        spool_backlog: r.get(20)?,
        report_interval_sec: r.get(21)?,
        sample_interval_sec: r.get(22)?,
        last_report_at: r.get(23)?,
        deleted: r.get::<_, i64>(24)? != 0,
        deleted_at: r.get(25)?,
        cleanup_confirmed: r.get::<_, i64>(26)? != 0,
        created_at: r.get(27)?,
        location: r.get::<_, Option<String>>(28)?.unwrap_or_default(),
        location_ip: r.get::<_, Option<String>>(29)?.unwrap_or_default(),
        location_manual: r.get::<_, Option<i64>>(30)?.unwrap_or(0) != 0,
        net_rx_bytes: r.get(31)?,
        net_tx_bytes: r.get(32)?,
        os_distro: r.get::<_, Option<String>>(33)?.unwrap_or_default(),
    })
}

fn fetch_host(conn: &Connection, tenant: &str, agent_id: &str) -> Option<Host> {
    conn.query_row(
        &format!("SELECT {HOST_COLS} FROM hosts WHERE tenant_id=?1 AND agent_id=?2"),
        params![tenant, agent_id],
        host_from_row,
    )
    .ok()
}

fn get_host(conn: &Connection, tenant: &str, agent_id: &str) -> Result<Host, ApiErr> {
    fetch_host(conn, tenant, agent_id).ok_or_else(|| err(404, "host not found"))
}

fn iso_utc(v: &Option<String>) -> Value {
    match v {
        Some(s) => match timeutil::db_to_iso_utc(s) {
            Some(i) => json!(i),
            None => Value::Null,
        },
        None => Value::Null,
    }
}

fn last_report_unix(host: &Host) -> Option<i64> {
    host.last_report_at
        .as_deref()
        .and_then(timeutil::parse_db)
        .map(|(s, _)| s)
}

/// The host's most recent real points, oldest first (<=12), for the
/// overview/public 1 s playback. Dense batch agents (12 points per
/// batch) see exactly their latest batch; sparse single-point agents
/// (sh client, one point per report) get the last 12 points across
/// batches so the frontend can delayed-interpolate between them.
fn latest_batch_points(conn: &Connection, tenant: &str, host_id: i64) -> (Option<String>, Vec<Value>) {
    let batch_id: Option<String> = conn
        .query_row(
            "SELECT batch_id FROM metric_batches WHERE tenant_id=?1 AND host_id=?2
             ORDER BY received_at DESC, id DESC LIMIT 1",
            params![tenant, host_id],
            |r| r.get(0),
        )
        .ok();
    let batch_id = match batch_id {
        Some(b) => b,
        None => return (None, Vec::new()),
    };
    let mut stmt = match conn.prepare(
        "SELECT ts, cpu_pct, mem_pct, disk_pct, disk_mount, net_rx_mbps, net_tx_mbps,
                load1, load5, load15, uptime_sec, swap_pct, disk_read_mbps,
                disk_write_mbps, disk_total_gb
         FROM metric_points WHERE tenant_id=?1 AND host_id=?2
         ORDER BY ts DESC, id DESC LIMIT 12",
    ) {
        Ok(s) => s,
        Err(_) => return (Some(batch_id), Vec::new()),
    };
    let rows = stmt.query_map(params![tenant, host_id], |r| {
        let ts: String = r.get(0)?;
        Ok(json!({
            "ts": timeutil::db_to_iso_utc(&ts),
            "cpu_pct": r.get::<_, Option<f64>>(1)?,
            "mem_pct": r.get::<_, Option<f64>>(2)?,
            "disk_pct": r.get::<_, Option<f64>>(3)?,
            "disk_mount": r.get::<_, Option<String>>(4)?,
            "net_rx_mbps": r.get::<_, Option<f64>>(5)?,
            "net_tx_mbps": r.get::<_, Option<f64>>(6)?,
            "load1": r.get::<_, Option<f64>>(7)?,
            "load5": r.get::<_, Option<f64>>(8)?,
            "load15": r.get::<_, Option<f64>>(9)?,
            "uptime_sec": r.get::<_, Option<i64>>(10)?,
            "swap_pct": r.get::<_, Option<f64>>(11)?,
            "disk_read_mbps": r.get::<_, Option<f64>>(12)?,
            "disk_write_mbps": r.get::<_, Option<f64>>(13)?,
            "disk_total_gb": r.get::<_, Option<f64>>(14)?,
        }))
    });
    let mut points: Vec<Value> = match rows {
        Ok(it) => it.flatten().collect(),
        Err(_) => Vec::new(),
    };
    points.reverse();
    (Some(batch_id), points)
}

fn invalidate_overview(state: &AppState) {
    if let Ok(mut cache) = state.overview_cache.lock() {
        cache.clear();
    }
}

// ---------- basic ----------

pub async fn health() -> ApiResult {
    json_ok(json!({"ok": true}))
}

pub async fn api_version(State(state): State<Arc<AppState>>) -> ApiResult {
    json_ok(json!({"version": state.version}))
}

// ---------- auth endpoints ----------


// 首注册抢注防护：安装脚本生成 ARGUS_SETUP_TOKEN 写入 env；
// 设置后 send-code/register 必须带对 setup_token（反代后 peer 恒为
// loopback，loopback 判断无效，故用令牌）。未设置（旧部署）行为不变；
// 首个用户注册后注册本身关闭，令牌随之失效。
fn check_setup_token(m: &Map<String, Value>) -> Result<(), ApiErr> {
    let want = std::env::var("ARGUS_SETUP_TOKEN").unwrap_or_default();
    let want = want.trim();
    if want.is_empty() { return Ok(()); }
    let got = m.get("setup_token").and_then(|v| v.as_str()).unwrap_or("");
    let ok = got.len() == want.len()
        && got.bytes().zip(want.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
    if ok { Ok(()) } else { Err(err(403, "需要安装令牌（安装脚本结束时打印的 setup token）")) }
}

pub async fn send_code(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let m = body_obj(&body)?;
    let email_raw = req_str(&m, "email", 0, usize::MAX)?;
    let purpose = opt_str(&m, "purpose", "register")?;
    let email = {
        let conn = state.db.lock().unwrap();
        let user = optional_user(&conn, &h);
        if purpose == "change-email" {
            let user = user.ok_or_else(|| err(401, "未登录"))?;
            let email = email::norm_email(&email_raw).ok_or_else(|| err(400, "邮箱格式不正确"))?;
            if email == user.email {
                return Err(err(400, "新邮箱与当前邮箱相同"));
            }
            if fetch_user(&conn, &tenant, &email).is_some() {
                return Err(err(409, "该邮箱已被使用"));
            }
            email
        } else if purpose == "register" {
            check_setup_token(&m)?;
            if !registration_open(&conn, &tenant) {
                return Err(err(403, "注册已关闭"));
            }
            email::norm_email(&email_raw).ok_or_else(|| err(400, "邮箱格式不正确"))?
        } else {
            return Err(err(400, "不支持的用途"));
        }
    };
    let code = {
        let conn = state.db.lock().unwrap();
        match email::prepare_issue(&conn, &tenant, &email, &purpose) {
            email::IssuePrep::Ready(code) => code,
            email::IssuePrep::Error(email::CODE_TOO_SOON) => {
                return Err(err(429, "发送太频繁，请稍后再试"))
            }
            email::IssuePrep::Error(_) => {
                return Err(err(429, "今日验证码发送次数已达上限，请明天再试"))
            }
        }
    };
    // Blocking SMTP (or log mode) off the async runtime, DB lock released.
    let (e2, p2, c2) = (email.clone(), purpose.clone(), code.clone());
    let sent = tokio::task::spawn_blocking(move || email::send_code_mail(&e2, &p2, &c2)).await;
    match sent {
        Ok(Ok(())) => json_ok(json!({"sent": true})),
        _ => {
            let conn = state.db.lock().unwrap();
            email::rollback_issue(&conn, &tenant, &email, &purpose);
            Err(err(502, "邮件发送失败，请稍后重试"))
        }
    }
}

pub async fn register(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let m = body_obj(&body)?;
    let email_raw = req_str(&m, "email", 0, usize::MAX)?;
    let code = req_str(&m, "code", 6, 6)?;
    let password = req_str(&m, "password", 8, 128)?;
    check_setup_token(&m)?;
    let email = {
        let conn = state.db.lock().unwrap();
        if !registration_open(&conn, &tenant) {
            return Err(err(403, "注册已关闭"));
        }
        let email = email::norm_email(&email_raw).ok_or_else(|| err(400, "邮箱格式不正确"))?;
        if let Some(key) = email::verify_code(&conn, &tenant, &email, "register", &code) {
            return Err(err(400, code_error_detail(key)));
        }
        email
    };
    // PBKDF2 outside the DB lock.
    let hash = security::hash_password(&password);
    let conn = state.db.lock().unwrap();
    // Re-check under the lock: a concurrent first registration wins.
    if !registration_open(&conn, &tenant) {
        return Err(err(403, "注册已关闭"));
    }
    let now = timeutil::now_db();
    conn.execute(
        "INSERT INTO users (tenant_id, email, password_hash, role, is_active, created_at)
         VALUES (?1,?2,?3,'admin',1,?4)",
        params![tenant, email, hash, now],
    )
    .map_err(|_| err(409, "邮箱已存在"))?;
    let user = fetch_user(&conn, &tenant, &email).unwrap();
    let token = create_session(&conn, &tenant, user.id);
    json_status(201, json!({"token": token, "user": user_out(&user)}))
}

pub async fn login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let m = body_obj(&body)?;
    let email_raw = req_str(&m, "email", 0, usize::MAX)?;
    let password = req_str(&m, "password", 1, 128)?;
    let user = {
        let conn = state.db.lock().unwrap();
        email::norm_email(&email_raw).and_then(|e| fetch_user(&conn, &tenant, &e))
    };
    // Same message whether the email exists or not.
    let user = match user {
        Some(u) if u.is_active && security::verify_password(&password, &u.password_hash) => u,
        _ => return Err(err(401, "邮箱或密码不正确")),
    };
    let conn = state.db.lock().unwrap();
    let token = create_session(&conn, &tenant, user.id);
    json_ok(json!({"token": token, "user": user_out(&user)}))
}

pub async fn me(State(state): State<Arc<AppState>>, headers: HeaderMap) -> ApiResult {
    let h = headers_map(&headers);
    let conn = state.db.lock().unwrap();
    let user = current_user(&conn, &h)?;
    json_ok(user_out(&user))
}

pub async fn change_password(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let h = headers_map(&headers);
    let m = body_obj(&body)?;
    let current = req_str(&m, "current_password", 1, 128)?;
    let new = req_str(&m, "new_password", 8, 128)?;
    let user = {
        let conn = state.db.lock().unwrap();
        current_user(&conn, &h)?
    };
    if !security::verify_password(&current, &user.password_hash) {
        return Err(err(401, "当前密码不正确"));
    }
    let hash = security::hash_password(&new);
    let current_hash = h
        .get("authorization")
        .and_then(|a| a.strip_prefix("Bearer "))
        .map(|t| security::token_hash(t.trim()))
        .unwrap_or_default();
    let conn = state.db.lock().unwrap();
    let _ = conn.execute(
        "UPDATE users SET password_hash=?1 WHERE id=?2",
        params![hash, user.id],
    );
    // Revoke every other session; keep the one making this call.
    let _ = conn.execute(
        "DELETE FROM user_sessions WHERE user_id=?1 AND token_hash<>?2",
        params![user.id, current_hash],
    );
    json_ok(json!({"ok": true}))
}

pub async fn change_email(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let h = headers_map(&headers);
    let m = body_obj(&body)?;
    let new_raw = req_str(&m, "new_email", 0, usize::MAX)?;
    let code = req_str(&m, "code", 6, 6)?;
    let conn = state.db.lock().unwrap();
    let user = current_user(&conn, &h)?;
    let tenant = user.tenant_id.clone();
    let email = email::norm_email(&new_raw).ok_or_else(|| err(400, "邮箱格式不正确"))?;
    if email == user.email {
        return Err(err(400, "新邮箱与当前邮箱相同"));
    }
    if fetch_user(&conn, &tenant, &email).is_some() {
        return Err(err(409, "该邮箱已被使用"));
    }
    if let Some(key) = email::verify_code(&conn, &tenant, &email, "change-email", &code) {
        return Err(err(400, code_error_detail(key)));
    }
    let _ = conn.execute("UPDATE users SET email=?1 WHERE id=?2", params![email, user.id]);
    let updated = fetch_user_by_id(&conn, user.id).unwrap();
    json_ok(user_out(&updated))
}

pub async fn admin_create_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let m = body_obj(&body)?;
    let email_raw = req_str(&m, "email", 0, usize::MAX)?;
    let password = req_str(&m, "password", 8, 128)?;
    let role = opt_str(&m, "role", "user")?;
    {
        let conn = state.db.lock().unwrap();
        require_admin(&conn, &h)?;
    }
    let email = email::norm_email(&email_raw).ok_or_else(|| err(400, "邮箱格式不正确"))?;
    if role != "user" && role != "admin" {
        return Err(err(400, "角色不正确"));
    }
    let hash = security::hash_password(&password);
    let conn = state.db.lock().unwrap();
    if fetch_user(&conn, &tenant, &email).is_some() {
        return Err(err(409, "邮箱已存在"));
    }
    conn.execute(
        "INSERT INTO users (tenant_id, email, password_hash, role, is_active, created_at)
         VALUES (?1,?2,?3,?4,1,?5)",
        params![tenant, email, hash, role, timeutil::now_db()],
    )
    .map_err(|_| err(409, "邮箱已存在"))?;
    let user = fetch_user(&conn, &tenant, &email).unwrap();
    json_status(201, user_out(&user))
}

// ---------- settings endpoints ----------

pub async fn get_intervals(State(state): State<Arc<AppState>>, headers: HeaderMap) -> ApiResult {
    let h = headers_map(&headers);
    let conn = state.db.lock().unwrap();
    current_user(&conn, &h)?;
    let (sample, report) = settings::get_intervals(&conn, &tenant_of(&h));
    json_ok(json!({"sample_interval_sec": sample, "report_interval_sec": report}))
}

pub async fn put_intervals(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let h = headers_map(&headers);
    let m = body_obj(&body)?;
    let sample = req_int(&m, "sample_interval_sec")?;
    let report = req_int(&m, "report_interval_sec")?;
    let conn = state.db.lock().unwrap();
    require_admin(&conn, &h)?;
    if let Some(reason) = settings::validate_intervals(sample, report) {
        return Err(err(400, &reason));
    }
    let _ = settings::set_intervals(&conn, &tenant_of(&h), sample, report);
    drop(conn);
    invalidate_overview(&state);
    json_ok(json!({"sample_interval_sec": sample, "report_interval_sec": report}))
}

fn system_settings_out(conn: &Connection, tenant: &str, h: &Headers) -> Value {
    let mut values = settings::get_system_settings(conn, tenant);
    let public_enabled = values
        .get("public_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let token = settings::get_public_token(conn, tenant);
    let url = if public_enabled && !token.is_empty() {
        json!(format!("{}/public/{}", security::public_centre_url(Some(h)), token))
    } else {
        Value::Null
    };
    values.insert("public_url".into(), url);
    Value::Object(values)
}

pub async fn get_system_settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult {
    let h = headers_map(&headers);
    let conn = state.db.lock().unwrap();
    current_user(&conn, &h)?;
    json_ok(system_settings_out(&conn, &tenant_of(&h), &h))
}

pub async fn put_system_settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let m = body_obj(&body)?;
    // Pydantic SystemSettingsUpdate: extra="forbid", typed fields -> 422.
    let mut patch = Map::new();
    for (name, value) in &m {
        let def = match settings::field_def(name) {
            Some(d) => d,
            None => {
                return Err(ApiErr::Validation(vec![json!({
                    "type": "extra_forbidden", "loc": ["body", name],
                    "msg": "Extra inputs are not permitted", "input": value
                })]))
            }
        };
        if value.is_null() {
            // Explicit null = field set to None; validate treats it as
            // present, Python set_system_settings would store it and
            // fail on bool check etc. Reject as type error (422) like
            // pydantic accepts None then validate_system_update 400s.
            // Match the 400 path:
            let msg = match def.1 {
                settings::Kind::Bool => format!("{name} 须为 true/false"),
                settings::Kind::Int => format!("{name} 须为整数"),
                settings::Kind::Num => format!("{name} 须为数字"),
            };
            // Still need admin check first (FastAPI dependency order:
            // auth runs before body validation? No - body first in
            // FastAPI. Keep it simple: return the 400.)
            return Err(err(400, &msg));
        }
        let coerced = match def.1 {
            settings::Kind::Bool => match value {
                Value::Bool(b) => json!(b),
                Value::Number(n) if n.as_i64() == Some(0) => json!(false),
                Value::Number(n) if n.as_i64() == Some(1) => json!(true),
                _ => return Err(ApiErr::validation(name, "Input should be a valid boolean", value.clone())),
            },
            settings::Kind::Int => match as_int(value) {
                Some(i) => json!(i),
                None => return Err(ApiErr::validation(name, "Input should be a valid integer", value.clone())),
            },
            settings::Kind::Num => match value {
                Value::Number(n) => json!(n.as_f64().unwrap_or(0.0)),
                _ => return Err(ApiErr::validation(name, "Input should be a valid number", value.clone())),
            },
        };
        patch.insert(name.clone(), coerced);
    }
    let conn = state.db.lock().unwrap();
    require_admin(&conn, &h)?;
    let current = settings::get_system_settings(&conn, &tenant);
    if let Some(reason) = settings::validate_system_update(&patch, &current) {
        return Err(err(400, &reason));
    }
    let enabling = patch.get("public_enabled").and_then(|v| v.as_bool()) == Some(true);
    if enabling && settings::get_public_token(&conn, &tenant).is_empty() {
        let _ = settings::set_setting(
            &conn,
            &tenant,
            settings::KEY_PUBLIC_TOKEN,
            &security::new_public_token(),
        );
    }
    let _ = settings::set_system_settings(&conn, &tenant, &patch);
    json_ok(system_settings_out(&conn, &tenant, &h))
}

pub async fn regenerate_public_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let conn = state.db.lock().unwrap();
    require_admin(&conn, &h)?;
    let enabled = settings::get_system_settings(&conn, &tenant)
        .get("public_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !enabled {
        return Err(err(400, "公开状态页未开启"));
    }
    let _ = settings::set_setting(
        &conn,
        &tenant,
        settings::KEY_PUBLIC_TOKEN,
        &security::new_public_token(),
    );
    json_ok(system_settings_out(&conn, &tenant, &h))
}

// ---------- host registration / report / lifecycle ----------

pub async fn register_host(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    // NOTE: no login required, same as the Python server (known debt,
    // unchanged by this rewrite).
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let m = body_obj(&body)?;
    let name = req_str(&m, "name", 1, 128)?;
    let os = opt_str(&m, "os", "")?;
    let arch = opt_str(&m, "arch", "")?;
    let cpu_cores = opt_float(&m, "cpu_cores", 0.0)?;
    let mem_total_gb = opt_float(&m, "mem_total_gb", 0.0)?;
    let metric_scope_raw = opt_str(&m, "metric_scope", "host")?;
    let metric_scope = if metric_scope_raw == "host" || metric_scope_raw == "container" {
        metric_scope_raw
    } else {
        "host".to_string()
    };
    let agent_id = security::new_agent_id();
    let token = security::new_token();
    {
        let conn = state.db.lock().unwrap();
        conn.execute(
            "INSERT INTO hosts (tenant_id, agent_id, name, os, arch, cpu_cores, mem_total_gb,
                metric_scope, hostname, cpu_model, cpu_threads, cpu_mhz, swap_total_gb,
                last_report_ip, bootstrap_token_hash, bootstrap_used, agent_token_hash,
                agent_version, restart_count, spool_backlog,
                report_interval_sec, sample_interval_sec, last_report_at, deleted,
                deleted_at, cleanup_confirmed, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'','',0,0,0,'',?9,0,'','',0,0,120,10,NULL,0,NULL,0,?10)",
            params![
                tenant, agent_id, name, os, arch, cpu_cores, mem_total_gb,
                metric_scope, security::token_hash(&token), timeutil::now_db()
            ],
        )
        .map_err(|e| err(500, &e.to_string()))?;
    }
    invalidate_overview(&state);
    json_status(201, json!({
        "agent_id": agent_id,
        "name": name,
        "bootstrap_token": token,
        "install_command": security::install_command(&agent_id, &token, Some(&h)),
    }))
}

/// Bootstrap token: one-time, consumed on first report, returns a new
/// persistent agent token. Agent token: later reports. The caller
/// persists host.bootstrap_used / agent_token_hash when Some is returned.
fn authenticate(host: &Host, token: &str) -> Result<Option<String>, ApiErr> {
    if !host.bootstrap_used && security::token_matches(token, &host.bootstrap_token_hash) {
        return Ok(Some(security::new_token()));
    }
    if security::token_matches(token, &host.agent_token_hash) {
        return Ok(None);
    }
    Err(err(401, "bad token"))
}

fn persist_bootstrap(conn: &Connection, host: &Host, issued: &Option<String>) {
    if let Some(new_token) = issued {
        let _ = conn.execute(
            "UPDATE hosts SET bootstrap_used=1, agent_token_hash=?1 WHERE id=?2",
            params![security::token_hash(new_token), host.id],
        );
    }
}

struct DiskSample {
    mount: String,
    pct: f64,
    used_gb: f64,
    total_gb: f64,
}

struct PointSample {
    ts_db: String,
    fields: HashMap<&'static str, Option<f64>>,
    uptime_sec: Option<i64>,
    net_rx_bytes: Option<i64>,
    net_tx_bytes: Option<i64>,
    disks: Vec<DiskSample>,
}

const POINT_FLOAT_FIELDS: &[&str] = &[
    "cpu_pct", "cpu_user_pct", "cpu_system_pct", "mem_pct", "mem_used_gb",
    "swap_pct", "load1", "load5", "load15", "steal_pct", "iowait_pct",
    "net_rx_mbps", "net_tx_mbps", "disk_read_mbps", "disk_write_mbps",
    "ping_ms", "ping_loss_pct",
];


// ---------- location by egress IP ----------
// Cached in hosts.location + location_ip; a manual edit
// (location_manual=1) is never overridden. Lookup is a plain HTTP
// GET to ip-api.com (no key) on a detached thread with short
// timeouts; any failure leaves location empty (frontend shows —)
// and the next report retries.
fn is_public_ip(ip: &str) -> bool {
    match ip.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => {
            let o = v4.octets();
            !v4.is_private() && !v4.is_loopback() && !v4.is_link_local()
                && !v4.is_unspecified() && !v4.is_broadcast()
                && !(o[0] == 100 && (64..=127).contains(&o[1])) // CGNAT
                && !(o[0] == 198 && (o[1] == 18 || o[1] == 19)) // benchmarking/fake-ip
        }
        Ok(std::net::IpAddr::V6(v6)) => !v6.is_loopback() && !v6.is_unspecified(),
        Err(_) => false,
    }
}

fn cn_province_zh(region: &str) -> &str {
    match region {
        "Beijing" => "北京", "Tianjin" => "天津", "Shanghai" => "上海",
        "Chongqing" => "重庆", "Hebei" => "河北", "Shanxi" => "山西",
        "Liaoning" => "辽宁", "Jilin" => "吉林", "Heilongjiang" => "黑龙江",
        "Jiangsu" => "江苏", "Zhejiang" => "浙江", "Anhui" => "安徽",
        "Fujian" => "福建", "Jiangxi" => "江西", "Shandong" => "山东",
        "Henan" => "河南", "Hubei" => "湖北", "Hunan" => "湖南",
        "Guangdong" => "广东", "Hainan" => "海南", "Sichuan" => "四川",
        "Guizhou" => "贵州", "Yunnan" => "云南", "Shaanxi" => "陕西",
        "Gansu" => "甘肃", "Qinghai" => "青海", "Taiwan" => "台湾",
        "Inner Mongolia" => "内蒙古", "Guangxi" => "广西", "Tibet" => "西藏",
        "Ningxia" => "宁夏", "Xinjiang" => "新疆",
        "Hong Kong" => "香港", "Macau" | "Macao" => "澳门",
        other => other,
    }
}

fn spawn_geo_lookup(db_path: String, host_id: i64, ip: String) {
    std::thread::spawn(move || {
        let body = geo_fetch(&ip).unwrap_or_default();
        let v: Value = match serde_json::from_str(body.trim()) {
            Ok(v) => v,
            Err(_) => return,
        };
        if v.get("status").and_then(|s| s.as_str()) != Some("success") { return; }
        let city = v.get("city").and_then(|s| s.as_str()).unwrap_or("").trim();
        let country = v.get("country").and_then(|s| s.as_str()).unwrap_or("").trim();
        let cc = v.get("countryCode").and_then(|s| s.as_str()).unwrap_or("").trim();
        let region = v.get("regionName").and_then(|s| s.as_str()).unwrap_or("").trim();
        // Tristan 2026-12-24: domestic shows province, foreign city.
        let loc_owned;
        let loc = if cc == "CN" && !region.is_empty() {
            loc_owned = cn_province_zh(region).to_string();
            loc_owned.as_str()
        } else if !city.is_empty() { city } else { country };
        if loc.is_empty() { return; }
        if let Ok(conn) = crate::db::open(&db_path) {
            let _ = conn.execute(
                "UPDATE hosts SET location=?1, location_ip=?2 WHERE id=?3 AND location_manual=0",
                params![loc, ip, host_id],
            );
        }
    });
}

fn geo_fetch(ip: &str) -> Option<String> {
    use std::io::{Read, Write};
    let url = format!("http://ip-api.com/json/{ip}?fields=status,city,country,countryCode,regionName");
    // Direct TCP first (no external process on a normal host).
    if let Ok(mut it) = std::net::ToSocketAddrs::to_socket_addrs(&("ip-api.com", 80)) {
        if let Some(addr) = it.next() {
            if let Ok(mut stream) = std::net::TcpStream::connect_timeout(
                &addr, std::time::Duration::from_secs(4)) {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(4)));
                let req = format!(
                    "GET /json/{ip}?fields=status,city,country,countryCode,regionName HTTP/1.0\r\nHost: ip-api.com\r\nConnection: close\r\n\r\n");
                if stream.write_all(req.as_bytes()).is_ok() {
                    let mut resp = String::new();
                    if stream.read_to_string(&mut resp).is_ok() {
                        if let Some(b) = resp.split("\r\n\r\n").nth(1) {
                            if b.contains("\"success\"") { return Some(b.to_string()); }
                        }
                    }
                }
            }
        }
    }
    // Fallback: curl/wget where direct TCP is proxied or blocked.
    for (prog, args) in [
        ("curl", vec!["-s", "-m", "4", url.as_str()]),
        ("wget", vec!["-qO-", "-T", "4", url.as_str()]),
    ] {
        if let Ok(out) = std::process::Command::new(prog).args(&args).output() {
            let s = String::from_utf8_lossy(&out.stdout).to_string();
            if s.contains("\"success\"") { return Some(s); }
        }
    }
    None
}

pub async fn report(
    State(state): State<Arc<AppState>>,
    Path(agent_id): Path<String>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let m = body_obj(&body)?;
    let batch_id = req_str(&m, "batch_id", 1, 64)?;
    let agent_version = opt_str(&m, "agent_version", "")?;
    let restart_count = opt_int(&m, "restart_count", 0)?;
    let spool_backlog = opt_int(&m, "spool_backlog", 0)?;
    // points (<=120), pydantic-validated.
    let points_raw = match m.get("points") {
        None => Vec::new(),
        Some(Value::Array(a)) => {
            if a.len() > 120 {
                return Err(ApiErr::validation("points", "List should have at most 120 items", json!(a.len())));
            }
            a.clone()
        }
        Some(other) => return Err(ApiErr::validation("points", "Input should be a valid list", other.clone())),
    };
    // processes: Top-process feature removed 2026-12-24; old Agents
    // still send it, the field is ignored entirely.
    let mut points: Vec<PointSample> = Vec::with_capacity(points_raw.len());
    for p in &points_raw {
        let pm = match p {
            Value::Object(o) => o,
            other => return Err(ApiErr::validation("points", "Input should be a valid dictionary", other.clone())),
        };
        let ts_raw = req_str(pm, "ts", 0, usize::MAX)?;
        let (ts_sec, ts_us) = timeutil::parse_iso(&ts_raw)
            .ok_or_else(|| ApiErr::validation("ts", "Input should be a valid datetime", json!(ts_raw)))?;
        let mut fields = HashMap::new();
        for f in POINT_FLOAT_FIELDS {
            fields.insert(*f, opt_nullable_float(pm, f)?);
        }
        let uptime_sec = match pm.get("uptime_sec") {
            None | Some(Value::Null) => None,
            Some(v) => Some(as_int(v).ok_or_else(|| {
                ApiErr::validation("uptime_sec", "Input should be a valid integer", v.clone())
            })?),
        };
        let mut disks = Vec::new();
        if let Some(Value::Array(arr)) = pm.get("disks") {
            for d in arr {
                let dm = match d {
                    Value::Object(o) => o,
                    other => return Err(ApiErr::validation("disks", "Input should be a valid dictionary", other.clone())),
                };
                disks.push(DiskSample {
                    mount: req_str(dm, "mount", 0, usize::MAX)?,
                    pct: match dm.get("pct") {
                        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
                        Some(other) => return Err(ApiErr::validation("pct", "Input should be a valid number", other.clone())),
                        None => return Err(ApiErr::validation("pct", "Field required", Value::Null)),
                    },
                    used_gb: opt_float(dm, "used_gb", 0.0)?,
                    total_gb: opt_float(dm, "total_gb", 0.0)?,
                });
            }
        } else if let Some(other) = pm.get("disks") {
            if !other.is_null() {
                return Err(ApiErr::validation("disks", "Input should be a valid list", other.clone()));
            }
        }
        let opt_bytes = |k: &str| match pm.get(k) {
            None | Some(Value::Null) => None,
            Some(v) => as_int(v).filter(|n| *n >= 0),
        };
        points.push(PointSample {
            ts_db: timeutil::fmt_db(ts_sec, ts_us),
            fields,
            uptime_sec,
            net_rx_bytes: opt_bytes("net_rx_bytes"),
            net_tx_bytes: opt_bytes("net_tx_bytes"),
            disks,
        });
    }
    // host_info (optional, all fields optional)
    let host_info = match m.get("host_info") {
        None | Some(Value::Null) => None,
        Some(Value::Object(o)) => Some((
            opt_str(o, "os", "")?,
            opt_str(o, "hostname", "")?,
            opt_str(o, "cpu_model", "")?,
            opt_float(o, "cpu_cores", 0.0)?,
            opt_float(o, "cpu_threads", 0.0)?,
            opt_float(o, "cpu_mhz", 0.0)?,
            opt_float(o, "mem_total_gb", 0.0)?,
            opt_float(o, "swap_total_gb", 0.0)?,
            opt_str(o, "os_distro", "")?,
        )),
        Some(other) => return Err(ApiErr::validation("host_info", "Input should be a valid dictionary", other.clone())),
    };

    let agent_token = h.get("x-agent-token").cloned().unwrap_or_default();
    let (sh_ver, sh_sha) = sh_agent_info(&state.root);

    let mut conn = state.db.lock().unwrap();
    let host = get_host(&conn, &tenant, &agent_id)?;
    let issued = authenticate(&host, &agent_token)?;
    let (sample_sec, report_sec) = settings::get_intervals(&conn, &tenant);
    if host.deleted {
        persist_bootstrap(&conn, &host, &issued);
        drop(conn);
        invalidate_overview(&state);
        return json_ok(json!({
            "accepted": false, "duplicate": false, "points_stored": 0,
            "agent_token": issued,
            "sh_agent_version": sh_ver, "sh_agent_sha256": sh_sha,
            "sample_interval_sec": sample_sec, "report_interval_sec": report_sec,
            "action": "delete",
        }));
    }
    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM metric_batches WHERE tenant_id=?1 AND host_id=?2 AND batch_id=?3",
            params![tenant, host.id, batch_id],
            |r| r.get(0),
        )
        .ok();
    if existing.is_some() {
        persist_bootstrap(&conn, &host, &issued);
        return json_ok(json!({
            "accepted": true, "duplicate": true, "points_stored": 0,
            "agent_token": issued,
            "sh_agent_version": sh_ver, "sh_agent_sha256": sh_sha,
            "sample_interval_sec": sample_sec, "report_interval_sec": report_sec,
            "action": "none",
        }));
    }

    let now_db = timeutil::now_db();
    let geo_ip = std::cell::RefCell::new(String::new());
    let tx = conn.transaction().map_err(|e| err(500, &e.to_string()))?;
    let stored = {
        tx.execute(
            "INSERT INTO metric_batches (tenant_id, host_id, batch_id, point_count, received_at)
             VALUES (?1,?2,?3,?4,?5)",
            params![tenant, host.id, batch_id, points.len() as i64, now_db],
        )
        .map_err(|e| err(500, &e.to_string()))?;
        let mut stored = 0i64;
        for point in &points {
            // Snap mounts filtered at ingest: overview, detail and
            // history all read from here, so they stay consistent.
            let disks: Vec<&DiskSample> = point
                .disks
                .iter()
                .filter(|d| !status::is_excluded_disk_mount(&d.mount))
                .collect();
            // Card disk = total used / total capacity over real
            // mounts (small mounts filtered, bind duplicates once);
            // disk_points below keeps every mount for the detail page.
            let disk_items: Vec<(&str, f64, f64, f64)> = disks
                .iter()
                .map(|d| (d.mount.as_str(), d.pct, d.used_gb, d.total_gb))
                .collect();
            let disk_agg = status::aggregate_disk(&disk_items);
            let f = |name: &str| point.fields.get(name).copied().flatten();
            tx.execute(
                "INSERT INTO metric_points (tenant_id, host_id, batch_id, ts, cpu_pct,
                    cpu_user_pct, cpu_system_pct, mem_pct, mem_used_gb, swap_pct,
                    load1, load5, load15, steal_pct, iowait_pct, net_rx_mbps,
                    net_tx_mbps, disk_read_mbps, disk_write_mbps, ping_ms,
                    ping_loss_pct, uptime_sec, disk_mount, disk_pct, disk_used_gb,
                    disk_total_gb)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,
                         ?17,?18,?19,?20,?21,?22,?23,?24,?25,?26)",
                params![
                    tenant, host.id, batch_id, point.ts_db,
                    f("cpu_pct"), f("cpu_user_pct"), f("cpu_system_pct"),
                    f("mem_pct"), f("mem_used_gb"), f("swap_pct"),
                    f("load1"), f("load5"), f("load15"),
                    f("steal_pct"), f("iowait_pct"),
                    status::sanitize_rate_mbps(f("net_rx_mbps")),
                    status::sanitize_rate_mbps(f("net_tx_mbps")),
                    status::sanitize_rate_mbps(f("disk_read_mbps")),
                    status::sanitize_rate_mbps(f("disk_write_mbps")),
                    f("ping_ms"), f("ping_loss_pct"), point.uptime_sec,
                    disk_agg.as_ref().map(|d| d.0.clone()),
                    disk_agg.as_ref().map(|d| d.1),
                    disk_agg.as_ref().map(|d| d.2),
                    disk_agg.as_ref().map(|d| d.3),
                ],
            )
            .map_err(|e| err(500, &e.to_string()))?;
            for disk in &disks {
                tx.execute(
                    "INSERT INTO disk_points (tenant_id, host_id, batch_id, ts, mount, pct, used_gb, total_gb)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                    params![tenant, host.id, batch_id, point.ts_db, disk.mount, disk.pct, disk.used_gb, disk.total_gb],
                )
                .map_err(|e| err(500, &e.to_string()))?;
            }
            stored += 1;
        }
        // Host row updates (static facts keep old values when empty).
        let xff = h.get("x-forwarded-for").cloned().unwrap_or_default();
        let report_ip = if !xff.is_empty() {
            xff.split(',').next().unwrap_or("").trim().to_string()
        } else {
            peer.ip().to_string()
        };
        let report_ip = if report_ip.is_empty() { host.last_report_ip.clone() } else { report_ip };
        *geo_ip.borrow_mut() = report_ip.clone();
        let (hi_os, hostname, cpu_model, hi_cores, cpu_threads, cpu_mhz, hi_mem, swap_total, hi_distro) =
            match &host_info {
                Some((os, hn, cm, cc, ct, mhz, mem, swap, distro)) => (
                    if os.is_empty() { host.os.clone() } else { os.clone() },
                    if hn.is_empty() { host.hostname.clone() } else { hn.clone() },
                    if cm.is_empty() { host.cpu_model.clone() } else { cm.clone() },
                    if *cc == 0.0 { host.cpu_cores } else { *cc },
                    if *ct == 0.0 { host.cpu_threads } else { *ct },
                    if *mhz == 0.0 { host.cpu_mhz } else { *mhz },
                    if *mem == 0.0 { host.mem_total_gb } else { *mem },
                    if *swap == 0.0 { host.swap_total_gb } else { *swap },
                    if distro.is_empty() { host.os_distro.clone() } else { distro.clone() },
                ),
                None => (
                    host.os.clone(),
                    host.hostname.clone(), host.cpu_model.clone(), host.cpu_cores,
                    host.cpu_threads, host.cpu_mhz, host.mem_total_gb, host.swap_total_gb,
                    host.os_distro.clone(),
                ),
            };
        let new_agent_version = if agent_version.is_empty() {
            host.agent_version.clone()
        } else {
            agent_version.clone()
        };
        tx.execute(
            "UPDATE hosts SET last_report_at=?1, agent_version=?2, last_report_ip=?3,
                hostname=?4, cpu_model=?5, cpu_cores=?6, cpu_threads=?7, cpu_mhz=?8,
                mem_total_gb=?9, swap_total_gb=?10, sample_interval_sec=?11,
                report_interval_sec=?12, restart_count=?13,
                spool_backlog=?14, os=?15,
                net_rx_bytes=COALESCE(?17, net_rx_bytes),
                net_tx_bytes=COALESCE(?18, net_tx_bytes),
                os_distro=?19
             WHERE id=?16",
            params![
                now_db, new_agent_version, report_ip, hostname, cpu_model, hi_cores,
                cpu_threads, cpu_mhz, hi_mem, swap_total, sample_sec, report_sec,
                restart_count, spool_backlog, hi_os, host.id,
                points.last().and_then(|p| p.net_rx_bytes),
                points.last().and_then(|p| p.net_tx_bytes), hi_distro
            ],
        )
        .map_err(|e| err(500, &e.to_string()))?;
        if let Some(new_token) = &issued {
            tx.execute(
                "UPDATE hosts SET bootstrap_used=1, agent_token_hash=?1 WHERE id=?2",
                params![security::token_hash(new_token), host.id],
            )
            .map_err(|e| err(500, &e.to_string()))?;
        }
        stored
    };
    tx.commit().map_err(|e| err(500, &e.to_string()))?;
    drop(conn);
    // Location by egress IP (cached in hosts.location/location_ip;
    // manual edits win). Lookup runs off-thread, never blocks report.
    let ip = geo_ip.into_inner();
    if !host.location_manual && is_public_ip(&ip)
        && (host.location.is_empty() || host.location_ip != ip)
    {
        spawn_geo_lookup(state.db_path.clone(), host.id, ip);
    }
    invalidate_overview(&state);
    json_ok(json!({
        "accepted": true, "duplicate": false, "points_stored": stored,
        "agent_token": issued,
        "sh_agent_version": sh_ver, "sh_agent_sha256": sh_sha,
        "sample_interval_sec": sample_sec, "report_interval_sec": report_sec,
        "action": "none",
    }))
}

pub async fn reissue_install(
    State(state): State<Arc<AppState>>,
    Path(agent_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let conn = state.db.lock().unwrap();
    current_user(&conn, &h)?;
    let host = get_host(&conn, &tenant, &agent_id)?;
    if host.deleted {
        return Err(err(404, "host not found"));
    }
    let token = security::new_token();
    let _ = conn.execute(
        "UPDATE hosts SET bootstrap_token_hash=?1, bootstrap_used=0, agent_token_hash='' WHERE id=?2",
        params![security::token_hash(&token), host.id],
    );
    json_ok(json!({
        "agent_id": host.agent_id,
        "name": host.name,
        "bootstrap_token": token,
        "install_command": security::install_command(&host.agent_id, &token, Some(&h)),
    }))
}

pub async fn rename_host(
    State(state): State<Arc<AppState>>,
    Path(agent_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let m = body_obj(&body)?;
    let name = req_str(&m, "name", 1, 64)?;
    let location = match m.get("location") {
        None => None,
        Some(Value::Null) => Some(String::new()),
        Some(_) => Some(opt_str(&m, "location", "")?.trim().chars().take(64).collect::<String>()),
    };
    let conn = state.db.lock().unwrap();
    current_user(&conn, &h)?;
    let host = get_host(&conn, &tenant, &agent_id)?;
    if host.deleted {
        return Err(err(404, "host not found"));
    }
    let name = name.trim().to_string();
    match &location {
        // Non-empty = manual location (geo lookup stops overriding);
        // empty = back to auto lookup by egress IP.
        Some(loc) => {
            let _ = conn.execute(
                "UPDATE hosts SET name=?1, location=?2, location_manual=?3, location_ip='' WHERE id=?4",
                params![name, loc, (!loc.is_empty()) as i64, host.id],
            );
        }
        None => {
            let _ = conn.execute("UPDATE hosts SET name=?1 WHERE id=?2", params![name, host.id]);
        }
    }
    drop(conn);
    invalidate_overview(&state);
    json_ok(json!({"agent_id": host.agent_id, "name": name,
                   "location": location.unwrap_or(host.location)}))
}

pub async fn delete_host(
    State(state): State<Arc<AppState>>,
    Path(agent_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let conn = state.db.lock().unwrap();
    current_user(&conn, &h)?;
    // Unknown and already-deleted ids get the exact same response.
    if let Some(host) = fetch_host(&conn, &tenant, &agent_id) {
        if !host.deleted {
            let _ = conn.execute(
                "UPDATE hosts SET deleted=1, deleted_at=?1, cleanup_confirmed=0 WHERE id=?2",
                params![timeutil::now_db(), host.id],
            );
        }
    }
    drop(conn);
    invalidate_overview(&state);
    json_ok(json!({"deleted": true, "agent_id": agent_id}))
}

pub async fn cleanup_confirm(
    State(state): State<Arc<AppState>>,
    Path(agent_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let conn = state.db.lock().unwrap();
    let host = get_host(&conn, &tenant, &agent_id)?;
    let issued = authenticate(&host, h.get("x-agent-token").map(|s| s.as_str()).unwrap_or(""))?;
    if host.deleted && !host.cleanup_confirmed {
        // Python commits only on this path (bootstrap consumption
        // included); otherwise the session rolls back.
        persist_bootstrap(&conn, &host, &issued);
        let _ = conn.execute(
            "UPDATE hosts SET cleanup_confirmed=1 WHERE id=?1",
            params![host.id],
        );
    }
    drop(conn);
    invalidate_overview(&state);
    json_ok(json!({"ok": true}))
}

// ---------- overview / status / detail ----------

fn parse_deleted_query(q: &HashMap<String, String>) -> Result<bool, ApiErr> {
    match q.get("deleted").map(|s| s.to_lowercase()).as_deref() {
        None => Ok(false),
        Some("1" | "true" | "yes" | "on" | "t" | "y") => Ok(true),
        Some("0" | "false" | "no" | "off" | "f" | "n") => Ok(false),
        Some(other) => Err(ApiErr::Validation(vec![json!({
            "type": "bool_parsing", "loc": ["query", "deleted"],
            "msg": "Input should be a valid boolean", "input": other
        })])),
    }
}

fn fetch_hosts(conn: &Connection, tenant: &str, deleted: bool) -> Vec<Host> {
    let mut stmt = match conn.prepare(&format!(
        "SELECT {HOST_COLS} FROM hosts WHERE tenant_id=?1 AND deleted=?2 ORDER BY created_at"
    )) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let rows = stmt.query_map(params![tenant, deleted as i64], host_from_row);
    match rows {
        Ok(it) => it.flatten().collect(),
        Err(_) => Vec::new(),
    }
}

fn opt_nonzero_i(v: i64) -> Value {
    if v == 0 { Value::Null } else { json!(v) }
}
fn opt_nonzero_f(v: f64) -> Value {
    if v == 0.0 { Value::Null } else { json!(v) }
}
fn opt_nonempty(s: &str) -> Value {
    if s.is_empty() { Value::Null } else { json!(s) }
}

fn overview_payload(conn: &Connection, tenant: &str, deleted: bool) -> Value {
    let now = timeutil::now_unix();
    let (sample_sec, report_sec) = settings::get_intervals(conn, tenant);
    let hosts = fetch_hosts(conn, tenant, deleted);
    let mut rows: Vec<Value> = Vec::with_capacity(hosts.len());
    for host in &hosts {
        let (batch_id, points) = latest_batch_points(conn, tenant, host.id);
        let latest = points.last().cloned().unwrap_or(Value::Null);
        let getf = |k: &str| latest.get(k).and_then(|v| v.as_f64());
        let status = status::compute_status(
            last_report_unix(host),
            host.report_interval_sec,
            getf("cpu_pct"),
            getf("mem_pct"),
            getf("disk_pct"),
            now,
        );
        rows.push(json!({
            "agent_id": host.agent_id, "name": host.name, "os": host.os, "os_distro": host.os_distro,
            "arch": host.arch, "status": status,
            "metric_scope": host.metric_scope,
            "cpu_pct": latest.get("cpu_pct").cloned().unwrap_or(Value::Null),
            "mem_pct": latest.get("mem_pct").cloned().unwrap_or(Value::Null),
            "disk_pct": latest.get("disk_pct").cloned().unwrap_or(Value::Null),
            "disk_mount": latest.get("disk_mount").cloned().unwrap_or(Value::Null),
            "net_rx_mbps": latest.get("net_rx_mbps").cloned().unwrap_or(Value::Null),
            "net_tx_mbps": latest.get("net_tx_mbps").cloned().unwrap_or(Value::Null),
            "load1": latest.get("load1").cloned().unwrap_or(Value::Null),
            "load5": latest.get("load5").cloned().unwrap_or(Value::Null),
            "load15": latest.get("load15").cloned().unwrap_or(Value::Null),
            "uptime_sec": latest.get("uptime_sec").cloned().unwrap_or(Value::Null),
            "agent_version": host.agent_version,
            "location": opt_nonempty(&host.location),
            "net_rx_bytes": host.net_rx_bytes,
            "net_tx_bytes": host.net_tx_bytes,
            "last_report_ip": opt_nonempty(&host.last_report_ip),
            "swap_pct": latest.get("swap_pct").cloned().unwrap_or(Value::Null),
            "disk_read_mbps": latest.get("disk_read_mbps").cloned().unwrap_or(Value::Null),
            "disk_write_mbps": latest.get("disk_write_mbps").cloned().unwrap_or(Value::Null),
            "cpu_cores": opt_nonzero_f(host.cpu_cores),
            "cpu_model": opt_nonempty(&host.cpu_model),
            "mem_total_gb": opt_nonzero_f(host.mem_total_gb),
            "swap_total_gb": opt_nonzero_f(host.swap_total_gb),
            "disk_total_gb": latest.get("disk_total_gb").cloned().unwrap_or(Value::Null),
            "batch_id": batch_id,
            "points": points,
            "last_report_at": iso_utc(&host.last_report_at),
            "deleted": host.deleted,
            "deleted_at": iso_utc(&host.deleted_at),
            "cleanup_confirmed": host.cleanup_confirmed,
        }));
    }
    // Anomaly-first ordering, then oldest last-report first.
    rows.sort_by(|a, b| {
        let oa = status::status_order(a["status"].as_str().unwrap_or(""));
        let ob = status::status_order(b["status"].as_str().unwrap_or(""));
        oa.cmp(&ob).then_with(|| {
            a["last_report_at"].as_str().unwrap_or("")
                .cmp(b["last_report_at"].as_str().unwrap_or(""))
        })
    });
    let total = rows.len();
    json!({
        "hosts": rows,
        "total": total,
        "sample_interval_sec": sample_sec,
        "report_interval_sec": report_sec,
    })
}

pub async fn list_hosts(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let deleted = parse_deleted_query(&q)?;
    {
        let conn = state.db.lock().unwrap();
        current_user(&conn, &h)?;
    }
    // Short cache (5 s): concurrent overview polls on a cold, large DB
    // share one computation instead of each re-scanning; any mutation
    // (report/register/rename/delete/intervals) invalidates at once.
    let key = (tenant.clone(), deleted);
    if let Ok(cache) = state.overview_cache.lock() {
        if let Some((at, payload)) = cache.get(&key) {
            if at.elapsed() < std::time::Duration::from_secs(5) {
                return json_ok(payload.clone());
            }
        }
    }
    let payload = {
        let conn = state.db.lock().unwrap();
        overview_payload(&conn, &tenant, deleted)
    };
    if let Ok(mut cache) = state.overview_cache.lock() {
        cache.insert(key, (Instant::now(), payload.clone()));
    }
    json_ok(payload)
}

pub async fn host_status(
    State(state): State<Arc<AppState>>,
    Path(agent_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    // Public per-host liveness probe for the install script.
    let h = headers_map(&headers);
    let conn = state.db.lock().unwrap();
    let host = get_host(&conn, &tenant_of(&h), &agent_id)?;
    if host.deleted {
        return Err(err(404, "host not found"));
    }
    let online = status::compute_status(
        last_report_unix(&host),
        host.report_interval_sec,
        None, None, None,
        timeutil::now_unix(),
    ) != "Offline";
    json_ok(json!({
        "agent_id": host.agent_id,
        "online": online,
        "last_report_at": iso_utc(&host.last_report_at),
    }))
}

pub async fn host_detail(
    State(state): State<Arc<AppState>>,
    Path(agent_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let conn = state.db.lock().unwrap();
    current_user(&conn, &h)?;
    let host = get_host(&conn, &tenant, &agent_id)?;
    if host.deleted {
        return Err(err(404, "host not found"));
    }
    // Latest 720 points by ts, oldest first.
    let mut stmt = conn
        .prepare(
            "SELECT cpu_pct, mem_pct, disk_pct, disk_mount, load1, load5, load15, uptime_sec
             FROM metric_points WHERE tenant_id=?1 AND host_id=?2
             ORDER BY ts DESC LIMIT 720",
        )
        .map_err(|e| err(500, &e.to_string()))?;
    let mut points: Vec<(Option<f64>, Option<f64>, Option<f64>, Option<String>, Option<f64>, Option<f64>, Option<f64>, Option<i64>)> =
        stmt.query_map(params![tenant, host.id], |r| {
            Ok((
                r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?,
                r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?,
            ))
        })
        .map(|it| it.flatten().collect())
        .unwrap_or_default();
    points.reverse();
    let cpu_values: Vec<Option<f64>> = points.iter().map(|p| p.0).collect();
    let (avg, maximum, latest_cpu) = status::summarize(&cpu_values);
    let latest = points.last();
    let status = status::compute_status(
        last_report_unix(&host),
        host.report_interval_sec,
        latest.and_then(|p| p.0),
        latest.and_then(|p| p.1),
        latest.and_then(|p| p.2),
        timeutil::now_unix(),
    );
    json_ok(json!({
        "agent_id": host.agent_id, "name": host.name, "os": host.os, "os_distro": host.os_distro,
        "arch": host.arch, "status": status,
        "metric_scope": host.metric_scope,
        "agent_version": host.agent_version,
        "restart_count": host.restart_count, "spool_backlog": host.spool_backlog,
        "last_report_at": iso_utc(&host.last_report_at),
        "last_report_ip": opt_nonempty(&host.last_report_ip),
        "host_info": {
            "hostname": opt_nonempty(&host.hostname),
            "cpu_model": opt_nonempty(&host.cpu_model),
            "cpu_cores": opt_nonzero_f(host.cpu_cores),
            "cpu_threads": opt_nonzero_f(host.cpu_threads),
            "cpu_mhz": opt_nonzero_f(host.cpu_mhz),
            "mem_total_gb": opt_nonzero_f(host.mem_total_gb),
            "swap_total_gb": opt_nonzero_f(host.swap_total_gb),
        },
        "cpu": {"avg": avg, "max": maximum, "latest": latest_cpu,
                "p95": status::p95(&cpu_values)},
        "latest": {
            "cpu_pct": latest.and_then(|p| p.0),
            "mem_pct": latest.and_then(|p| p.1),
            "disk_pct": latest.and_then(|p| p.2),
            "disk_mount": latest.and_then(|p| p.3.clone()),
            "load1": latest.and_then(|p| p.4),
            "load5": latest.and_then(|p| p.5),
            "load15": latest.and_then(|p| p.6),
            "uptime_sec": latest.and_then(|p| p.7),
        },
    }))
}

// ---------- history ----------

pub const HISTORY_RANGES: &[(&str, i64)] = &[
    ("1h", 3600), ("3h", 3 * 3600), ("6h", 6 * 3600), ("12h", 12 * 3600),
    ("24h", 24 * 3600), ("72h", 72 * 3600), ("7d", 7 * 86400),
    ("15d", 15 * 86400), ("30d", 30 * 86400), ("3m", 90 * 86400),
    ("6m", 180 * 86400), ("1y", 365 * 86400), ("3y", 3 * 365 * 86400),
    ("6y", 6 * 365 * 86400),
];
const MAX_HISTORY_POINTS: i64 = 500;
/// Single source of truth in retention (rollup columns mirror this).
const HISTORY_METRICS: &[&str] = retention::METRICS;

/// Bucket width: 120 s floor, widening to ceil(range/500) so the
/// series stays <= ~500 points (the p99 axis scaling itself is
/// frontend-side; the server only serves bucketed averages).
pub fn history_bucket_sec(range_sec: i64) -> i64 {
    let widened = (range_sec + MAX_HISTORY_POINTS - 1) / MAX_HISTORY_POINTS;
    widened.max(120)
}

fn history_bucket_main(conn: &Connection, bucket_sec: i64, tenant: &str, host_id: i64, start_db: &str, start_epoch: i64) -> Vec<Value> {
    // Window reaching into sealed (pruned) territory: 1 h / 5 m
    // rollups + raw, count-weighted. Short windows keep the exact
    // legacy raw AVG query below.
    let (sealed_until, pruned_5m_until) = retention::watermarks(conn);
    if start_epoch < sealed_until {
        return retention::merged_history_main(
            conn, bucket_sec, tenant, host_id, start_epoch, sealed_until, pruned_5m_until,
        );
    }
    let cols = HISTORY_METRICS
        .iter()
        .map(|m| format!("AVG({m}) AS {m}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT CAST((julianday(ts) - 2440587.5) * 86400 / ?1 AS INTEGER) AS b,
                MIN(ts) AS ts, {cols}
         FROM metric_points WHERE tenant_id=?2 AND host_id=?3 AND ts>=?4
         GROUP BY b ORDER BY b ASC"
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let rows = stmt.query_map(params![bucket_sec, tenant, host_id, start_db], |r| {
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
        for (i, m) in HISTORY_METRICS.iter().enumerate() {
            obj.insert(m.to_string(), json!(r.get::<_, Option<f64>>(2 + i)?));
        }
        Ok(Value::Object(obj))
    });
    match rows {
        Ok(it) => it.flatten().collect(),
        Err(_) => Vec::new(),
    }
}

fn history_bucket_disk(conn: &Connection, bucket_sec: i64, tenant: &str, host_id: i64, start_db: &str, start_epoch: i64) -> Vec<Value> {
    let (sealed_until, pruned_5m_until) = retention::watermarks(conn);
    if start_epoch < sealed_until {
        return retention::merged_history_disk(
            conn, bucket_sec, tenant, host_id, start_epoch, sealed_until, pruned_5m_until,
        );
    }
    let mut stmt = match conn.prepare(
        "SELECT mount,
                CAST((julianday(ts) - 2440587.5) * 86400 / ?1 AS INTEGER) AS b,
                MIN(ts) AS ts, AVG(pct) AS pct
         FROM disk_points WHERE tenant_id=?2 AND host_id=?3 AND ts>=?4
         GROUP BY mount, b ORDER BY mount, b ASC",
    ) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let rows = stmt.query_map(params![bucket_sec, tenant, host_id, start_db], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<f64>>(3)?,
        ))
    });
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

pub async fn host_history(
    State(state): State<Arc<AppState>>,
    Path(agent_id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> ApiResult {
    let h = headers_map(&headers);
    let tenant = tenant_of(&h);
    let range = q.get("range").cloned().unwrap_or_else(|| "3h".to_string());
    let (host, latest_batch_id) = {
        let conn = state.db.lock().unwrap();
        current_user(&conn, &h)?;
        let host = get_host(&conn, &tenant, &agent_id)?;
        if host.deleted {
            return Err(err(404, "host not found"));
        }
        let latest_batch_id: Option<String> = conn
            .query_row(
                "SELECT batch_id FROM metric_batches WHERE tenant_id=?1 AND host_id=?2
                 ORDER BY received_at DESC, id DESC LIMIT 1",
                params![tenant, host.id],
                |r| r.get(0),
            )
            .ok();
        (host, latest_batch_id)
    };
    let range_sec = HISTORY_RANGES
        .iter()
        .find(|(name, _)| *name == range)
        .map(|(_, secs)| *secs)
        .ok_or_else(|| err(400, "不支持的时间范围"))?;
    let (now_sec, now_us) = timeutil::now_parts();
    let start_sec = now_sec - range_sec;
    let bucket_sec = history_bucket_sec(range_sec);
    let from = timeutil::fmt_iso_utc(start_sec, now_us);
    let to = timeutil::fmt_iso_utc(now_sec, now_us);

    // 60 s payload cache keyed by latest batch, like the Python server:
    // a new batch can never be shadowed by an older cached payload.
    let cache_key = (tenant.clone(), host.id, range.clone(), latest_batch_id.clone());
    if let Ok(cache) = state.history_cache.lock() {
        if let Some((at, payload)) = cache.get(&cache_key) {
            if at.elapsed() < std::time::Duration::from_secs(60) {
                return json_ok(json!({
                    "agent_id": host.agent_id, "range": range,
                    "from": from, "to": to,
                    "bucket_sec": payload["bucket_sec"],
                    "points": payload["points"], "mounts": payload["mounts"],
                    "disk_mounts": payload["disk_mounts"],
                }));
            }
        }
    }

    // Two independent bucket scans on their own connections, in
    // parallel (WAL readers never block each other).
    let start_db = timeutil::fmt_db(start_sec, now_us);
    let host_id = host.id;
    let (points, disk_mounts) = if state.db_path == ":memory:" {
        // A second connection would see a different empty database.
        let conn = state.db.lock().unwrap();
        (
            history_bucket_main(&conn, bucket_sec, &tenant, host_id, &start_db, start_sec),
            history_bucket_disk(&conn, bucket_sec, &tenant, host_id, &start_db, start_sec),
        )
    } else {
        let (p1, t1, s1) = (state.db_path.clone(), tenant.clone(), start_db.clone());
        let main_task = tokio::task::spawn_blocking(move || {
            match crate::db::open(&p1) {
                Ok(conn) => history_bucket_main(&conn, bucket_sec, &t1, host_id, &s1, start_sec),
                Err(_) => Vec::new(),
            }
        });
        let (p2, t2, s2) = (state.db_path.clone(), tenant.clone(), start_db.clone());
        let disk_task = tokio::task::spawn_blocking(move || {
            match crate::db::open(&p2) {
                Ok(conn) => history_bucket_disk(&conn, bucket_sec, &t2, host_id, &s2, start_sec),
                Err(_) => Vec::new(),
            }
        });
        (
            main_task.await.unwrap_or_default(),
            disk_task.await.unwrap_or_default(),
        )
    };

    // Latest per-mount capacities from the latest batch.
    let mounts = {
        let conn = state.db.lock().unwrap();
        let mut mounts: Vec<Value> = Vec::new();
        if let Some(bid) = &latest_batch_id {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT mount, pct, used_gb, total_gb FROM disk_points
                 WHERE tenant_id=?1 AND host_id=?2 AND batch_id=?3
                 ORDER BY ts DESC, id DESC",
            ) {
                if let Ok(it) = stmt.query_map(params![tenant, host.id, bid], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, f64>(1)?,
                        r.get::<_, f64>(2)?,
                        r.get::<_, f64>(3)?,
                    ))
                }) {
                    let mut seen: Vec<String> = Vec::new();
                    for (mount, pct, used_gb, total_gb) in it.flatten() {
                        if !seen.contains(&mount) {
                            seen.push(mount.clone());
                            mounts.push(json!({
                                "mount": mount, "pct": pct,
                                "used_gb": used_gb, "total_gb": total_gb,
                            }));
                        }
                    }
                }
            }
        }
        mounts.sort_by(|a, b| {
            b["pct"].as_f64().unwrap_or(0.0)
                .partial_cmp(&a["pct"].as_f64().unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        mounts
    };

    let payload = json!({
        "bucket_sec": bucket_sec, "points": points,
        "mounts": mounts, "disk_mounts": disk_mounts,
    });
    if let Ok(mut cache) = state.history_cache.lock() {
        if cache.len() >= 512 {
            if let Some(first) = cache.keys().next().cloned() {
                cache.remove(&first);
            }
        }
        cache.insert(cache_key, (Instant::now(), payload.clone()));
    }
    json_ok(json!({
        "agent_id": host.agent_id, "range": range,
        "from": from, "to": to,
        "bucket_sec": bucket_sec, "points": payload["points"],
        "mounts": payload["mounts"], "disk_mounts": payload["disk_mounts"],
    }))
}

// ---------- public page ----------

fn public_host_rows(conn: &Connection, tenant: &str) -> Vec<Value> {
    let now = timeutil::now_unix();
    let hosts = fetch_hosts(conn, tenant, false);
    let mut rows: Vec<Value> = Vec::with_capacity(hosts.len());
    for host in &hosts {
        let (batch_id, points) = latest_batch_points(conn, tenant, host.id);
        let latest = points.last().cloned().unwrap_or(Value::Null);
        let getf = |k: &str| latest.get(k).and_then(|v| v.as_f64());
        let status = status::compute_status(
            last_report_unix(host),
            host.report_interval_sec,
            getf("cpu_pct"),
            getf("mem_pct"),
            getf("disk_pct"),
            now,
        );
        // Status + basic metrics only: no IP, version, processes, specs.
        rows.push(json!({
            "agent_id": host.agent_id, "name": host.name, "os": host.os, "os_distro": host.os_distro,
            "metric_scope": host.metric_scope,
            "location": opt_nonempty(&host.location),
            "net_rx_bytes": host.net_rx_bytes,
            "net_tx_bytes": host.net_tx_bytes,
            "status": status,
            "cpu_pct": latest.get("cpu_pct").cloned().unwrap_or(Value::Null),
            "mem_pct": latest.get("mem_pct").cloned().unwrap_or(Value::Null),
            "disk_pct": latest.get("disk_pct").cloned().unwrap_or(Value::Null),
            "disk_mount": latest.get("disk_mount").cloned().unwrap_or(Value::Null),
            "net_rx_mbps": latest.get("net_rx_mbps").cloned().unwrap_or(Value::Null),
            "net_tx_mbps": latest.get("net_tx_mbps").cloned().unwrap_or(Value::Null),
            "load1": latest.get("load1").cloned().unwrap_or(Value::Null),
            "load5": latest.get("load5").cloned().unwrap_or(Value::Null),
            "load15": latest.get("load15").cloned().unwrap_or(Value::Null),
            "uptime_sec": latest.get("uptime_sec").cloned().unwrap_or(Value::Null),
            "batch_id": batch_id,
            "points": points,
            "last_report_at": iso_utc(&host.last_report_at),
        }));
    }
    rows.sort_by(|a, b| {
        let oa = status::status_order(a["status"].as_str().unwrap_or(""));
        let ob = status::status_order(b["status"].as_str().unwrap_or(""));
        oa.cmp(&ob).then_with(|| {
            a["last_report_at"].as_str().unwrap_or("")
                .cmp(b["last_report_at"].as_str().unwrap_or(""))
        })
    });
    rows
}

fn public_tenant_or_404(conn: &Connection, token: &str) -> Result<String, ApiErr> {
    let tenant = settings::find_public_tenant(conn, token).ok_or_else(|| err(404, "not found"))?;
    let enabled = settings::get_system_settings(conn, &tenant)
        .get("public_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !enabled {
        return Err(err(404, "not found"));
    }
    Ok(tenant)
}

pub async fn public_hosts(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
) -> ApiResult {
    let conn = state.db.lock().unwrap();
    let tenant = public_tenant_or_404(&conn, &token)?;
    let (sample_sec, report_sec) = settings::get_intervals(&conn, &tenant);
    json_ok(json!({
        "hosts": public_host_rows(&conn, &tenant),
        "sample_interval_sec": sample_sec,
        "report_interval_sec": report_sec,
    }))
}

pub async fn public_page(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
) -> ApiResult {
    {
        let conn = state.db.lock().unwrap();
        public_tenant_or_404(&conn, &token)?;
    }
    serve_file(&state.root.join("web/index.html"), "text/html; charset=utf-8", None)
}

// ---------- index / install scripts / static ----------

pub fn serve_file(
    path: &std::path::Path,
    content_type: &str,
    download_name: Option<&str>,
) -> ApiResult {
    match std::fs::read(path) {
        Ok(bytes) => {
            let mut resp = Response::new(axum::body::Body::from(bytes));
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                content_type.parse().unwrap(),
            );
            if let Some(name) = download_name {
                resp.headers_mut().insert(
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{name}\"").parse().unwrap(),
                );
            }
            Ok(resp)
        }
        Err(_) => Err(err(404, "not found")),
    }
}

pub async fn index(State(state): State<Arc<AppState>>) -> ApiResult {
    let index_html = state.root.join("web/index.html");
    if index_html.is_file() {
        return serve_file(&index_html, "text/html; charset=utf-8", None);
    }
    let mut resp = Response::new(axum::body::Body::from(
        "Argus 中心端已运行，前端尚未部署（web/index.html 不存在）。\
         API 见 /api/version、/api/hosts，安装脚本见 /install-sh.sh。",
    ));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        "text/plain; charset=utf-8".parse().unwrap(),
    );
    Ok(resp)
}

/// sh agent script served by the centre itself: version parsed from
/// the ARGUS_AGENT_SH_VERSION line, SHA-256 over the exact bytes.
/// The sh agent auto-updates against these two values.
pub fn sh_agent_info(root: &std::path::Path) -> (String, String) {
    let path = root.join("agent-sh/argus-agent.sh");
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(_) => return (String::new(), String::new()),
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut version = String::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("ARGUS_AGENT_SH_VERSION=") {
            version = rest.trim().trim_matches('"').to_string();
            break;
        }
    }
    (version, security::sha256_hex(&bytes))
}

pub async fn agent_sh(State(state): State<Arc<AppState>>) -> ApiResult {
    let path = state.root.join("agent-sh/argus-agent.sh");
    if !path.is_file() {
        return Err(err(404, "agent.sh not found"));
    }
    serve_file(&path, "text/x-sh; charset=utf-8", Some("argus-agent.sh"))
}

pub async fn install_sh_agent(State(state): State<Arc<AppState>>) -> ApiResult {
    let path = state.root.join("scripts/install-sh.sh");
    if !path.is_file() {
        return Err(err(404, "install-sh.sh not found"));
    }
    serve_file(&path, "text/x-sh; charset=utf-8", Some("install-sh.sh"))
}

pub async fn api_agent_sh_version(State(state): State<Arc<AppState>>) -> ApiResult {
    let (version, sha256) = sh_agent_info(&state.root);
    if version.is_empty() {
        return Err(err(404, "agent.sh not found"));
    }
    json_ok(json!({"version": version, "sha256": sha256}))
}

fn static_content_type(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Static fallback for web/ (registered last, like StaticFiles mount).
/// JS/CSS get Cache-Control: no-cache; ETag/Last-Modified revalidation
/// is honoured so no-cache still answers 304 when unchanged.
pub async fn static_fallback(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let raw_path = uri.path();
    // FastAPI redirects trailing-slash API paths (307); keep that.
    if raw_path.len() > 1 && raw_path.ends_with('/') && raw_path.starts_with("/api/") {
        let target = match uri.query() {
            Some(q) => format!("{}?{}", raw_path.trim_end_matches('/'), q),
            None => raw_path.trim_end_matches('/').to_string(),
        };
        let mut resp = Response::new(axum::body::Body::empty());
        *resp.status_mut() = StatusCode::TEMPORARY_REDIRECT;
        resp.headers_mut()
            .insert(header::LOCATION, target.parse().unwrap());
        return resp;
    }
    let rel = raw_path.trim_start_matches('/');
    // Path traversal guard: no dot segments, no backslashes.
    if rel.split('/').any(|seg| seg == ".." || seg == ".") || rel.contains('\\') {
        return plain_404();
    }
    let web_dir = state.root.join("web");
    let mut file_path = web_dir.join(rel);
    if file_path.is_dir() {
        file_path = file_path.join("index.html");
    }
    let meta = match std::fs::metadata(&file_path) {
        Ok(m) if m.is_file() => m,
        _ => return plain_404(),
    };
    let modified = meta.modified().ok();
    let modified_unix = modified
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let etag = format!("\"{:x}-{:x}\"", modified_unix, meta.len());
    let h = headers_map(&headers);
    if h.get("if-none-match").map(|v| v.trim()) == Some(etag.as_str()) {
        return not_modified(&etag, &file_path);
    }
    if let Some(ims) = h.get("if-modified-since") {
        if let Some(ims_unix) = parse_http_date(ims) {
            if modified_unix <= ims_unix {
                return not_modified(&etag, &file_path);
            }
        }
    }
    match std::fs::read(&file_path) {
        Ok(bytes) => {
            let mut resp = Response::new(axum::body::Body::from(bytes));
            let headers_mut = resp.headers_mut();
            headers_mut.insert(
                header::CONTENT_TYPE,
                static_content_type(&file_path).parse().unwrap(),
            );
            headers_mut.insert(header::ETAG, etag.parse().unwrap());
            if let Some(lm) = http_date(modified_unix) {
                headers_mut.insert(header::LAST_MODIFIED, lm.parse().unwrap());
            }
            if rel.ends_with(".js") || rel.ends_with(".css") {
                headers_mut.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
            }
            resp
        }
        Err(_) => plain_404(),
    }
}

fn not_modified(etag: &str, file_path: &std::path::Path) -> Response {
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = StatusCode::NOT_MODIFIED;
    resp.headers_mut().insert(header::ETAG, etag.parse().unwrap());
    let rel = file_path.to_string_lossy();
    if rel.ends_with(".js") || rel.ends_with(".css") {
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    }
    resp
}

fn plain_404() -> Response {
    // Starlette StaticFiles answers plain-text "Not Found".
    let mut resp = Response::new(axum::body::Body::from("Not Found"));
    *resp.status_mut() = StatusCode::NOT_FOUND;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        "text/plain; charset=utf-8".parse().unwrap(),
    );
    resp
}

const MONTHS: &[&str] = &[
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const DAYS: &[&str] = &["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

fn http_date(unix: i64) -> Option<String> {
    // "Wed, 21 Oct 2015 07:28:00 GMT" — weekday from days since epoch
    // (1970-01-01 was a Thursday).
    let days = unix.div_euclid(86_400);
    let weekday = DAYS[((days % 7 + 7 + 3) % 7) as usize];
    let iso = timeutil::fmt_db(unix, 0); // YYYY-MM-DD HH:MM:SS
    let month: usize = iso[5..7].parse().ok()?;
    Some(format!(
        "{weekday}, {} {} {} {} GMT",
        &iso[8..10],
        MONTHS[month - 1],
        &iso[0..4],
        &iso[11..19]
    ))
}

fn parse_http_date(s: &str) -> Option<i64> {
    // IMF-fixdate only: "Wed, 21 Oct 2015 07:28:00 GMT"
    let s = s.trim().strip_suffix(" GMT")?;
    let (_, rest) = s.split_once(", ")?;
    let parts: Vec<&str> = rest.split(' ').collect();
    if parts.len() != 4 {
        return None;
    }
    let month = MONTHS.iter().position(|m| *m == parts[1])? + 1;
    let iso = format!("{}-{:02}-{}T{}Z", parts[2], month, parts[0], parts[3]);
    timeutil::parse_iso(&iso).map(|(sec, _)| sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_widths() {
        assert_eq!(history_bucket_sec(3600), 120);
        assert_eq!(history_bucket_sec(3 * 3600), 120);
        assert_eq!(history_bucket_sec(24 * 3600), 173); // ceil(86400/500)
        assert_eq!(history_bucket_sec(30 * 86400), 5184);
        assert_eq!(history_bucket_sec(6 * 365 * 86400), 378_432);
    }

    #[test]
    fn http_date_roundtrip() {
        let unix = timeutil::parse_iso("2015-10-21T07:28:00Z").unwrap().0;
        let s = http_date(unix).unwrap();
        assert_eq!(s, "Wed, 21 Oct 2015 07:28:00 GMT");
        assert_eq!(parse_http_date(&s), Some(unix));
    }
}
