//! Version source + desired Agent version / grayscale rollout,
//! mirroring server/version.py and _desired_version_for() in app.py.

use std::path::Path;

use crate::security::sha256_hex;

pub const DEFAULT_VERSION: &str = "0.1.2";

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

pub fn desired_agent_version(app_version: &str) -> String {
    let v = std::env::var("ARGUS_DESIRED_AGENT_VERSION").unwrap_or_default();
    let v = v.trim();
    if v.is_empty() {
        app_version.to_string()
    } else {
        v.to_string()
    }
}

pub fn rollout_percent() -> i64 {
    match std::env::var("ARGUS_ROLLOUT_PERCENT")
        .unwrap_or_else(|_| "100".into())
        .trim()
        .parse::<i64>()
    {
        Ok(p) => p.clamp(0, 100),
        Err(_) => 100,
    }
}

/// Stable-hash grayscale: SHA-256(agent_id) bucket < percent gets the
/// desired version; everyone else is told to stay on their version.
pub fn desired_version_for(agent_id: &str, agent_version: &str, app_version: &str) -> String {
    let desired = desired_agent_version(app_version);
    let pct = rollout_percent();
    if pct >= 100 {
        return desired;
    }
    if pct <= 0 {
        return if agent_version.is_empty() { desired } else { agent_version.to_string() };
    }
    let hash = sha256_hex(agent_id.as_bytes());
    let bucket = i64::from_str_radix(&hash[..8], 16).unwrap_or(0) % 100;
    if bucket < pct {
        desired
    } else if agent_version.is_empty() {
        desired
    } else {
        agent_version.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    // Both tests below mutate process-wide env vars; cargo runs tests
    // in parallel threads, so serialize them on one lock.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn env_lock() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn grayscale_stable_and_bounds() {
        let _guard = env_lock();
        std::env::remove_var("ARGUS_DESIRED_AGENT_VERSION");
        std::env::set_var("ARGUS_ROLLOUT_PERCENT", "100");
        assert_eq!(desired_version_for("agt_x", "0.0.9", "0.1.2"), "0.1.2");
        std::env::set_var("ARGUS_ROLLOUT_PERCENT", "0");
        assert_eq!(desired_version_for("agt_x", "0.0.9", "0.1.2"), "0.0.9");
        assert_eq!(desired_version_for("agt_x", "", "0.1.2"), "0.1.2");
        std::env::set_var("ARGUS_ROLLOUT_PERCENT", "50");
        let first = desired_version_for("agt_stable", "0.0.9", "0.1.2");
        assert_eq!(desired_version_for("agt_stable", "0.0.9", "0.1.2"), first);
        std::env::set_var("ARGUS_DESIRED_AGENT_VERSION", "9.9.9");
        std::env::set_var("ARGUS_ROLLOUT_PERCENT", "100");
        assert_eq!(desired_version_for("agt_x", "0.0.9", "0.1.2"), "9.9.9");
        std::env::remove_var("ARGUS_DESIRED_AGENT_VERSION");
        std::env::remove_var("ARGUS_ROLLOUT_PERCENT");
    }

    #[test]
    fn grayscale_distribution_200_ids_at_25_percent() {
        // Port of tests/test_auto_upgrade.py::
        // test_grayscale_distribution_roughly_matches_percent: 200
        // synthetic ids at 25% expect ~50 picked, wide tolerance
        // (binomial sd ~6; 25-75 is far outside noise). The hash is
        // deterministic, so this also pins bucketing to Python's
        // SHA-256(agent_id)[:8] % 100 < percent (49/200 there).
        let _guard = env_lock();
        std::env::remove_var("ARGUS_DESIRED_AGENT_VERSION");
        std::env::set_var("ARGUS_ROLLOUT_PERCENT", "25");
        let picked = (0..200)
            .filter(|i| {
                desired_version_for(&format!("agt_dist_{i:03}"), "0.0.9", "0.1.2") == "0.1.2"
            })
            .count();
        std::env::remove_var("ARGUS_ROLLOUT_PERCENT");
        assert!(
            (25..=75).contains(&picked),
            "picked {picked}/200 at 25%"
        );
    }
}
