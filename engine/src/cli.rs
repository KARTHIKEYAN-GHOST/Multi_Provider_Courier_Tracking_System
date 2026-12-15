//! Command-line interface: `serve`, `migrate` and `admin` commands.

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use sqlx::PgPool;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::text::shown;

use crate::{
    api,
    config::Config,
    db,
    messaging::{
        broker::{self, BrokerHealth, BrokerSettings},
        topology::Topology,
    },
    services::{
        api_keys,
        background::{run_maintenance_loop, run_poll_scheduler, run_reaper, run_retry_scheduler},
        close_attempt::RetryPolicy,
        credentials::{self, PgSecretStore},
        crypto::MasterKey,
        mappings, retention, secrets, worker_tokens,
    },
    state::AppState,
    telemetry,
};

#[derive(Parser)]
#[command(name = "courier-engine", version, about = "Courier tracking Engine")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the HTTP API (default)
    Serve,
    /// Apply database migrations
    Migrate,
    /// Manage organizations, users, API keys and the platform
    #[command(subcommand)]
    Admin(AdminCommand),
    /// Check a task manifest and print what is generated from it (no database needed)
    #[command(subcommand)]
    Task(TaskCommand),
}

#[derive(Subcommand)]
enum TaskCommand {
    /// Check task.json against every rule; exits non-zero with every fault (CONFIG_FAULT).
    /// Without --dir, the courier-tracking manifest built into this binary.
    Check {
        /// A task directory (task.json and the files it refers to); rule 6 is skipped for it
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        /// The agent runs as its own OS user (09 §11), for rule 13
        #[arg(long)]
        agent_separated: bool,
    },
    /// Print the generated transition table, as published in tasks/<task>/transitions.json
    Table {
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        #[arg(long)]
        agent_separated: bool,
    },
    /// Run the generated conformance cases this layer can run, list the rest
    Conformance {
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        #[arg(long)]
        agent_separated: bool,
    },
}

/// The manifest a `task` command works on.
fn task_manifest(
    dir: Option<&std::path::Path>,
    agent_separated: bool,
) -> anyhow::Result<crate::task::manifest::Manifest> {
    let loaded = match dir {
        None => crate::task::courier::load().cloned(),
        Some(dir) => crate::task::load::load_dir(dir, None, agent_separated).map(|(m, _)| m),
    };
    loaded.map_err(|fault| anyhow::anyhow!("{fault}"))
}

fn task_command(command: TaskCommand) -> anyhow::Result<()> {
    use crate::task::{conformance, graph};
    match command {
        TaskCommand::Check {
            dir,
            agent_separated,
        } => {
            let m = task_manifest(dir.as_deref(), agent_separated)?;
            println!("{} {}: valid", m.id, m.version);
        }
        TaskCommand::Table {
            dir,
            agent_separated,
        } => {
            let m = task_manifest(dir.as_deref(), agent_separated)?;
            print!("{}", graph::publish(&m, &graph::generate(&m)));
        }
        TaskCommand::Conformance {
            dir,
            agent_separated,
        } => {
            let m = task_manifest(dir.as_deref(), agent_separated)?;
            let suite = conformance::generate(&m);
            let failures = conformance::run(&m, &suite);
            for f in &failures {
                println!("FAIL {}: {}", f.case, f.detail);
            }
            for p in &suite.pending {
                println!("pending {} {}: runs in {}", p.kind, p.subject, p.runs_in);
            }
            println!(
                "{} tables, {} hold cases, {} budget checks: {} failures",
                suite.tables.len(),
                suite.hold.len(),
                suite.budget.len(),
                failures.len()
            );
            if !failures.is_empty() {
                bail!("{} conformance failures", failures.len());
            }
        }
    }
    Ok(())
}

#[derive(Subcommand)]
enum AdminCommand {
    /// Create an organization (prints its id; an existing one with that name is kept)
    CreateOrganization {
        #[arg(long)]
        name: String,
    },
    /// Create a user and print their first API key (shown once). Give either the
    /// organization the user belongs to, or --admin for an admin of the platform.
    #[command(group(clap::ArgGroup::new("membership").required(true).args(["organization", "admin"])))]
    CreateUser {
        #[arg(long)]
        email: String,
        /// The organization's name (create it first with create-organization)
        #[arg(long)]
        organization: Option<String>,
        /// An admin: answers every organization's one-time codes and CAPTCHAs
        #[arg(long)]
        admin: bool,
    },
    /// Change a user's role: --role admin, or --role org-user / org-admin with --organization
    /// (an org-admin may also add couriers)
    SetRole {
        #[arg(long)]
        email: String,
        #[arg(long, value_parser = ["admin", "org-user", "org-admin"])]
        role: String,
        #[arg(long, required_if_eq_any([("role", "org-user"), ("role", "org-admin")]))]
        organization: Option<String>,
    },
    /// List users with their role and organization
    ListUsers,
    /// Create an additional API key for an existing user (shown once)
    CreateApiKey {
        #[arg(long)]
        email: String,
        /// Optional label, for example "laptop" or "ci"
        #[arg(long)]
        name: Option<String>,
    },
    /// Revoke an API key by its prefix (the part between the first and second underscore)
    RevokeApiKey {
        #[arg(long)]
        prefix: String,
    },
    /// Print a new random master key for CREDENTIAL_MASTER_KEY
    GenerateMasterKey,
    /// Store a provider's credential, replacing the one in use. The secret is a JSON object
    /// such as {"api_key": "..."} read from standard input, so it never appears in the
    /// shell history or the process list.
    SetCredential {
        #[arg(long)]
        provider: String,
        /// A name for the operator, for example "production key 2026"
        #[arg(long, default_value = "default")]
        label: String,
        /// Store it as this organization's own login (its users' lookups use it). Without it,
        /// the platform's login, used by everyone who has none of their own.
        #[arg(long)]
        organization: Option<String>,
        /// When the login stops working (2027-01-31, or an RFC 3339 time): a warning is sent 7
        /// days before
        #[arg(long)]
        expires: Option<String>,
    },
    /// Revoke the provider's credential in use
    RevokeCredential {
        #[arg(long)]
        provider: String,
    },
    /// List stored credentials (never their secrets)
    ListCredentials,
    /// Whether everything encrypted can be read with the master key, and whether anything still
    /// needs the previous one; fails while either is so. Changes nothing, shows no value
    CheckSecrets,
    /// Create a token that lets a worker of one adapter resolve credentials (shown once)
    CreateWorkerToken {
        #[arg(long)]
        adapter: String,
        #[arg(long)]
        name: Option<String>,
    },
    /// Revoke a worker token by its prefix
    RevokeWorkerToken {
        #[arg(long)]
        prefix: String,
    },
    /// Add a courier that has no adapter yet: the AI builds the adapter by itself, and
    /// tracking requests for it wait until it is ready
    #[command(alias = "request-adapter")]
    AddProvider {
        /// Lowercase letters and digits; made from the name when left out
        #[arg(long)]
        code: Option<String>,
        /// The courier's name as shown to users
        #[arg(long)]
        name: String,
        /// Usually left out: the AI finds out whether the courier has an API or a website.
        /// api or scrape if you happen to know
        #[arg(long)]
        method: Option<String>,
        /// The courier's tracking page, website or API address, e.g. https://www.example.com.
        /// Left out: its site is searched for, and you approve it (admin approve-site)
        #[arg(long)]
        tracking_url: Option<String>,
        /// Further hosts it may contact, separated by commas
        #[arg(long, value_delimiter = ',')]
        hosts: Vec<String>,
        /// How it is tracked: parameters, what the answer looks like, a test number
        #[arg(long, default_value = "")]
        notes: String,
        /// Its API or website needs a login (store it with --login-file or set-credential)
        #[arg(long)]
        needs_login: bool,
        /// A JSON file with the login, e.g. {"email": "...", "password": "..."}; stored
        /// encrypted as the platform's login
        #[arg(long)]
        login_file: Option<std::path::PathBuf>,
        /// A file with an example answer of the courier (JSON or HTML), if you have one
        #[arg(long)]
        sample_file: Option<std::path::PathBuf>,
    },
    /// List couriers whose site is searched for or waits for your approval (Phase 1)
    ListDiscoveries,
    /// Approve the site found for a courier (or give its address yourself): it becomes the
    /// courier's tracking address and only host, and its adapter is built
    ApproveSite {
        #[arg(long)]
        code: String,
        /// Your own address for the courier instead of the one found
        #[arg(long)]
        tracking_url: Option<String>,
    },
    /// Confirm the site a courier is reached at (its adder's address, or one approved by
    /// itself) as your own approval: the secrets requesters gave for it are released (Phase 3)
    ConfirmSite {
        #[arg(long)]
        code: String,
    },
    /// Reject the site found for a courier: its host is never proposed again and the search
    /// starts over (after three rejections the courier is marked failed)
    RejectSite {
        #[arg(long)]
        code: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Start building the adapter of a courier marked failed again (three more tries), or
    /// check a courier with no online tracking again now
    RetryProvider {
        #[arg(long)]
        code: String,
    },
    /// Retire a courier that closed its tracking: switched off, its requests ended (they name
    /// the successor), its shipments archived
    RetireProvider {
        #[arg(long)]
        code: String,
        /// The courier that took over its parcels
        #[arg(long)]
        successor: Option<String>,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Disable a user who left: their keys stop working at once; their requests move to a
    /// colleague of the same organization (--transfer-to) or end
    DisableUser {
        #[arg(long)]
        email: String,
        #[arg(long)]
        transfer_to: Option<String>,
    },
    /// List API keys (prefix, user, organization, dates; never the key)
    ListApiKeys {
        #[arg(long)]
        email: Option<String>,
        #[arg(long)]
        org: Option<String>,
    },
    /// Disable an organization: its keys, requests, logins and webhook end
    DisableOrganization {
        #[arg(long)]
        name: String,
    },
    /// Enable a disabled organization again (its status only: keys are issued anew)
    EnableOrganization {
        #[arg(long)]
        name: String,
    },
    /// Mark a courier as having no online tracking: its users are told so, nothing is built,
    /// and it is checked again after ENGINE_NO_TRACKING_RECHECK_DAYS while somebody waits
    NoTracking {
        #[arg(long)]
        code: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// List couriers with their status (building, live, failed)
    ListProviders,
    /// Ask for a repair of an adapter now, from its stored unreadable answers
    RequestRepair {
        #[arg(long)]
        adapter: String,
    },
    /// List the most recent AI repair tasks
    ListRepairs,
    /// End an AI repair task by hand: one that is waiting, running, or whose pull request
    /// nobody will review. Its courier is no longer held for it.
    FailRepair {
        /// The task's id, as `list-repairs` shows it
        #[arg(long)]
        id: uuid::Uuid,
        /// Why, kept with the task
        #[arg(long)]
        reason: String,
    },
    /// List the newest alerts (bug fixes 9b), optionally of one kind
    ListAlerts {
        #[arg(long)]
        kind: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
    /// List the raw-status mappings (optionally of one provider)
    ListStatusMappings {
        #[arg(long)]
        provider: Option<String>,
    },
    /// List provider wordings that events carry but no mapping covers, most frequent first
    ListUnmappedStatuses {
        #[arg(long)]
        provider: Option<String>,
    },
    /// Map a provider wording to a normalized status and apply it to the stored events
    SetStatusMapping {
        #[arg(long)]
        provider: String,
        /// The provider's wording, exactly as stored (case-sensitive)
        #[arg(long)]
        raw_status: String,
        /// CREATED, PICKED_UP, IN_TRANSIT, OUT_FOR_DELIVERY, DELIVERED, RETURNED, EXCEPTION or UNKNOWN
        #[arg(long)]
        status: String,
    },
    /// List the statuses the AI proposes for unmapped wordings, waiting for an admin
    ListMappingProposals {
        /// proposed (default), accepted, rejected or unsure
        #[arg(long, default_value = "proposed")]
        status: String,
    },
    /// Accept an AI proposal: the wording is mapped and the stored events follow
    AcceptMappingProposal {
        /// The proposal's id, as list-mapping-proposals shows it
        id: uuid::Uuid,
    },
    /// Reject an AI proposal: the AI does not propose that wording again
    RejectMappingProposal { id: uuid::Uuid },
    /// Remove a mapping; stored events with that wording become UNKNOWN again
    RemoveStatusMapping {
        #[arg(long)]
        provider: String,
        #[arg(long)]
        raw_status: String,
    },
    /// Set how a provider's shipments are re-polled. --interval-ms 0 switches polling off.
    SetPollPolicy {
        #[arg(long)]
        provider: String,
        /// Time until the next lookup, in milliseconds
        #[arg(long)]
        interval_ms: i32,
        /// Upper limit of the interval while nothing changes (default: same as --interval-ms)
        #[arg(long)]
        max_interval_ms: Option<i32>,
        /// Stop polling a shipment that showed nothing new for this many days
        #[arg(long)]
        give_up_days: Option<i32>,
    },
    /// Run archiving and retention once, now, and print what was done
    RunMaintenance,
    /// Run telemetry: check it, summarize ended runs, export it, ask a preset question
    #[command(subcommand)]
    Telemetry(TelemetryCommand),
}

#[derive(Subcommand)]
enum TelemetryCommand {
    /// Check every event, summary and index line; exits non-zero when anything is corrupt
    Verify,
    /// Summarize every run that ended over 30 s ago and has no summary yet (what the monitor does every 5 s)
    Summarize,
    /// Write events, summaries and index into a new (or empty) directory, owner-only
    Export {
        #[arg(long)]
        dir: std::path::PathBuf,
    },
    /// A bounded, read-only question (at most 50 rows, 64 KiB)
    #[command(subcommand)]
    Query(QueryCommand),
}

#[derive(Subcommand)]
enum QueryCommand {
    /// One run's summary
    Run {
        #[arg(long)]
        run: uuid::Uuid,
    },
    /// Earlier exceptions with this fingerprint, or this code (and stage)
    Similar {
        #[arg(long)]
        fingerprint: Option<String>,
        #[arg(long)]
        code: Option<String>,
        #[arg(long)]
        stage: Option<String>,
        #[arg(long, default_value_t = 60)]
        days: u32,
    },
    /// The latest run in which this stage ended well
    LastGood {
        #[arg(long)]
        stage: String,
    },
    /// Durations of a stage over its last good endings, per script version
    Baseline {
        #[arg(long)]
        stage: String,
        #[arg(long, default_value_t = 30)]
        last: u32,
    },
    /// Two runs side by side
    Diff {
        #[arg(long)]
        run: uuid::Uuid,
        #[arg(long)]
        against: uuid::Uuid,
    },
    /// Two runs' script, task and environment versions
    EnvDiff {
        #[arg(long)]
        run: uuid::Uuid,
        #[arg(long)]
        against: uuid::Uuid,
    },
    /// The fix brief of a handoff
    Brief {
        #[arg(long)]
        handoff: String,
    },
    /// The network journal lines of one step of a run
    Net {
        #[arg(long)]
        run: uuid::Uuid,
        #[arg(long)]
        step: String,
    },
    /// One endpoint and its recent runs
    Endpoint {
        #[arg(long)]
        id: String,
        #[arg(long, default_value_t = 30)]
        history: u32,
    },
    /// A path inventory entry
    Path {
        #[arg(long)]
        id: String,
    },
    /// Past repairs of a stage, their root causes and recurrence
    Repairs {
        #[arg(long)]
        stage: String,
    },
}

impl From<QueryCommand> for crate::observe::query::Preset {
    fn from(command: QueryCommand) -> Self {
        use crate::observe::query::Preset;
        match command {
            QueryCommand::Run { run } => Preset::Run { run },
            QueryCommand::Similar {
                fingerprint,
                code,
                stage,
                days,
            } => Preset::Similar {
                fingerprint,
                code,
                stage,
                days,
            },
            QueryCommand::LastGood { stage } => Preset::LastGood { stage },
            QueryCommand::Baseline { stage, last } => Preset::Baseline { stage, last },
            QueryCommand::Diff { run, against } => Preset::Diff { run, against },
            QueryCommand::EnvDiff { run, against } => Preset::EnvDiff { run, against },
            QueryCommand::Brief { handoff } => Preset::Brief { handoff },
            QueryCommand::Net { run, step } => Preset::Net { run, step },
            QueryCommand::Endpoint { id, history } => Preset::Endpoint { id, history },
            QueryCommand::Path { id } => Preset::Path { id },
            QueryCommand::Repairs { stage } => Preset::Repairs { stage },
        }
    }
}

/// The credential store, if a master key is configured.
fn secret_store(config: &Config) -> anyhow::Result<Option<PgSecretStore>> {
    let Some(hex_key) = config
        .credential_master_key
        .as_deref()
        .filter(|k| !k.is_empty())
    else {
        return Ok(None);
    };
    let master = MasterKey::from_hex(hex_key, config.credential_key_version)
        .context("CREDENTIAL_MASTER_KEY is not usable")?;
    // While the key is being changed (DAF Phase 18): what the old one encrypted is still read.
    let master = match config
        .credential_master_key_previous
        .as_deref()
        .filter(|k| !k.is_empty())
    {
        Some(previous) => master
            .with_previous(previous)
            .context("CREDENTIAL_MASTER_KEY_PREVIOUS is not usable")?,
        None => master,
    };
    Ok(Some(PgSecretStore::new(master)))
}

pub async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if let Some(Command::Admin(AdminCommand::GenerateMasterKey)) = &cli.command {
        // Needs neither configuration nor a database.
        println!("{}", MasterKey::generate_hex());
        return Ok(());
    }
    let cli = match cli.command {
        // Needs neither configuration nor a database.
        Some(Command::Task(command)) => return task_command(command),
        command => Cli { command },
    };
    let config = Config::from_env()?;
    telemetry::init(&config.log_format);
    // Checked for every command: `admin retry-provider` and `serve` both schedule re-checks.
    crate::services::onboarding::set_recheck_days(
        config
            .no_tracking_recheck_days()
            .map_err(anyhow::Error::msg)?,
    );

    let pool = db::connect(&config.database_url, config.db_max_connections)
        .await
        .context("cannot connect to PostgreSQL")?;

    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => serve(pool, config).await,
        Command::Migrate => {
            db::MIGRATOR
                .run(&pool)
                .await
                .map_err(explain_migration_error)?;
            println!("migrations applied");
            Ok(())
        }
        Command::Admin(command) => admin(&pool, &config, command).await,
        Command::Task(_) => unreachable!("handled before the configuration is read"),
    }
}

/// Runs the HTTP API together with the background work: the broker session (outbox relay,
/// event consumer, dead-letter consumer), the retry scheduler and the reaper.
async fn serve(pool: PgPool, config: Config) -> anyhow::Result<()> {
    // The task manifest built into this binary passes every rule, or nothing runs
    // (09 §2: a manifest that fails validation is a CONFIG_FAULT).
    let task = crate::task::courier::load().map_err(|fault| anyhow::anyhow!("{fault}"))?;
    tracing::info!(task = %task.id, version = %task.version, "task manifest checked");
    // A token too short refused every request of the repair service, without a word (bug
    // fixes 4c3). Unset or empty: those endpoints are off, as before.
    if let Some(problem) = config.repair_token_problem() {
        bail!(problem);
    }
    let webhooks = config.webhook_settings().map_err(anyhow::Error::msg)?;
    let deliveries = config.delivery_settings().map_err(anyhow::Error::msg)?;
    let amqp_url = config
        .engine_amqp_url
        .clone()
        .context("ENGINE_AMQP_URL is not set; the Engine needs RabbitMQ to dispatch jobs")?;
    let policy = RetryPolicy {
        max_dead_letter_retries: config.max_dead_letter_retries,
    };
    let settings = BrokerSettings {
        amqp_url,
        topology: Topology::load()
            .map_err(anyhow::Error::msg)?
            .with_prefix(&config.engine_topology_prefix),
        policy,
        event_prefetch: config.event_prefetch,
        outbox_batch: config.outbox_batch,
        outbox_poll: Duration::from_millis(config.outbox_poll_ms),
        parked_check: crate::messaging::broker::PARKED_CHECK_EVERY,
    };

    // Any task, not only the one built in (DAF Phase 13).
    offer_tasks(&pool, config.engine_tasks_dir.as_deref()).await?;

    let shutdown = CancellationToken::new();
    let health = BrokerHealth::default();
    let mut background = tokio::task::JoinSet::new();
    background.spawn(broker::run(
        settings,
        pool.clone(),
        health.clone(),
        shutdown.clone(),
    ));
    background.spawn(run_retry_scheduler(
        pool.clone(),
        Duration::from_millis(config.retry_scheduler_interval_ms),
        shutdown.clone(),
    ));
    background.spawn(run_reaper(
        pool.clone(),
        Duration::from_millis(config.reaper_interval_ms),
        policy,
        shutdown.clone(),
    ));
    background.spawn(run_poll_scheduler(
        pool.clone(),
        Duration::from_millis(config.poll_scheduler_interval_ms),
        shutdown.clone(),
    ));
    // Telemetry: this environment's snapshot, then the monitor that summarizes ended runs.
    match crate::observe::monitor::record_environment(&pool).await {
        Ok(digest) => tracing::info!(%digest, "environment recorded"),
        Err(error) => tracing::error!(%error, "the environment snapshot could not be recorded"),
    }
    background.spawn(crate::observe::monitor::run_monitor(
        pool.clone(),
        crate::observe::monitor::MONITOR_EVERY,
        shutdown.clone(),
    ));
    // DAF Phase 11 (13 §2): the nightly verify of everything stored.
    background.spawn(crate::observe::verify::run_nightly(
        pool.clone(),
        Duration::from_secs(3600),
        shutdown.clone(),
    ));
    // DAF Phase 5: holds that ran out, continued results not applied yet.
    background.spawn(crate::services::holds::run_sweeper(
        pool.clone(),
        Duration::from_secs(5),
        policy,
        shutdown.clone(),
    ));
    // DAF Phase 6: explorations nobody decided on in time (refused), budgets that ran out.
    background.spawn(crate::services::lifecycle::run_sweeper(
        pool.clone(),
        Duration::from_secs(60),
        shutdown.clone(),
    ));
    // DAF Phase 7 (M14): the passive miner (journals → endpoint catalogue; no traffic, no tokens).
    background.spawn(crate::services::transport::run_miner(
        pool.clone(),
        Duration::from_secs(30),
        shutdown.clone(),
    ));
    // DAF Phase 4: stopped lookups handed to the agent, followed up and escalated.
    background.spawn(crate::services::handoffs::run_monitor(
        pool.clone(),
        Duration::from_secs(5),
        shutdown.clone(),
    ));
    background.spawn(run_maintenance_loop(
        pool.clone(),
        Duration::from_millis(config.maintenance_interval_ms),
        config.retention(),
        shutdown.clone(),
    ));

    // ENABLE_DUMMY_PROVIDER decides whether the test providers are offered at all.
    let changed =
        db::providers::set_test_providers_enabled(&pool, config.enable_dummy_provider).await?;
    tracing::info!(
        enabled = config.enable_dummy_provider,
        changed,
        "test providers switched according to ENABLE_DUMMY_PROVIDER"
    );

    let addr = config.engine_http_addr.clone();
    let internal_addr = config
        .engine_internal_addr
        .clone()
        .filter(|a| !a.is_empty());
    let store = secret_store(&config)?;
    // DAF Phase 18: everything encrypted is opened once before anything needs it.
    let master = store.as_ref().map(|s| s.master().clone());
    if let Err(error) = secrets::care(&pool, master.as_ref()).await {
        tracing::error!(%error, "the stored secrets could not be checked");
    }
    background.spawn(secrets::run_loop(pool.clone(), master, shutdown.clone()));
    let mut state = AppState::new(pool, config.clone()).with_broker(health);
    if let Some(store) = store {
        state = state.with_secrets(store);
    }
    // "A challenge waits", to the organizations' webhooks and the platform's (Review_1 part 2).
    background.spawn(crate::services::webhooks::run_deliveries(
        state.pool.clone(),
        state.secrets.clone(),
        webhooks,
        shutdown.clone(),
    ));
    // DAF Phase 15: results delivered to the folder, by e-mail and to webhooks; runs at set times.
    tracing::info!(
        folder = deliveries.folder.is_some(),
        mail = deliveries.mail.is_some(),
        "result deliveries"
    );
    // Stopped at the signal itself: a result just being sent has the whole grace period.
    let no_more_sending = shutdown.child_token();
    background.spawn(crate::services::deliveries::run_loop(
        state.pool.clone(),
        state.secrets.clone(),
        deliveries.clone(),
        no_more_sending.clone(),
    ));
    background.spawn(crate::services::schedules::run_loop(
        state.pool.clone(),
        deliveries.clone(),
        shutdown.clone(),
    ));
    let state = state.with_deliveries(deliveries);

    // The internal API (credential resolve for workers) has its own listener, so it can be
    // kept off any network that users can reach.
    if let Some(internal_addr) = internal_addr {
        if state.secrets.is_none() {
            tracing::warn!(
                "ENGINE_INTERNAL_ADDR is set but CREDENTIAL_MASTER_KEY is not: credentials cannot be resolved"
            );
        }
        let listener = tokio::net::TcpListener::bind(&internal_addr)
            .await
            .with_context(|| format!("cannot listen on {internal_addr}"))?;
        tracing::info!(addr = %internal_addr, "internal API listening");
        let app = api::internal::router(state.clone());
        let stop = shutdown.clone();
        background.spawn(async move {
            if let Err(error) = axum::serve(listener, app)
                .with_graceful_shutdown(async move { stop.cancelled().await })
                .await
            {
                tracing::error!(%error, "internal API stopped with an error");
            }
        });
    }

    let app = api::router(state);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("cannot listen on {addr}"))?;
    tracing::info!(%addr, "engine listening");
    // With each connection's address, for the rate limit of refused keys (bug fixes 7b).
    let app = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            no_more_sending.cancel();
        })
        .await?;

    // The API has drained; now let each background task finish the message it is on.
    shutdown.cancel();
    while background.join_next().await.is_some() {}
    tracing::info!("engine stopped");
    Ok(())
}

/// Registers the general tasks of the tasks directory. A directory that was named must be
/// there; without one named and none found, what was registered before stays offered.
async fn offer_tasks(pool: &PgPool, named: Option<&str>) -> anyhow::Result<()> {
    let root = match named.map(str::trim).filter(|n| !n.is_empty()) {
        Some(named) => std::path::PathBuf::from(named),
        None => match ["tasks", "../tasks"]
            .iter()
            .map(std::path::PathBuf::from)
            .find(|p| p.is_dir())
        {
            Some(found) => found,
            None => {
                tracing::warn!(
                    "no tasks directory found (ENGINE_TASKS_DIR); the tasks stay as they were"
                );
                return Ok(());
            }
        },
    };
    let done = crate::services::tasks::register(pool, &root).await?;
    for (task, reason) in &done.refused {
        tracing::error!(%task, %reason, "a task cannot be offered");
    }
    tracing::info!(tasks = ?done.tasks, withdrawn = ?done.withdrawn, "tasks registered");
    Ok(())
}

/// Resolves on Ctrl-C or SIGTERM, letting in-flight requests finish.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

fn normalize_email(raw: &str) -> anyhow::Result<String> {
    let email = raw.trim().to_lowercase();
    let valid = email.len() <= 254
        && email.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty() && domain.contains('.') && !domain.contains('@')
        })
        && !email.chars().any(char::is_whitespace);
    if !valid {
        bail!("not a valid email address");
    }
    Ok(email)
}

/// An admin when no organization is named, otherwise a user of that existing organization.
async fn membership(
    pool: &PgPool,
    organization: Option<&str>,
) -> anyhow::Result<db::api_keys::Membership> {
    let Some(name) = organization else {
        return Ok(db::api_keys::Membership::Admin);
    };
    match db::api_keys::find_organization_id(pool, name.trim()).await? {
        Some(id) => Ok(db::api_keys::Membership::Organization(id)),
        None => bail!(
            "no organization named {name:?} (create it with: admin create-organization --name ...)"
        ),
    }
}

/// Admin commands print results to stdout. The API key is printed exactly once and is
/// never written to the log.
async fn admin(pool: &PgPool, config: &Config, command: AdminCommand) -> anyhow::Result<()> {
    match command {
        AdminCommand::CreateOrganization { name } => {
            let name = name.trim();
            if name.is_empty() || name.chars().count() > 200 {
                bail!("the name must have 1 to 200 characters");
            }
            if let Some(id) = db::api_keys::find_organization_id(pool, name).await? {
                println!("organization_id: {id}");
                println!("An organization with this name already exists; it was kept.");
            } else {
                let id = db::api_keys::create_organization(pool, name).await?;
                println!("organization_id: {id}");
            }
        }
        AdminCommand::CreateUser {
            email,
            organization,
            admin: _,
        } => {
            let email = normalize_email(&email)?;
            let membership = membership(pool, organization.as_deref()).await?;
            let user_id = match db::api_keys::create_user(pool, &email, membership).await {
                Ok(id) => id,
                Err(e) if db::is_unique_violation(&e) => {
                    bail!("a user with this email already exists")
                }
                Err(e) => return Err(e.into()),
            };
            let key = api_keys::issue(pool, user_id, Some("initial")).await?;
            println!("user_id: {user_id}");
            println!("api_key: {key}");
            println!("Store this key now. It cannot be shown again.");
        }
        AdminCommand::SetRole {
            email,
            role,
            organization,
        } => {
            let email = normalize_email(&email)?;
            let organization = if role == "admin" { None } else { organization };
            let membership = match membership(pool, organization.as_deref()).await? {
                db::api_keys::Membership::Organization(id) if role == "org-admin" => {
                    db::api_keys::Membership::OrganizationAdmin(id)
                }
                other => other,
            };
            if !db::api_keys::set_membership(pool, &email, membership).await? {
                bail!("no user with this email");
            }
            println!(
                "{email}: {role}{}",
                organization.map(|o| format!(" of {o}")).unwrap_or_default()
            );
        }
        AdminCommand::ListUsers => {
            let rows: Vec<(String, String, Option<String>, String)> = sqlx::query_as(
                "SELECT u.email, u.role::text, o.name, u.status::text
                 FROM users u LEFT JOIN organizations o ON o.id = u.organization_id
                 ORDER BY o.name NULLS FIRST, u.email",
            )
            .fetch_all(pool)
            .await?;
            for (email, role, organization, status) in rows {
                // Shown as data (bug fixes 6c): an escape sequence must not reach the terminal.
                let organization = shown(&organization.unwrap_or_else(|| "-".into()));
                let email = shown(&email);
                println!("{email:40} {role:9} {organization:30} {status}");
            }
        }
        AdminCommand::CreateApiKey { email, name } => {
            let email = normalize_email(&email)?;
            let Some(user_id) = db::api_keys::find_user_id_by_email(pool, &email).await? else {
                bail!("no user with this email");
            };
            let key = api_keys::issue(pool, user_id, name.as_deref()).await?;
            println!("api_key: {key}");
            println!("Store this key now. It cannot be shown again.");
        }
        AdminCommand::GenerateMasterKey => unreachable!("handled before the database is opened"),
        AdminCommand::SetCredential {
            provider,
            label,
            organization,
            expires,
        } => {
            let expires_at = match expires.as_deref() {
                None => None,
                Some(text) => {
                    // A date alone is its start (00:00 UTC).
                    let full = if text.len() == 10 {
                        format!("{text}T00:00:00Z")
                    } else {
                        text.to_string()
                    };
                    let at = crate::timestamp::Timestamp::parse_rfc3339(&full)
                        .map_err(|_| anyhow::anyhow!("--expires: a date such as 2027-01-31"))?;
                    credentials::check_expiry(at)
                        .map_err(|why| anyhow::anyhow!("--expires {why}"))?;
                    Some(at)
                }
            };
            let store = secret_store(config)?
                .context("CREDENTIAL_MASTER_KEY is not set; credentials cannot be stored")?;
            let mut input = String::new();
            std::io::Read::read_to_string(
                &mut std::io::Read::take(std::io::stdin(), 64 * 1024),
                &mut input,
            )
            .context("cannot read the secret from standard input")?;
            // A parse error is reported without the input, which may contain the secret.
            let secret: credentials::SecretFields =
                serde_json::from_str(input.trim()).map_err(|_| {
                    anyhow::anyhow!(
                        "standard input must be a JSON object, for example {{\"api_key\": \"...\"}}"
                    )
                })?;
            let organization = match organization {
                Some(name) => Some(
                    db::api_keys::find_organization_id(pool, name.trim())
                        .await?
                        .with_context(|| format!("no organization named {name:?}"))?,
                ),
                None => None,
            };
            let id = credentials::set_credential_for(
                pool,
                &store,
                &provider,
                &label,
                &secret,
                organization,
                credentials::Actor::admin_cli(),
            )
            .await?;
            if expires_at.is_some() {
                credentials::set_expiry(pool, id, expires_at).await?;
            }
            println!("credential_id: {id}");
            println!("The previous credential of this provider, if any, has been revoked.");
        }
        AdminCommand::RevokeCredential { provider } => {
            if !credentials::revoke_credential(pool, &provider).await? {
                bail!("this provider has no credential in use");
            }
            println!("revoked");
        }
        AdminCommand::ListCredentials => {
            for c in credentials::list_credentials(pool).await? {
                let state = match (c.revoked_at, c.refused_at) {
                    (Some(at), _) => format!("revoked {}", at.date()),
                    (None, _) if c.unreadable => {
                        "UNREADABLE with this master key (store it again, or put the key back)"
                            .to_string()
                    }
                    (None, Some(at)) => {
                        format!("REFUSED by the courier {} (store a new login)", at.minute())
                    }
                    (None, None) if c.held => {
                        "HELD (a requester's; released when the site is approved)".to_string()
                    }
                    (None, None) => "in use".to_string(),
                };
                println!(
                    "{}  {:<12} {:<24} key v{}  created {}  {}",
                    c.id,
                    c.provider_code,
                    shown(&c.label),
                    c.key_version,
                    c.created_at.date(),
                    state
                );
            }
        }
        AdminCommand::CheckSecrets => {
            let store = secret_store(config)?;
            let found = secrets::check(pool, store.as_ref().map(|s| s.master())).await?;
            for t in &found {
                println!(
                    "{:<40} {:>6} stored  {:>6} with the previous key  {:>6} unreadable",
                    t.kind, t.stored, t.previous_key, t.unreadable
                );
                for of in &t.unreadable_of {
                    println!("    unreadable: {}", shown(of));
                }
            }
            if found.iter().any(|t| t.unreadable > 0) {
                bail!(
                    "not everything can be read with the master key that is set: put the right key \
                     back, or store what is named above again (or take it back)"
                );
            }
            if found.iter().any(|t| t.previous_key > 0) {
                bail!(
                    "the previous master key is still needed (a running Engine moves the rest within the hour)"
                );
            }
            println!("everything can be read, and nothing needs a previous master key");
        }
        AdminCommand::CreateWorkerToken { adapter, name } => {
            let Some(token) = worker_tokens::issue(pool, &adapter, name.as_deref()).await? else {
                bail!("no adapter with this key");
            };
            println!("worker_token: {token}");
            println!("Store this token now. It cannot be shown again.");
        }
        AdminCommand::RevokeWorkerToken { prefix } => {
            if !worker_tokens::revoke_by_prefix(pool, &prefix).await? {
                bail!("no active worker token with this prefix");
            }
            println!("revoked");
        }
        AdminCommand::AddProvider {
            code,
            name,
            method,
            tracking_url,
            hosts,
            notes,
            needs_login,
            login_file,
            sample_file,
        } => {
            let read = |path: &std::path::Path, what: &str| {
                std::fs::read_to_string(path).map_err(|e| {
                    anyhow::anyhow!("cannot read the {what} file {}: {e}", path.display())
                })
            };
            let sample = sample_file
                .as_deref()
                .map(|p| read(p, "sample"))
                .transpose()?;
            let login = match login_file.as_deref() {
                Some(path) => {
                    // A parse error is reported without the content, which holds the secret.
                    Some(serde_json::from_str::<credentials::SecretFields>(&read(path, "login")?).map_err(
                        |_| anyhow::anyhow!("the login file must hold a JSON object, e.g. {{\"email\": \"...\", \"password\": \"...\"}}"),
                    )?)
                }
                None => None,
            };
            let store = secret_store(config)?;
            let added = crate::services::onboarding::add_courier(
                pool,
                store.as_ref(),
                crate::services::onboarding::Adder {
                    user_id: None,
                    organization_id: None,
                    is_admin: true,
                },
                crate::services::onboarding::NewCourier {
                    code,
                    name,
                    method,
                    tracking_url: tracking_url.unwrap_or_default(),
                    hosts,
                    notes,
                    needs_login,
                    login,
                    sample,
                    site_link: None,
                },
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            if added.discovery {
                println!(
                    "courier {} added (building); its site is searched for now. Approve it with: \
                     admin list-discoveries, then admin approve-site --code {}",
                    added.code, added.code
                );
            } else {
                println!(
                    "courier {} added (building); the AI repair service builds its adapter now",
                    added.code
                );
            }
            println!("Follow it with: admin list-providers, admin list-repairs");
        }
        AdminCommand::ListDiscoveries => {
            let pending = crate::services::discovery::pending(pool).await?;
            if pending.is_empty() {
                println!("no courier is searched for or waits for approval");
            }
            for d in pending {
                let state = d.discovery.as_deref().unwrap_or("in use");
                println!("{:16} {:9} {}", d.code, state, shown(&d.name));
                if d.confirm_needed {
                    // Requesters' secrets wait for a platform admin's word on the site.
                    println!(
                        "{:16} held secrets wait: admin {} --code {}",
                        "",
                        if d.discovery.as_deref() == Some("waiting") {
                            "approve-site"
                        } else {
                            "confirm-site"
                        },
                        d.code
                    );
                }
                if let Some(url) = &d.discovered_url {
                    println!("{:16} found:    {}", "", shown(url));
                }
                if let Some(evidence) = &d.evidence {
                    // Read from search results and the courier's own page: shown as data.
                    let text = serde_json::to_string(evidence).unwrap_or_default();
                    println!(
                        "{:16} checks:   {}",
                        "",
                        shown(&text).chars().take(600).collect::<String>()
                    );
                }
                if !d.rejected_hosts.is_empty() {
                    println!(
                        "{:16} rejected: {}",
                        "",
                        shown(&d.rejected_hosts.join(", "))
                    );
                }
            }
        }
        AdminCommand::ApproveSite { code, tracking_url } => {
            let own = tracking_url
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty());
            let store = secret_store(config)?;
            let approved = crate::services::discovery::approve(
                pool,
                store.as_ref(),
                &code,
                crate::services::discovery::Decider { user_id: None },
                own,
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            match &approved.domain {
                Some(domain) => println!(
                    "{code}: {} approved (domain {domain}); its adapter is built now",
                    approved.host
                ),
                None => println!(
                    "{code}: {} approved ({}); its adapter is built now",
                    approved.host,
                    crate::services::discovery::EXACT_HOST_ONLY
                ),
            }
        }
        AdminCommand::ConfirmSite { code } => {
            let released = crate::services::discovery::confirm(
                pool,
                &code,
                crate::services::discovery::Decider { user_id: None },
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{code}: site confirmed; {released} held secret(s) released");
        }
        AdminCommand::RejectSite { code, reason } => {
            let outcome = crate::services::discovery::reject(
                pool,
                &code,
                crate::services::discovery::Decider { user_id: None },
                reason.as_deref(),
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            match outcome {
                crate::services::discovery::Rejected::SearchingAgain => {
                    println!("{code}: rejected; the search starts again");
                }
                crate::services::discovery::Rejected::Failed => {
                    println!(
                        "{code}: rejected; {}",
                        crate::services::discovery::REJECTED_FAILURE
                    );
                }
                crate::services::discovery::Rejected::NextCandidate => {
                    println!("{code}: rejected; the next site the system found is built now");
                }
                crate::services::discovery::Rejected::SwitchedOff => {
                    println!(
                        "{code}: rejected; the courier had an adapter for it and is switched off"
                    );
                }
            }
        }
        AdminCommand::RetireProvider {
            code,
            successor,
            reason,
        } => {
            use crate::services::people::{self, Acting, Retired};
            match people::retire_provider(
                pool,
                Acting::command_line(),
                &code,
                successor.as_deref(),
                reason.as_deref(),
            )
            .await?
            {
                Retired::Done { requests_ended } => {
                    println!("{code}: retired; {requests_ended} active request(s) ended");
                }
                Retired::UnknownCourier => bail!("no courier with this code"),
                Retired::BadSuccessor => bail!("--successor: another courier's code, not retired"),
            }
        }
        AdminCommand::DisableUser { email, transfer_to } => {
            use crate::services::people::{self, Acting, Disabled};
            let user = people::user_by_email(pool, &email)
                .await?
                .with_context(|| format!("no user {email:?}"))?;
            let to = match transfer_to.as_deref() {
                None => None,
                Some(other) => Some(
                    people::user_by_email(pool, other)
                        .await?
                        .with_context(|| format!("no user {other:?}"))?,
                ),
            };
            match people::disable_user(pool, Acting::command_line(), user, to).await? {
                Disabled::Done {
                    keys_revoked,
                    requests_moved,
                    requests_cancelled,
                } => println!(
                    "{}: disabled; {keys_revoked} key(s) revoked, {requests_moved} request(s) moved, \
                     {requests_cancelled} ended",
                    shown(&email)
                ),
                Disabled::NotFound => bail!("no such user"),
                Disabled::BadTransfer => {
                    bail!("--transfer-to: another active user of the same organization")
                }
            }
        }
        AdminCommand::ListApiKeys { email, org } => {
            let keys = crate::services::people::list_api_keys(
                pool,
                None,
                email.as_deref(),
                org.as_deref(),
            )
            .await?;
            println!(
                "{:<14} {:<32} {:<20} {:<20} {:<20} revoked",
                "prefix", "user", "organization", "created", "last used"
            );
            for k in keys {
                println!(
                    "{:<14} {:<32} {:<20} {:<20} {:<20} {}",
                    k.prefix,
                    shown(&k.user_email),
                    shown(k.organization.as_deref().unwrap_or("-")),
                    k.created_at.minute(),
                    k.last_used_at
                        .map(|t| t.minute())
                        .unwrap_or_else(|| "-".into()),
                    k.revoked_at
                        .map(|t| t.minute())
                        .unwrap_or_else(|| "-".into()),
                );
            }
        }
        AdminCommand::DisableOrganization { name } => {
            match crate::services::people::disable_organization(pool, &name).await? {
                Some(done) => println!(
                    "{}: disabled; {} key(s) revoked, {} request(s) ended, {} login(s) revoked",
                    shown(&name),
                    done.keys_revoked,
                    done.requests_cancelled,
                    done.logins_revoked
                ),
                None => bail!("no organization named {name:?}"),
            }
        }
        AdminCommand::EnableOrganization { name } => {
            if !crate::services::people::enable_organization(pool, &name).await? {
                bail!("no organization named {name:?}");
            }
            println!(
                "{}: enabled (issue new API keys for its users)",
                shown(&name)
            );
        }
        AdminCommand::RetryProvider { code } => {
            use crate::services::onboarding::{self, Retried};
            let was: Option<String> =
                sqlx::query_scalar("SELECT status FROM providers WHERE code = $1")
                    .bind(&code)
                    .fetch_optional(pool)
                    .await?;
            match onboarding::retry_provider(pool, &code).await? {
                Retried::Started if was.as_deref() == Some("no_online_tracking") => {
                    println!("{code}: checking again whether it has online tracking");
                }
                Retried::Started => println!("{code}: building again"),
                Retried::NotFailed => {
                    bail!(
                        "there is no courier marked failed, or without online tracking, with this code"
                    )
                }
                Retried::MergedNotDeployed => {
                    bail!("{code}: {}", onboarding::MERGED_NOT_DEPLOYED)
                }
            }
        }
        AdminCommand::NoTracking { code, reason } => {
            use crate::services::onboarding::{self, AdminMarked};
            match onboarding::mark_no_tracking_by_admin(pool, &code, reason.as_deref(), None)
                .await?
            {
                AdminMarked::Marked => {
                    let recheck: Option<crate::timestamp::Timestamp> =
                        sqlx::query_scalar("SELECT recheck_at FROM providers WHERE code = $1")
                            .bind(&code)
                            .fetch_one(pool)
                            .await?;
                    println!(
                        "{code}: no online tracking (re-checked on {})",
                        recheck.map(|at| at.date()).unwrap_or_default()
                    );
                }
                AdminMarked::Unknown => bail!("there is no courier with this code"),
                AdminMarked::HasAdapter => {
                    bail!("{code} has an adapter (or is live): switch it off first")
                }
            }
        }
        AdminCommand::ListProviders => {
            #[derive(sqlx::FromRow)]
            struct Row {
                code: String,
                name: String,
                method: Option<String>,
                status: String,
                enabled: bool,
                failure: Option<String>,
                discovery: Option<String>,
            }
            let rows: Vec<Row> = sqlx::query_as(
                "SELECT code, name, tracking_method::text AS method, status, enabled,
                        build_failure AS failure, discovery
                   FROM providers ORDER BY code",
            )
            .fetch_all(pool)
            .await?;
            for r in rows {
                let mut flags = if r.enabled { "" } else { " disabled" }.to_string();
                if r.status == "building" {
                    match r.discovery.as_deref() {
                        Some("searching") => flags.push_str(" (its site is searched for)"),
                        Some("waiting") => {
                            flags.push_str(" (its site waits for approval: admin list-discoveries)")
                        }
                        _ => {}
                    }
                }
                // The method is unknown until the AI has built the adapter.
                let method = r.method.as_deref().unwrap_or("?");
                println!(
                    "{:16} {:9} {:7} {}{flags}",
                    r.code,
                    r.status,
                    method,
                    shown(&r.name)
                );
                if let Some(failure) = r.failure {
                    println!(
                        "{:16} failed: {}",
                        "",
                        shown(&failure).chars().take(300).collect::<String>()
                    );
                }
            }
        }
        AdminCommand::RequestRepair { adapter } => {
            let id = crate::services::repairs::request_repair(pool, &adapter)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("repair task {id} created for adapter {adapter}");
        }
        AdminCommand::ListRepairs => {
            for task in crate::services::repairs::list(pool, 50).await? {
                let status = task.shown_status();
                println!(
                    "{}  {}  {:<12} {:<14} {:<9} attempts={} {}",
                    task.created_at.minute(),
                    task.id,
                    task.kind,
                    task.adapter_key,
                    status,
                    task.attempts,
                    shown(
                        &task
                            .commit_sha
                            .or(task.failure_reason)
                            .or(task.summary)
                            .unwrap_or_default()
                    )
                );
            }
        }
        AdminCommand::FailRepair { id, reason } => {
            if reason.trim().is_empty() {
                bail!("say why with --reason");
            }
            use crate::services::repairs::{FailedByAdmin, fail_by_admin};
            match fail_by_admin(pool, id, reason.trim()).await? {
                FailedByAdmin::Failed { adapter_key, was } => {
                    println!("repair task {id} ({adapter_key}) was {was} and is failed now");
                    if was == "published" || was == "running" {
                        println!(
                            "a pull request of it (opened already, or by a service still working on it) is no longer followed: close it on GitHub rather than merge it"
                        );
                    }
                }
                FailedByAdmin::Unknown => bail!("no repair task {id}"),
                FailedByAdmin::Ended { status } => {
                    bail!("repair task {id} has ended already ({status}); nothing changed")
                }
            }
        }
        AdminCommand::ListStatusMappings { provider } => {
            for m in mappings::list_mappings(pool, provider.as_deref()).await? {
                println!(
                    "{:<12} {:<32} -> {:<17} {:<8} {}",
                    m.provider_code,
                    shown(&m.raw_status),
                    format!("{:?}", m.normalized_status),
                    m.source,
                    m.updated_at.date()
                );
            }
        }
        AdminCommand::ListAlerts { kind, limit } => {
            if let Some(kind) = kind.as_deref()
                && !crate::services::alerts::KINDS.contains(&kind)
            {
                bail!(
                    "the kind must be one of {}",
                    crate::services::alerts::KINDS.join(", ")
                );
            }
            let alerts =
                crate::services::alerts::list(pool, kind.as_deref(), None, limit.clamp(1, 1000))
                    .await?;
            if alerts.is_empty() {
                println!("no alerts");
            }
            for a in alerts {
                println!(
                    "{}  {:<18} {:<12} {}",
                    a.created_at.minute(),
                    a.kind,
                    a.provider_code.unwrap_or_default(),
                    shown(&a.details.to_string()),
                );
            }
        }
        AdminCommand::ListUnmappedStatuses { provider } => {
            let unmapped = mappings::list_unmapped(pool, provider.as_deref()).await?;
            if unmapped.is_empty() {
                println!("every status seen so far has a mapping");
            }
            for u in unmapped {
                // Provider text is shown as data: control characters removed, length bounded.
                let sample: String = shown(&u.sample_description.unwrap_or_default())
                    .chars()
                    .take(80)
                    .collect();
                println!(
                    "{:<12} {:?}  events: {}  shipments: {}  last seen: {}  e.g. {:?}",
                    u.provider_code,
                    u.raw_status,
                    u.events,
                    u.shipments,
                    u.last_seen_at.date(),
                    sample
                );
            }
        }
        AdminCommand::SetStatusMapping {
            provider,
            raw_status,
            status,
        } => {
            let normalized: crate::domain::ShipmentStatus =
                serde_json::from_value(serde_json::Value::String(status.to_uppercase()))
                    .map_err(|_| anyhow::anyhow!("unknown status; see --help for the list"))?;
            let applied =
                mappings::set_mapping(pool, &provider, &raw_status, normalized, "manual").await?;
            println!(
                "mapping stored; events updated: {}, shipments whose status changed: {}",
                applied.events_updated, applied.shipments_changed
            );
        }
        AdminCommand::ListMappingProposals { status } => {
            use crate::services::mapping_proposals;
            if !matches!(
                status.as_str(),
                "proposed" | "accepted" | "rejected" | "unsure"
            ) {
                bail!("--status is proposed, accepted, rejected or unsure");
            }
            let rows = mapping_proposals::list(pool, &status, 0, 200).await?;
            if rows.is_empty() {
                println!("no {status} proposals");
            }
            for p in rows {
                // The wording is courier text and the reason the AI's: shown as data.
                let reason: String = shown(&p.reason.unwrap_or_default())
                    .chars()
                    .take(120)
                    .collect();
                println!(
                    "{}  {:<12} {:?} -> {}  AI's reason: {:?}",
                    p.id,
                    p.provider_code,
                    shown(&p.raw_status),
                    p.normalized_status
                        .and_then(|s| serde_json::to_value(s).ok())
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_else(|| "(unsure)".into()),
                    reason
                );
            }
        }
        AdminCommand::AcceptMappingProposal { id } => {
            let applied = crate::services::mapping_proposals::accept(pool, id, None).await?;
            println!(
                "proposal accepted and mapped; events updated: {}, shipments whose status changed: {}",
                applied.events_updated, applied.shipments_changed
            );
        }
        AdminCommand::RejectMappingProposal { id } => {
            crate::services::mapping_proposals::reject(pool, id, None).await?;
            println!("proposal rejected; the AI does not propose that wording again");
        }
        AdminCommand::RemoveStatusMapping {
            provider,
            raw_status,
        } => match mappings::remove_mapping(pool, &provider, &raw_status).await? {
            Some(applied) => println!(
                "mapping removed; events updated: {}, shipments whose status changed: {}",
                applied.events_updated, applied.shipments_changed
            ),
            None => bail!("no such mapping"),
        },
        AdminCommand::SetPollPolicy {
            provider,
            interval_ms,
            max_interval_ms,
            give_up_days,
        } => {
            let max_interval_ms = max_interval_ms.unwrap_or(interval_ms);
            if interval_ms < 0 || max_interval_ms < interval_ms {
                bail!("--interval-ms must not be negative and --max-interval-ms not below it");
            }
            if give_up_days.is_some_and(|d| d < 1) {
                bail!("--give-up-days must be at least 1");
            }
            let mut tx = pool.begin().await?;
            let Some(provider_id) = sqlx::query_scalar::<_, uuid::Uuid>(
                "UPDATE providers SET poll_interval_ms = $2, poll_max_interval_ms = $3,
                        poll_give_up_days = COALESCE($4, poll_give_up_days), updated_at = now()
                 WHERE code = $1 RETURNING id",
            )
            .bind(&provider)
            .bind(interval_ms)
            .bind(max_interval_ms)
            .bind(give_up_days)
            .fetch_optional(&mut *tx)
            .await?
            else {
                bail!("no provider with this code");
            };
            // Shipments already being tracked pick the new policy up now, not after their
            // next (possibly distant, possibly never scheduled) lookup.
            let shipments: Vec<uuid::Uuid> = sqlx::query_scalar(
                "SELECT id FROM shipments
                 WHERE provider_id = $1 AND archived_at IS NULL
                   AND current_status NOT IN ('DELIVERED', 'RETURNED')
                 ORDER BY id FOR UPDATE",
            )
            .bind(provider_id)
            .fetch_all(&mut *tx)
            .await?;
            for shipment_id in &shipments {
                crate::services::polling::schedule_next_poll(&mut tx, *shipment_id).await?;
            }
            credentials::audit(
                &mut tx,
                credentials::Audit {
                    actor_type: "admin",
                    action: "provider.poll_policy",
                    provider_id: Some(provider_id),
                    details: Some(serde_json::json!({
                        "interval_ms": interval_ms, "max_interval_ms": max_interval_ms,
                        "give_up_days": give_up_days, "shipments_rescheduled": shipments.len(),
                    })),
                    ..credentials::Audit::default()
                },
            )
            .await?;
            tx.commit().await?;
            println!(
                "poll policy stored; open shipments rescheduled: {}",
                shipments.len()
            );
        }
        AdminCommand::RunMaintenance => {
            let report = retention::run_maintenance(pool, &config.retention()).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        AdminCommand::Telemetry(command) => telemetry_admin(pool, command).await?,
        AdminCommand::RevokeApiKey { prefix } => {
            if db::api_keys::revoke_by_prefix(pool, &prefix).await? {
                println!("revoked");
            } else {
                bail!("no active key with this prefix");
            }
        }
    }
    Ok(())
}

async fn telemetry_admin(pool: &PgPool, command: TelemetryCommand) -> anyhow::Result<()> {
    use crate::observe::{monitor, query, verify};
    match command {
        TelemetryCommand::Verify => {
            let report = verify::verify(pool).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if report.corrupt() {
                bail!("telemetry is corrupt (see the report above)");
            }
        }
        TelemetryCommand::Summarize => {
            let mut total = monitor::Pass::default();
            loop {
                let done = monitor::pass(pool, monitor::SUMMARY_BATCH, monitor::SETTLE).await?;
                total.summarized += done.summarized;
                total.blocked += done.blocked;
                total.privacy_indexed += done.privacy_indexed;
                total.sessions_indexed += done.sessions_indexed;
                total.failed += done.failed;
                if !done.progressed() {
                    break;
                }
            }
            println!("{total:?}");
        }
        TelemetryCommand::Export { dir } => {
            let done = verify::export(pool, &dir).await?;
            println!("{}", serde_json::to_string_pretty(&done)?);
        }
        TelemetryCommand::Query(preset) => {
            let answer = query::run(pool, &preset.into()).await?;
            println!("{}", serde_json::to_string_pretty(&answer)?);
        }
    }
    Ok(())
}

/// A migration error, with what to do about the one that has a known cause.
fn explain_migration_error(error: sqlx::migrate::MigrateError) -> anyhow::Error {
    use sqlx::migrate::MigrateError;
    match error {
        MigrateError::VersionMismatch(version) => anyhow::anyhow!(
            "migration {version} was applied to this database in a different version than the \
             file in the repository: the file was changed or replaced after it was released. \
             Released migrations must never change (make check-migrations). To repair: restore \
             the file this database applied from git history (git log --all -- \
             'engine/migrations/{version:04}_*'); or, for a test database whose data does \
             not matter, create it anew."
        ),
        MigrateError::VersionMissing(version) => anyhow::anyhow!(
            "migration {version} was applied to this database but its file is no longer in the \
             repository: it was removed after it was released. Restore it from git history \
             (make check-migrations explains the rule)."
        ),
        other => anyhow::Error::new(other).context("migration failed"),
    }
}
