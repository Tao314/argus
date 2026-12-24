//! Argus centre server, Rust rewrite.
//!
//! Drop-in replacement for the Python/FastAPI server (server/):
//! same 29 endpoints, same SQLite argus.db, same env vars
//! (ARGUS_DB_URL, ARGUS_PUBLIC_URL, ARGUS_DESIRED_AGENT_VERSION,
//! ARGUS_ROLLOUT_PERCENT, EMAIL_AUTH, SMTP_*, HOST, PORT).
//! Listens on 127.0.0.1:7000 by default (HOST/PORT override),
//! behind the same nginx reverse proxy. The Python server stays in
//! place for rollback; web/ is served unchanged.

mod db;
mod email;
mod handlers;
mod retention;
mod security;
mod settings;
mod status;
mod timeutil;
mod version;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::routing::{delete, get, post, put};
use axum::Router;
use serde_json::Value;

pub struct AppState {
    pub db: Mutex<rusqlite::Connection>,
    pub db_path: String,
    /// Repo root holding web/, scripts/ and VERSION.
    pub root: PathBuf,
    pub version: String,
    /// Overview short cache: (tenant, deleted) -> (stored_at, payload).
    pub overview_cache: Mutex<HashMap<(String, bool), (Instant, Value)>>,
    /// History payload cache: (tenant, host_id, range, latest_batch).
    pub history_cache:
        Mutex<HashMap<(String, i64, String, Option<String>), (Instant, Value)>>,
}

/// Find the repo root (web/ + scripts/ + VERSION). ARGUS_ROOT wins;
/// then the working directory (systemd WorkingDirectory=/opt/argus);
/// then ancestors of the executable (server-rs/target/release/...).
fn find_root() -> PathBuf {
    if let Ok(root) = std::env::var("ARGUS_ROOT") {
        if !root.trim().is_empty() {
            return PathBuf::from(root.trim());
        }
    }
    let looks_like_root = |p: &std::path::Path| {
        p.join("web").is_dir() && p.join("scripts").is_dir()
    };
    if let Ok(cwd) = std::env::current_dir() {
        if looks_like_root(&cwd) {
            return cwd;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(|p| p.to_path_buf());
        for _ in 0..6 {
            match dir {
                Some(ref d) => {
                    if looks_like_root(d) {
                        return d.clone();
                    }
                    dir = d.parent().map(|p| p.to_path_buf());
                }
                None => break,
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(handlers::health))
        .route("/api/version", get(handlers::api_version))
        .route("/api/auth/send-code", post(handlers::send_code))
        .route("/api/auth/register", post(handlers::register))
        .route("/api/auth/login", post(handlers::login))
        .route("/api/auth/me", get(handlers::me))
        .route("/api/auth/change-password", post(handlers::change_password))
        .route("/api/auth/change-email", post(handlers::change_email))
        .route("/api/admin/users", post(handlers::admin_create_user))
        .route("/api/settings/intervals", get(handlers::get_intervals))
        .route("/api/settings/intervals", put(handlers::put_intervals))
        .route("/api/settings/system", get(handlers::get_system_settings))
        .route("/api/settings/system", put(handlers::put_system_settings))
        .route(
            "/api/settings/system/public/regenerate",
            post(handlers::regenerate_public_token),
        )
        .route("/api/hosts", post(handlers::register_host))
        .route("/api/hosts", get(handlers::list_hosts))
        .route("/api/hosts/{agent_id}/report", post(handlers::report))
        .route(
            "/api/hosts/{agent_id}/reissue-install",
            post(handlers::reissue_install),
        )
        .route("/api/hosts/{agent_id}", put(handlers::rename_host))
        .route("/api/hosts/{agent_id}", delete(handlers::delete_host))
        .route(
            "/api/hosts/{agent_id}/cleanup-confirm",
            post(handlers::cleanup_confirm),
        )
        .route("/api/hosts/{agent_id}/status", get(handlers::host_status))
        .route("/api/hosts/{agent_id}", get(handlers::host_detail))
        .route("/api/hosts/{agent_id}/history", get(handlers::host_history))
        .route("/api/public/{token}/hosts", get(handlers::public_hosts))
        .route("/public/{token}", get(handlers::public_page))
        .route("/", get(handlers::index))
        .route("/install.sh", get(handlers::install_sh))
        .route("/install-sh.sh", get(handlers::install_sh_agent))
        .route("/agent.sh", get(handlers::agent_sh))
        .route("/api/agent-sh/version", get(handlers::api_agent_sh_version))
        .route("/install.ps1", get(handlers::install_ps1))
        // Static web/ fallback last, like the StaticFiles mount.
        .fallback(handlers::static_fallback)
        .method_not_allowed_fallback(|| async {
            (
                axum::http::StatusCode::METHOD_NOT_ALLOWED,
                axum::Json(serde_json::json!({"detail": "Method Not Allowed"})),
            )
        })
        .with_state(state)
}

#[tokio::main]
async fn main() {
    let root = find_root();
    let app_version = version::app_version(&root);
    let db_path = db::db_path_from_env();
    let conn = db::open(&db_path).unwrap_or_else(|e| {
        eprintln!("argus-server: cannot open database {db_path}: {e}");
        std::process::exit(1);
    });
    if let Err(e) = db::init_schema(&conn) {
        eprintln!("argus-server: schema init failed: {e}");
        std::process::exit(1);
    }
    let state = Arc::new(AppState {
        db: Mutex::new(conn),
        db_path,
        root,
        version: app_version,
        overview_cache: Mutex::new(HashMap::new()),
        history_cache: Mutex::new(HashMap::new()),
    });
    // Retention/downsampling mount point (separate subtask; no-op now).
    retention::spawn(state.clone());

    let host = std::env::var("HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or(7000);
    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap_or_else(|e| {
        eprintln!("argus-server: cannot bind {addr}: {e}");
        std::process::exit(1);
    });
    eprintln!(
        "argus-server {} listening on {addr} (db={}, root={})",
        state.version,
        state.db_path,
        state.root.display()
    );
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
    .expect("server error");
}
