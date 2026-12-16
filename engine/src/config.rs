//! Configuration, read from environment variables (a `.env` file is loaded first if present).

use serde::Deserialize;

#[derive(Clone, Deserialize)]
pub struct Config {
    /// PostgreSQL connection string.
    pub database_url: String,
    /// Address the public HTTP API listens on.
    #[serde(default = "default_http_addr")]
    pub engine_http_addr: String,
    #[serde(default = "default_db_max_connections")]
    pub db_max_connections: u32,
    /// A request that takes longer than this is answered with 504.
    #[serde(default = "default_request_timeout_ms")]
    pub request_timeout_ms: u64,
    /// `json` (default) or `pretty`.
    #[serde(default = "default_log_format")]
    pub log_format: String,
    /// RabbitMQ connection string for the Engine account. Required by `serve`.
    #[serde(default)]
    pub engine_amqp_url: Option<String>,
    /// How often the outbox relay looks for pending messages when it is idle.
    #[serde(default = "default_outbox_poll_ms")]
    pub outbox_poll_ms: u64,
    #[serde(default = "default_outbox_batch")]
    pub outbox_batch: i64,
    /// How many unacknowledged events RabbitMQ may hand the Engine at once.
    #[serde(default = "default_event_prefetch")]
    pub event_prefetch: u16,
    #[serde(default = "default_scheduler_interval_ms")]
    pub retry_scheduler_interval_ms: u64,
    #[serde(default = "default_reaper_interval_ms")]
    pub reaper_interval_ms: u64,
    /// How often the polling scheduler looks for shipments whose next lookup is due.
    #[serde(default = "default_poll_scheduler_interval_ms")]
    pub poll_scheduler_interval_ms: u64,
    /// How often archiving and retention run.
    #[serde(default = "default_maintenance_interval_ms")]
    pub maintenance_interval_ms: u64,
    /// Days between archiving a shipment and deleting its events and raw responses. 0 = never.
    #[serde(default = "default_retention_days")]
    pub retention_days: i32,
    /// Days a sent outbox message is kept. 0 = forever.
    #[serde(default = "default_outbox_retention_days")]
    pub outbox_retention_days: i32,
    /// Days an inbox (dedupe) row is kept. 0 = forever.
    #[serde(default = "default_inbox_retention_days")]
    pub inbox_retention_days: i32,
    /// Days a run's telemetry (events and summary) is kept after the run ended; its index line
    /// is kept for good. 0 = forever.
    #[serde(default = "default_telemetry_retention_days")]
    pub telemetry_retention_days: i32,
    /// How many times a job is retried after its message was dead-lettered.
    #[serde(default = "default_max_dead_letter_retries")]
    pub max_dead_letter_retries: i32,
    /// Prefix of every exchange and queue name. Empty in normal operation; the end-to-end
    /// tests set it so that they never touch the real queues.
    #[serde(default)]
    pub engine_topology_prefix: String,
    /// Address of the internal API that workers use to resolve credentials. It must not be
    /// reachable from outside the deployment. Not started when unset.
    #[serde(default)]
    pub engine_internal_addr: Option<String>,
    /// Token of the AI repair service for its two internal endpoints (at least 32
    /// characters). A secret. Unset: those endpoints refuse everybody.
    #[serde(default)]
    pub engine_repair_token: Option<String>,
    /// Master key for stored credentials: 64 hexadecimal characters. A secret.
    #[serde(default)]
    pub credential_master_key: Option<String>,
    /// The master key before that one, while the key is being changed (DAF Phase 18): what it
    /// encrypted is still read, and moved to the new key. Its version is the one before
    /// `credential_key_version`. A secret. Unset: the key is not being changed.
    #[serde(default)]
    pub credential_master_key_previous: Option<String>,
    /// The platform's webhook: told when a challenge on the platform's own login waits
    /// (Review_1 part 2). An https address with a public host name. Unset: none.
    #[serde(default)]
    pub engine_webhook_url: Option<String>,
    /// Secret the platform's webhook calls are signed with (at least 32 characters). A secret.
    #[serde(default)]
    pub engine_webhook_secret: Option<String>,
    /// The Engine's public https address (a public host name), for the link in webhook calls:
    /// `{url}/v1/interventions/{id}`, where the challenge is read and answered through the
    /// API. Unset: the link is null.
    #[serde(default)]
    pub engine_public_url: Option<String>,
    /// Version number of the master key above; stored with every credential it encrypts.
    #[serde(default = "default_credential_key_version")]
    pub credential_key_version: i32,
    /// Whether the test providers (dummy, demosite) are offered. Off unless set (bug fixes
    /// 6d): a production that forgot the setting would offer couriers anyone can fake.
    #[serde(default = "default_enable_dummy_provider")]
    pub enable_dummy_provider: bool,
    /// Requests a minute one API key may make (bug fixes 7b); 0: no limit.
    #[serde(default = "default_api_rate_limit_per_minute")]
    pub api_rate_limit_per_minute: u32,
    /// Requests a minute one address may make whose key is missing or refused; 0: no limit.
    #[serde(default = "default_api_refused_limit_per_minute")]
    pub api_refused_limit_per_minute: u32,
    /// Repairs handed to the AI repair service in 24 hours (bug fixes 8c); 0: no limit. Each
    /// is a run of the AI model, paid for or rate limited. New couriers are not counted (the
    /// owner's decision: no daily limit on starting them); the token caps bound them.
    #[serde(default = "default_ai_tasks_per_day")]
    pub ai_tasks_per_day: u32,
    /// Tokens all AI tasks may use in 24 hours (Review_1 part 3b); 0: no cap. Beyond it, tasks
    /// wait and a person is told.
    #[serde(default = "default_ai_tokens_per_day")]
    pub ai_tokens_per_day: u32,
    /// Tokens the AI may use in 24 hours for one organization's tasks (building a courier it
    /// added); 0: no cap.
    #[serde(default = "default_ai_tokens_per_organization_per_day")]
    pub ai_tokens_per_organization_per_day: u32,
    /// Days after which a courier found to have no online tracking is looked at again, while
    /// somebody waits on it (Phase 7.1). 30 to 365; the Engine refuses to start otherwise.
    #[serde(default = "default_no_tracking_recheck_days")]
    pub engine_no_tracking_recheck_days: i32,
    /// The directory of the general tasks this system offers (`tasks/`, DAF Phase 13), read
    /// when the Engine starts. Unset: `tasks` here or one directory up, where there is one.
    #[serde(default)]
    pub engine_tasks_dir: Option<String>,
    /// The folder results are delivered to (DAF Phase 15). Unset: none is offered.
    #[serde(default)]
    pub engine_delivery_dir: Option<String>,
    /// The mail server results are e-mailed through. Unset: no e-mail is offered.
    #[serde(default)]
    pub engine_smtp_host: Option<String>,
    /// 465 for `tls`, 587 for `starttls`, unless given. Text: Compose passes an unset one empty.
    #[serde(default)]
    pub engine_smtp_port: Option<String>,
    /// `tls` (the default), `starttls`, or `none` for a server on this machine only.
    #[serde(default)]
    pub engine_smtp_security: Option<String>,
    #[serde(default)]
    pub engine_smtp_username: Option<String>,
    /// A secret.
    #[serde(default)]
    pub engine_smtp_password: Option<String>,
    /// The address results come from.
    #[serde(default)]
    pub engine_smtp_from: Option<String>,
    /// Days the files of runs are kept (DAF Phase 15). 0 = as long as their run.
    #[serde(default = "default_file_retention_days")]
    pub file_retention_days: i32,
}

fn default_file_retention_days() -> i32 {
    30
}

fn default_no_tracking_recheck_days() -> i32 {
    60
}

impl Config {
    /// The re-check wait for couriers with no online tracking, checked: a typo (6, 6000) must
    /// not re-run the AI every few days nor never again.
    pub fn no_tracking_recheck_days(&self) -> Result<i32, String> {
        let days = self.engine_no_tracking_recheck_days;
        if (30..=365).contains(&days) {
            Ok(days)
        } else {
            Err(format!(
                "ENGINE_NO_TRACKING_RECHECK_DAYS is {days}; give 30 to 365 (days)"
            ))
        }
    }

    /// The day's limits on the AI's work.
    pub fn ai_limits(&self) -> crate::services::spend::Limits {
        crate::services::spend::Limits {
            tasks_per_day: self.ai_tasks_per_day,
            tokens_per_day: i64::from(self.ai_tokens_per_day),
            tokens_per_organization_per_day: i64::from(self.ai_tokens_per_organization_per_day),
        }
    }
}

/// One AI build or repair takes up to about two million tokens (40 steps whose conversation
/// grows); these allow about ten a day, and two for one organization.
fn default_ai_tokens_per_day() -> u32 {
    20_000_000
}
fn default_ai_tokens_per_organization_per_day() -> u32 {
    5_000_000
}

fn default_ai_tasks_per_day() -> u32 {
    20
}

fn default_api_rate_limit_per_minute() -> u32 {
    120
}
fn default_api_refused_limit_per_minute() -> u32 {
    30
}

fn default_credential_key_version() -> i32 {
    1
}
fn default_enable_dummy_provider() -> bool {
    false
}

fn default_outbox_poll_ms() -> u64 {
    250
}
fn default_outbox_batch() -> i64 {
    50
}
fn default_event_prefetch() -> u16 {
    20
}
fn default_scheduler_interval_ms() -> u64 {
    500
}
fn default_reaper_interval_ms() -> u64 {
    1000
}
fn default_poll_scheduler_interval_ms() -> u64 {
    1000
}
fn default_maintenance_interval_ms() -> u64 {
    300_000
}
fn default_retention_days() -> i32 {
    180
}
fn default_outbox_retention_days() -> i32 {
    7
}
fn default_inbox_retention_days() -> i32 {
    30
}
fn default_telemetry_retention_days() -> i32 {
    400
}
fn default_max_dead_letter_retries() -> i32 {
    1
}

fn default_http_addr() -> String {
    "127.0.0.1:8080".to_string()
}
fn default_db_max_connections() -> u32 {
    10
}
fn default_request_timeout_ms() -> u64 {
    10_000
}
fn default_log_format() -> String {
    "json".to_string()
}

/// `Debug` is written by hand so that printing the configuration (in a log line, a panic
/// message or an error) can never reveal the database password.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("database_url", &"[redacted]")
            .field("engine_http_addr", &self.engine_http_addr)
            .field("db_max_connections", &self.db_max_connections)
            .field("request_timeout_ms", &self.request_timeout_ms)
            .field("log_format", &self.log_format)
            .field(
                "engine_amqp_url",
                &self.engine_amqp_url.as_ref().map(|_| "[redacted]"),
            )
            .field("outbox_poll_ms", &self.outbox_poll_ms)
            .field("outbox_batch", &self.outbox_batch)
            .field("event_prefetch", &self.event_prefetch)
            .field(
                "retry_scheduler_interval_ms",
                &self.retry_scheduler_interval_ms,
            )
            .field("reaper_interval_ms", &self.reaper_interval_ms)
            .field(
                "poll_scheduler_interval_ms",
                &self.poll_scheduler_interval_ms,
            )
            .field("maintenance_interval_ms", &self.maintenance_interval_ms)
            .field("retention_days", &self.retention_days)
            .field("outbox_retention_days", &self.outbox_retention_days)
            .field("inbox_retention_days", &self.inbox_retention_days)
            .field("telemetry_retention_days", &self.telemetry_retention_days)
            .field("max_dead_letter_retries", &self.max_dead_letter_retries)
            .field("engine_topology_prefix", &self.engine_topology_prefix)
            .field("engine_internal_addr", &self.engine_internal_addr)
            .field(
                "engine_repair_token",
                &self.engine_repair_token.as_ref().map(|_| "[redacted]"),
            )
            .field(
                "credential_master_key",
                &self.credential_master_key.as_ref().map(|_| "[redacted]"),
            )
            .field(
                "credential_master_key_previous",
                &self
                    .credential_master_key_previous
                    .as_ref()
                    .map(|_| "[redacted]"),
            )
            .field("engine_webhook_url", &self.engine_webhook_url)
            .field(
                "engine_webhook_secret",
                &self.engine_webhook_secret.as_ref().map(|_| "[redacted]"),
            )
            .field("engine_public_url", &self.engine_public_url)
            .field("credential_key_version", &self.credential_key_version)
            .field("enable_dummy_provider", &self.enable_dummy_provider)
            .field("api_rate_limit_per_minute", &self.api_rate_limit_per_minute)
            .field(
                "api_refused_limit_per_minute",
                &self.api_refused_limit_per_minute,
            )
            .field("ai_tasks_per_day", &self.ai_tasks_per_day)
            .field("ai_tokens_per_day", &self.ai_tokens_per_day)
            .field(
                "ai_tokens_per_organization_per_day",
                &self.ai_tokens_per_organization_per_day,
            )
            .field(
                "engine_no_tracking_recheck_days",
                &self.engine_no_tracking_recheck_days,
            )
            .field("engine_delivery_dir", &self.engine_delivery_dir)
            .field("engine_smtp_host", &self.engine_smtp_host)
            .field(
                "engine_smtp_password",
                &self.engine_smtp_password.as_ref().map(|_| "[redacted]"),
            )
            .field("file_retention_days", &self.file_retention_days)
            .finish()
    }
}

impl Config {
    pub fn retention(&self) -> crate::services::retention::RetentionSettings {
        crate::services::retention::RetentionSettings {
            retention_days: self.retention_days,
            outbox_retention_days: self.outbox_retention_days,
            inbox_retention_days: self.inbox_retention_days,
            telemetry_retention_days: self.telemetry_retention_days,
            file_retention_days: self.file_retention_days,
            batch: 500,
        }
    }

    /// Why the repair service's token cannot be used, if it cannot (bug fixes 4c3: a token
    /// too short refused every request of the service, without a word). Unset or empty: the
    /// service's endpoints are off, which is not a problem.
    pub fn repair_token_problem(&self) -> Option<&'static str> {
        self.engine_repair_token
            .as_deref()
            .map(str::trim)
            .is_some_and(|token| !token.is_empty() && token.len() < 32)
            .then_some(
                "ENGINE_REPAIR_TOKEN is shorter than 32 characters; set a longer one (or none, to turn the repair service's endpoints off)",
            )
    }

    /// The webhook settings, checked (Review_1 part 2). A URL without a secret, a short
    /// secret, a URL that is not a public https name, or a link base that is not a plain
    /// http(s) address is refused at start: a webhook that never works would fail silently.
    pub fn webhook_settings(&self) -> Result<crate::services::webhooks::DeliverySettings, String> {
        let set = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        let platform = match (
            set(&self.engine_webhook_url),
            set(&self.engine_webhook_secret),
        ) {
            (None, None) => None,
            (Some(url), Some(secret)) => {
                let url = crate::services::webhooks::check_url(&url)
                    .map_err(|problem| format!("ENGINE_WEBHOOK_URL: {problem}"))?;
                if secret.len() < 32 {
                    return Err("ENGINE_WEBHOOK_SECRET is shorter than 32 characters".into());
                }
                Some(crate::services::webhooks::PlatformWebhook { url, secret })
            }
            (Some(_), None) => {
                return Err("ENGINE_WEBHOOK_URL is set without ENGINE_WEBHOOK_SECRET".into());
            }
            (None, Some(_)) => {
                return Err("ENGINE_WEBHOOK_SECRET is set without ENGINE_WEBHOOK_URL".into());
            }
        };
        // Checked as a webhook address is (https, a public host name, no user): the link goes
        // to organizations, so it must never point at this machine or a private network.
        let public_url = match set(&self.engine_public_url) {
            None => None,
            Some(url) => {
                let parsed = crate::services::webhooks::check_url(&url)
                    .map_err(|problem| format!("ENGINE_PUBLIC_URL: {problem}"))?;
                if parsed.query().is_some() {
                    return Err("ENGINE_PUBLIC_URL: the address must not have a ?query".into());
                }
                Some(url.trim_end_matches('/').to_owned())
            }
        };
        Ok(crate::services::webhooks::DeliverySettings {
            platform,
            public_url,
        })
    }

    /// Where results can be delivered (DAF Phase 15), checked when the Engine starts: a mail
    /// server half set up, or one spoken to in the clear, is refused then.
    pub fn delivery_settings(&self) -> Result<crate::services::deliveries::Settings, String> {
        use crate::services::mail::{MailSettings, Security, check_address};
        let set = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        let folder = set(&self.engine_delivery_dir).map(std::path::PathBuf::from);
        if folder.as_ref().is_some_and(|f| !f.is_absolute()) {
            return Err("ENGINE_DELIVERY_DIR: give the whole path, from /".into());
        }
        let mail = match set(&self.engine_smtp_host) {
            None => None,
            Some(host) => {
                let local = matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1");
                let security = match set(&self.engine_smtp_security).as_deref() {
                    None | Some("tls") => Security::Tls,
                    Some("starttls") => Security::StartTls,
                    Some("none") if local => Security::None,
                    Some("none") => {
                        return Err(
                            "ENGINE_SMTP_SECURITY=none is for a mail server on this machine only"
                                .into(),
                        );
                    }
                    Some(_) => return Err("ENGINE_SMTP_SECURITY: tls, starttls or none".into()),
                };
                let port = match (set(&self.engine_smtp_port), security) {
                    (Some(port), _) => port
                        .parse()
                        .ok()
                        .filter(|p| *p > 0)
                        .ok_or("ENGINE_SMTP_PORT: a port number")?,
                    (None, Security::Tls) => 465,
                    (None, Security::StartTls) => 587,
                    (None, Security::None) => 25,
                };
                let login = match (
                    set(&self.engine_smtp_username),
                    set(&self.engine_smtp_password),
                ) {
                    (None, None) => None,
                    (Some(user), Some(password)) => Some((user, password)),
                    _ => {
                        return Err(
                            "ENGINE_SMTP_USERNAME and ENGINE_SMTP_PASSWORD are set together".into(),
                        );
                    }
                };
                let from = set(&self.engine_smtp_from)
                    .ok_or("ENGINE_SMTP_FROM: the address results come from is not set")?;
                Some(MailSettings {
                    host,
                    port,
                    security,
                    login,
                    from: check_address(&from)
                        .map_err(|problem| format!("ENGINE_SMTP_FROM: {problem}"))?,
                    tls: crate::services::webhooks::tls_config(),
                })
            }
        };
        Ok(crate::services::deliveries::Settings { folder, mail })
    }

    pub fn from_env() -> anyhow::Result<Self> {
        // Looks in the current directory and its parents; a missing file is not an error.
        let _ = dotenvy::dotenv();
        envy::from_env::<Config>().map_err(|e| anyhow::anyhow!("invalid configuration: {e}"))
    }

    /// Defaults suitable for tests; only the database comes from the caller.
    pub fn for_tests() -> Self {
        Config {
            database_url: String::new(),
            engine_http_addr: default_http_addr(),
            db_max_connections: default_db_max_connections(),
            request_timeout_ms: default_request_timeout_ms(),
            log_format: default_log_format(),
            engine_amqp_url: None,
            outbox_poll_ms: default_outbox_poll_ms(),
            outbox_batch: default_outbox_batch(),
            event_prefetch: default_event_prefetch(),
            retry_scheduler_interval_ms: default_scheduler_interval_ms(),
            reaper_interval_ms: default_reaper_interval_ms(),
            poll_scheduler_interval_ms: default_poll_scheduler_interval_ms(),
            maintenance_interval_ms: default_maintenance_interval_ms(),
            retention_days: default_retention_days(),
            outbox_retention_days: default_outbox_retention_days(),
            inbox_retention_days: default_inbox_retention_days(),
            telemetry_retention_days: default_telemetry_retention_days(),
            max_dead_letter_retries: default_max_dead_letter_retries(),
            engine_topology_prefix: String::new(),
            engine_internal_addr: None,
            engine_repair_token: None,
            credential_master_key: None,
            credential_master_key_previous: None,
            engine_webhook_url: None,
            engine_webhook_secret: None,
            engine_public_url: None,
            credential_key_version: default_credential_key_version(),
            // The tests use the test providers.
            enable_dummy_provider: true,
            // Tests make many requests at once; the limits have tests of their own.
            api_rate_limit_per_minute: 0,
            api_refused_limit_per_minute: 0,
            // The cap has tests of its own.
            ai_tasks_per_day: 0,
            ai_tokens_per_day: 0,
            ai_tokens_per_organization_per_day: 0,
            engine_no_tracking_recheck_days: default_no_tracking_recheck_days(),
            engine_tasks_dir: None,
            engine_delivery_dir: None,
            engine_smtp_host: None,
            engine_smtp_port: None,
            engine_smtp_security: None,
            engine_smtp_username: None,
            engine_smtp_password: None,
            engine_smtp_from: None,
            file_retention_days: default_file_retention_days(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_never_contains_database_credentials() {
        let mut config = Config::for_tests();
        config.database_url = "postgres://courier:s3cret-pass@db.internal:5432/courier".to_string();
        config.engine_amqp_url =
            Some("amqp://engine:s3cret-pass@mq.internal:5672/courier".to_string());
        config.credential_master_key = Some("ab".repeat(32));
        config.credential_master_key_previous = Some("cd".repeat(32));
        let printed = format!("{config:?} {config:#?}");
        assert!(!printed.contains("s3cret-pass"));
        assert!(!printed.contains("postgres://"));
        assert!(!printed.contains("amqp://"));
        assert!(!printed.contains("abab"));
        assert!(!printed.contains("cdcd"));
        assert!(printed.contains("[redacted]"));
        assert!(printed.contains("engine_http_addr"));
    }

    #[test]
    fn the_test_providers_are_off_unless_switched_on() {
        let read = |extra: &[(&str, &str)]| {
            let mut settings = vec![("DATABASE_URL".to_string(), "postgres://h/d".to_string())];
            settings.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
            envy::from_iter::<_, Config>(settings)
                .unwrap()
                .enable_dummy_provider
        };
        assert!(
            !read(&[]),
            "a production that forgot the setting offers no test courier"
        );
        assert!(!read(&[("ENABLE_DUMMY_PROVIDER", "false")]));
        assert!(read(&[("ENABLE_DUMMY_PROVIDER", "true")]));
    }

    #[test]
    fn the_api_is_limited_unless_switched_off() {
        let settings = vec![("DATABASE_URL".to_string(), "postgres://h/d".to_string())];
        let config = envy::from_iter::<_, Config>(settings).unwrap();
        assert_eq!(config.api_rate_limit_per_minute, 120);
        assert_eq!(config.api_refused_limit_per_minute, 30);
        assert_eq!(config.ai_tasks_per_day, 20);
        assert_eq!(config.no_tracking_recheck_days(), Ok(60));
        assert_eq!(config.ai_tokens_per_day, 20_000_000);
        assert_eq!(config.ai_tokens_per_organization_per_day, 5_000_000);
    }

    #[test]
    fn a_re_check_wait_outside_30_to_365_days_is_refused() {
        let read = |days: &str| {
            envy::from_iter::<_, Config>(vec![
                ("DATABASE_URL".to_string(), "postgres://h/d".to_string()),
                (
                    "ENGINE_NO_TRACKING_RECHECK_DAYS".to_string(),
                    days.to_string(),
                ),
            ])
            .unwrap()
            .no_tracking_recheck_days()
        };
        assert_eq!(read("30"), Ok(30));
        assert_eq!(read("365"), Ok(365));
        for days in ["29", "0", "-1", "366", "6000"] {
            assert!(read(days).is_err(), "{days}");
        }
    }

    #[test]
    fn a_repair_token_too_short_is_a_problem_and_none_is_not() {
        let mut config = Config::for_tests();
        for (token, problem) in [
            (None, false),
            (Some(""), false),
            (Some("   "), false),
            (Some("short"), true),
            (Some(" 0123456789012345678901234567890 "), true),
            (Some("01234567890123456789012345678901"), false),
            (Some(" 01234567890123456789012345678901\n"), false),
        ] {
            config.engine_repair_token = token.map(str::to_string);
            assert_eq!(
                config.repair_token_problem().is_some(),
                problem,
                "{token:?}"
            );
        }
    }
}
