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
    /// The platform's webhook: told when a challenge on the platform's own login waits
    /// (Review_1 part 2). An https address with a public host name. Unset: none.
    #[serde(default)]
    pub engine_webhook_url: Option<String>,
    /// Secret the platform's webhook calls are signed with (at least 32 characters). A secret.
    #[serde(default)]
    pub engine_webhook_secret: Option<String>,
    /// Where people answer challenges (the human interface), for the link in webhook calls:
    /// `{base}/interventions/{id}`. Unset: no link.
    #[serde(default)]
    pub engine_answer_link_base: Option<String>,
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
    /// Tasks (repairs and new couriers) handed to the AI repair service in 24 hours (bug
    /// fixes 8c); 0: no limit. Each is a run of the AI model, paid for or rate limited.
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
}

impl Config {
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
            .field("engine_webhook_url", &self.engine_webhook_url)
            .field(
                "engine_webhook_secret",
                &self.engine_webhook_secret.as_ref().map(|_| "[redacted]"),
            )
            .field("engine_answer_link_base", &self.engine_answer_link_base)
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
            .finish()
    }
}

impl Config {
    pub fn retention(&self) -> crate::services::retention::RetentionSettings {
        crate::services::retention::RetentionSettings {
            retention_days: self.retention_days,
            outbox_retention_days: self.outbox_retention_days,
            inbox_retention_days: self.inbox_retention_days,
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
        let answer_link_base = match set(&self.engine_answer_link_base) {
            None => None,
            Some(base) => {
                let parsed = reqwest::Url::parse(&base)
                    .map_err(|_| "ENGINE_ANSWER_LINK_BASE is not a valid address".to_string())?;
                if !matches!(parsed.scheme(), "http" | "https")
                    || parsed.query().is_some()
                    || parsed.fragment().is_some()
                    || !parsed.username().is_empty()
                    || base.len() > 200
                {
                    return Err(
                        "ENGINE_ANSWER_LINK_BASE must be a plain http(s) address, without query, user or #fragment"
                            .into(),
                    );
                }
                Some(base.trim_end_matches('/').to_owned())
            }
        };
        Ok(crate::services::webhooks::DeliverySettings {
            platform,
            answer_link_base,
        })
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
            max_dead_letter_retries: default_max_dead_letter_retries(),
            engine_topology_prefix: String::new(),
            engine_internal_addr: None,
            engine_repair_token: None,
            credential_master_key: None,
            engine_webhook_url: None,
            engine_webhook_secret: None,
            engine_answer_link_base: None,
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
        let printed = format!("{config:?} {config:#?}");
        assert!(!printed.contains("s3cret-pass"));
        assert!(!printed.contains("postgres://"));
        assert!(!printed.contains("amqp://"));
        assert!(!printed.contains("abab"));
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
        assert_eq!(config.ai_tokens_per_day, 20_000_000);
        assert_eq!(config.ai_tokens_per_organization_per_day, 5_000_000);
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
