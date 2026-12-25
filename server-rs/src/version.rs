//! Version source: repo-root VERSION file, mirroring server/version.py.

use std::path::Path;

pub const DEFAULT_VERSION: &str = "0.2.0";

/// Repo-root VERSION file (read at startup, like APP_VERSION).
pub fn app_version(root: &Path) -> String {
    match std::fs::read_to_string(root.join("VERSION")) {
        Ok(v) => {
            let v = v.trim().to_string();
            if v.is_empty() { DEFAULT_VERSION.into() } else { v }
        }
        Err(_) => DEFAULT_VERSION.into(),
    }
}
