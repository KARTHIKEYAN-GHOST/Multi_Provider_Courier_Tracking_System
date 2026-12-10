//! The environment a run executed in (DAF v3 13 record 11): the Engine's version and build, the
//! database schema and server, and the operating system. Its digest is stamped on every event
//! (the database reads it from the connection, see `db::connect`), so a failure can be put
//! beside the upgrade that came before it.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;

use super::registry::{canonical_line, is_name};

/// The version of the courier-tracking task (its stage graph and events). Phase 2 moves it into
/// the task's manifest.
pub const TASK_VERSION: &str = "1.0.0";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Environment {
    pub engine_version: String,
    pub git_commit: Option<String>,
    pub migration_version: i64,
    pub postgres_version: Option<String>,
    pub os_release: Option<String>,
}

fn name_or_none(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| is_name(v))
        .map(str::to_string)
}

impl Environment {
    /// Reads what can be known here. A value that cannot be read, or is not a plain name, is
    /// recorded as missing rather than guessed.
    pub async fn detect(conn: &mut PgConnection) -> Environment {
        let server: Option<String> = sqlx::query_scalar("SHOW server_version")
            .fetch_one(&mut *conn)
            .await
            .ok();
        let os = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok();
        Environment {
            engine_version: env!("CARGO_PKG_VERSION").to_string(),
            git_commit: name_or_none(option_env!("DAF_GIT_COMMIT")),
            migration_version: crate::db::MIGRATOR
                .iter()
                .map(|m| m.version)
                .max()
                .unwrap_or(0),
            // "17.12 (Debian 17.12-1.pgdg120+1)": the version number is the first word.
            postgres_version: name_or_none(
                server.as_deref().and_then(|s| s.split_whitespace().next()),
            ),
            os_release: name_or_none(os.as_deref()),
        }
    }

    /// The data of an `env.snapshot` event.
    pub fn snapshot(&self) -> Value {
        let or_missing = |value: &Option<String>, reason: &str| match value {
            Some(v) => json!(v),
            None => json!({"missing": reason}),
        };
        json!({
            "component": "engine",
            "engineVersion": self.engine_version,
            "gitCommit": or_missing(&self.git_commit, "not_supported_by_host"),
            "migrationVersion": self.migration_version,
            "postgresVersion": or_missing(&self.postgres_version, "collector_failed"),
            "osRelease": or_missing(&self.os_release, "collector_failed"),
        })
    }

    /// `sha256:<12 hex>` of the snapshot's canonical bytes.
    pub fn digest(&self) -> String {
        let hash = Sha256::digest(canonical_line(&self.snapshot()).as_bytes());
        format!("sha256:{}", &hex::encode(hash)[..12])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Environment {
        Environment {
            engine_version: "0.1.0".into(),
            git_commit: None,
            migration_version: 73,
            postgres_version: Some("17.12".into()),
            os_release: Some("7.0.0-44-generic".into()),
        }
    }

    #[test]
    fn the_digest_changes_with_any_part() {
        let base = sample();
        let digest = base.digest();
        assert!(super::super::registry::is_digest(&digest));
        assert_eq!(digest, sample().digest(), "deterministic");
        let mut upgraded = sample();
        upgraded.postgres_version = Some("17.13".into());
        assert_ne!(upgraded.digest(), digest);
        let mut other_os = sample();
        other_os.os_release = None;
        assert_ne!(other_os.digest(), digest);
    }

    #[test]
    fn values_that_are_not_plain_names_are_missing() {
        assert_eq!(
            name_or_none(Some("7.0.0-44-generic\n")),
            Some("7.0.0-44-generic".into())
        );
        assert_eq!(name_or_none(Some("has space")), None);
        assert_eq!(name_or_none(None), None);
    }
}
