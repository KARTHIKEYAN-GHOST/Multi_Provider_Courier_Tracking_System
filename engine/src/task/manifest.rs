//! The task manifest (`task.json`, spec 09 §2 and §23) as Rust types.
//!
//! The types follow `contracts/task-manifest/v1/schema.json`: objects the schema closes
//! (`additionalProperties: false`, the top level and a stage) refuse unknown fields here
//! too, and every enum of the schema is a Rust enum. Fields that a validation rule needs
//! are optional where a missing value must be reported by that rule (for example a
//! delivery entry without a receipt is rule 4, not a parse error). The rules themselves
//! are in `rules.rs`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::strict::StrictMap;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: u32,
    pub id: String,
    pub version: String,
    #[serde(default)]
    pub description: Option<String>,
    pub request_types: StrictMap<RequestType>,
    pub triggers: Vec<Trigger>,
    pub authorisation: Authorisation,
    pub resources: Vec<Resource>,
    pub stages: StrictMap<Stage>,
    #[serde(default)]
    pub human_inputs: StrictMap<HumanInput>,
    pub artifacts: StrictMap<Artifact>,
    pub delivery: Vec<Delivery>,
    pub cleanup: Vec<Cleanup>,
    pub exceptions: Exceptions,
    #[serde(default)]
    pub hold_points: StrictMap<HoldPoint>,
    #[serde(default)]
    pub inject_points: StrictMap<InjectPoint>,
    pub budgets: Budgets,
    #[serde(default)]
    pub progress: Option<Value>,
    #[serde(default)]
    pub slo: Option<Value>,
    #[serde(default)]
    pub agent: Option<Value>,
    #[serde(default)]
    pub migrations: Vec<String>,
    #[serde(default)]
    pub lifecycle: Option<Lifecycle>,
    #[serde(default)]
    pub recording: Option<Recording>,
    #[serde(default)]
    pub telemetry: Option<Telemetry>,
    #[serde(default)]
    pub transport_policy: Option<TransportPolicy>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestType {
    pub path: Vec<String>,
    pub parameters: serde_json::Map<String, Value>,
    #[serde(default)]
    pub operation: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Trigger {
    #[serde(rename_all = "camelCase")]
    ChatCommand {
        #[serde(default)]
        channel: Option<String>,
        command: String,
        #[serde(default)]
        aliases: Vec<String>,
        grammar: String,
        #[serde(default)]
        private_only: Option<bool>,
    },
    #[serde(rename_all = "camelCase")]
    Schedule {
        cron: String,
        #[serde(default)]
        timezone: Option<String>,
        request_type: String,
        #[serde(default)]
        mode: Option<ScheduleMode>,
        #[serde(default)]
        principal: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Api {
        endpoint: String,
        #[serde(default)]
        authn: Option<ApiAuthn>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleMode {
    Start,
    RemindWithButton,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiAuthn {
    BrokerToken,
    Mtls,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Authorisation {
    pub allow_list_ref: String,
    pub checkpoints: Vec<AuthCheckpoint>,
    #[serde(default)]
    pub start_grant: Option<StartGrant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthCheckpoint {
    Entry,
    Launch,
    Input,
    Handback,
    Inject,
    Recovery,
    Disposition,
    Clear,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartGrant {
    #[serde(default)]
    pub one_use: Option<bool>,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
    #[serde(default)]
    pub bind_to: Vec<GrantBinding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum GrantBinding {
    ProviderMessageId,
    Principal,
    RequestType,
    LaunchId,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Resource {
    pub name: String,
    pub scope: ResourceScope,
    #[serde(default)]
    pub max_concurrent: Option<u32>,
    #[serde(default)]
    pub on_busy: Option<OnBusy>,
    #[serde(default)]
    pub queue_max_wait_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceScope {
    Task,
    Credential,
    ExternalAccount,
    BrowserProfile,
    ChatLane,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OnBusy {
    Reject,
    Queue,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Stage {
    pub handler: String,
    pub next: Vec<String>,
    pub budget_ms: u64,
    #[serde(default)]
    pub irreversible: bool,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub max_submissions: Option<u32>,
    #[serde(default)]
    pub arm_before: Vec<String>,
    #[serde(default)]
    pub freshness: Option<Freshness>,
    #[serde(default)]
    pub poll_ms: Option<u64>,
    #[serde(default)]
    pub retry: Option<RetryPolicy>,
    #[serde(default)]
    pub positive_evidence: Option<Vec<String>>,
    #[serde(default)]
    pub negative_signatures: Vec<String>,
    #[serde(default)]
    pub human_input: Option<String>,
    #[serde(default)]
    pub checkpoint: Option<StageCheckpoint>,
    #[serde(default)]
    pub session_active: Option<bool>,
    #[serde(default)]
    pub hold_point: Option<String>,
    #[serde(default)]
    pub inject_point: Option<String>,
    #[serde(default)]
    pub request_types: Option<Vec<String>>,
    #[serde(default)]
    pub progress_label: Option<String>,
    #[serde(default)]
    pub transport: Option<Transport>,
    #[serde(default)]
    pub steps: StrictMap<Step>,
    #[serde(default)]
    pub path_ids: Vec<String>,
}

impl Stage {
    /// The most submissions of this stage's action in one run (default 1).
    pub fn max_submissions(&self) -> u32 {
        self.max_submissions.unwrap_or(1)
    }

    /// The stage acts irreversibly: the stage itself, or one of its named steps.
    pub fn has_irreversible_action(&self) -> bool {
        self.irreversible || self.steps.values().any(|s| s.irreversible)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Freshness {
    #[serde(default)]
    pub input_max_age_ms: Option<u64>,
    #[serde(default)]
    pub page_max_age_ms: Option<u64>,
    #[serde(default)]
    pub recheck_immediately_before: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryPolicy {
    pub max_attempts: u32,
    #[serde(default)]
    pub backoff_ms: Vec<u64>,
    #[serde(default)]
    pub retry_on: Vec<String>,
    #[serde(default)]
    pub only_before_first_irreversible: Option<bool>,
    #[serde(default)]
    pub notify_user_after_attempt: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageCheckpoint {
    #[serde(default)]
    pub payload_schema: Option<serde_json::Map<String, Value>>,
    #[serde(default)]
    pub resumable: Option<Resumable>,
    #[serde(default)]
    pub resume_handler: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Resumable {
    SameSession,
    LoggedOut,
    Never,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    #[serde(default)]
    pub kind: Option<StepKind>,
    #[serde(default)]
    pub irreversible: bool,
    #[serde(default)]
    pub transport: Option<Transport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Click,
    Type,
    Select,
    WaitFor,
    Download,
    Submit,
    Read,
    Call,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HumanInput {
    pub kind: HumanInputKind,
    pub channel: String,
    pub binding: Vec<InputBinding>,
    pub max_age_ms: u64,
    #[serde(default)]
    pub not_before_card_ready: Option<bool>,
    pub format: String,
    #[serde(default)]
    pub suggestions: Option<Suggestions>,
    #[serde(default)]
    pub card_delivery_budget_ms: Option<u64>,
    #[serde(default)]
    pub refresh_challenge_after_ms: Option<u64>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub caption_version: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HumanInputKind {
    CaptchaConfirm,
    Otp,
    CaptchaPlusOtp,
    Approval,
    Choice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputBinding {
    SenderIsConversation,
    AllowListed,
    Run,
    CardReply,
    ProviderTimestamp,
    OneUse,
    ChallengeIdentity,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Suggestions {
    #[serde(default)]
    pub reader: Option<String>,
    #[serde(default)]
    pub max_ranked: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub produced_by: String,
    #[serde(default)]
    pub request_types: Option<Vec<String>>,
    #[serde(default)]
    pub container: Option<Container>,
    #[serde(default)]
    pub validators: Vec<String>,
    #[serde(default)]
    pub allow_generated_substitute: Option<bool>,
    #[serde(default)]
    pub retention: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Container {
    Pdf,
    Xls,
    Xlsx,
    Csv,
    Png,
    Json,
    Other,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Delivery {
    pub key: String,
    pub target: DeliveryTarget,
    #[serde(default)]
    pub adapter: Option<String>,
    #[serde(default)]
    pub request_types: Option<Vec<String>>,
    #[serde(default)]
    pub when: Option<String>,
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub receipt: Option<Receipt>,
    #[serde(default)]
    pub requires_cleanup_before: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryTarget {
    Chat,
    Email,
    FileDrop,
    Api,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    #[serde(default)]
    pub required: Option<bool>,
    #[serde(default)]
    pub proof_fields: Vec<String>,
    #[serde(default)]
    pub budget_ms: Option<u64>,
    #[serde(default)]
    pub reconcile: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cleanup {
    pub name: String,
    pub adapter: String,
    pub evidence: Vec<CleanupEvidence>,
    pub budget_ms: u64,
    #[serde(default)]
    pub run_on: Vec<CleanupTrigger>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupEvidence {
    LogoutVerified,
    ExternalExpiry,
    ResourceClosed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupTrigger {
    Success,
    Exception,
    Abort,
    Timeout,
    Sigterm,
    KillSwitch,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Exceptions {
    #[serde(default)]
    pub signatures: Vec<Signature>,
    pub routes: StrictMap<Route>,
    #[serde(default)]
    pub escalation: Option<Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Signature {
    pub code: String,
    pub adapter: String,
    #[serde(default)]
    pub stages: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Route {
    pub disposition: Disposition,
    #[serde(default)]
    pub user_message: Option<String>,
    #[serde(default)]
    pub wake: Option<Wake>,
    #[serde(default)]
    pub allowed_agent_actions: Vec<String>,
    #[serde(default)]
    pub terminal: Option<bool>,
    /// DAF Phase 3 (M7): the taxonomy class of a code outside the taxonomy (rule 7).
    #[serde(default)]
    pub class: Option<String>,
    /// What tells codes of one class apart (`taxonomy::classify`).
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    MessageOnly,
    AutoRetry,
    Agent,
    Person,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Wake {
    Never,
    IfBoundAndRepeating,
    Always,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HoldPoint {
    pub session_active: bool,
    #[serde(default)]
    pub default_hold_ms: Option<u64>,
    pub max_hold_ms: u64,
    #[serde(default)]
    pub probe: Option<String>,
    #[serde(default)]
    pub probe_every_ms: Option<u64>,
    #[serde(default)]
    pub on_continue: Option<String>,
    #[serde(default)]
    pub on_abort: Option<EndUndelivered>,
    #[serde(default)]
    pub on_timeout: Option<EndUndelivered>,
    #[serde(default)]
    pub notify: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EndUndelivered {
    EndUndelivered,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InjectPoint {
    pub kind: String,
    pub payload_schema: serde_json::Map<String, Value>,
    pub adapter: String,
    pub effect: String,
    #[serde(default)]
    pub label_in_output: Option<String>,
    #[serde(default)]
    pub semantics: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Budgets {
    pub command_to_start_ms: u64,
    #[serde(default)]
    pub fast_preflight_ms: Option<u64>,
    #[serde(default)]
    pub full_preflight_ms: Option<u64>,
    pub run_max_ms: u64,
    #[serde(default)]
    pub slow_notice_ms: Option<u64>,
}

// ---- v3 blocks (09 §23) -------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Lifecycle {
    pub phase: LifecyclePhase,
    pub risk_class: RiskClass,
    pub concurrency: Concurrency,
    pub charter_ref: String,
    #[serde(default)]
    pub state_ref: Option<String>,
    pub path_inventory_ref: String,
    #[serde(default)]
    pub procedure_ref: Option<String>,
    #[serde(default)]
    pub exploration_stance: Option<ExplorationStance>,
    #[serde(flatten)]
    pub rest: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecyclePhase {
    Proposed,
    Recording,
    Synthesising,
    Exploring,
    OfflineReplay,
    Supervised,
    Production,
    Degraded,
    Blocked,
    Retired,
}

impl LifecyclePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            LifecyclePhase::Proposed => "proposed",
            LifecyclePhase::Recording => "recording",
            LifecyclePhase::Synthesising => "synthesising",
            LifecyclePhase::Exploring => "exploring",
            LifecyclePhase::OfflineReplay => "offline_replay",
            LifecyclePhase::Supervised => "supervised",
            LifecyclePhase::Production => "production",
            LifecyclePhase::Degraded => "degraded",
            LifecyclePhase::Blocked => "blocked",
            LifecyclePhase::Retired => "retired",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum RiskClass {
    A,
    B,
    C,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Concurrency {
    ParallelSafe,
    SingleSession,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExplorationStance {
    None,
    Ask,
    Budgeted,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Recording {
    pub driver_version: String,
    pub capture: Value,
    #[serde(default)]
    pub in_scripted_runs: Option<Value>,
    pub sanitiser: Sanitiser,
    #[serde(default)]
    pub value_refs_only: Option<bool>,
    #[serde(default)]
    pub plan_burst_for: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sanitiser {
    pub version: String,
    pub deny_list_ref: String,
    #[serde(default)]
    pub fail_closed: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Telemetry {
    pub envelope_version: u32,
    pub records: TelemetryRecords,
    #[serde(default)]
    pub writers: Vec<String>,
    pub usage_source: String,
    #[serde(default)]
    pub price_table_ref: Option<String>,
    #[serde(default)]
    pub network: Option<Value>,
    pub retention: Value,
    #[serde(default)]
    pub query_presets: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum TelemetryRecords {
    All(AllRecords),
    List(Vec<u32>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AllRecords {
    All,
}

/// Transport rungs, in order: a stage never goes past its `maxTransport`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
pub enum TransportKind {
    #[serde(rename = "browser")]
    Browser,
    #[serde(rename = "hybrid:tap")]
    HybridTap,
    #[serde(rename = "hybrid:inpage")]
    HybridInpage,
    #[serde(rename = "direct")]
    Direct,
}

impl TransportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TransportKind::Browser => "browser",
            TransportKind::HybridTap => "hybrid:tap",
            TransportKind::HybridInpage => "hybrid:inpage",
            TransportKind::Direct => "direct",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Transport {
    pub current: TransportKind,
    pub allowed: Vec<TransportKind>,
    #[serde(default)]
    pub max_transport: Option<TransportKind>,
    #[serde(default)]
    pub never_direct: Option<bool>,
    #[serde(default)]
    pub implementations: StrictMap<TransportImplementation>,
    #[serde(default)]
    pub properties: Option<TransportProperties>,
    #[serde(default)]
    pub fallback: Option<TransportFallback>,
    #[serde(default)]
    pub budget_ms: Option<u64>,
    #[serde(default)]
    pub max_attempts_per_run: Option<u32>,
    #[serde(default)]
    pub equivalence: Option<Value>,
    #[serde(default)]
    pub promotion: Option<Value>,
    #[serde(default)]
    pub probe: Option<Probe>,
    #[serde(default)]
    pub state: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransportImplementation {
    pub handler: String,
    #[serde(default)]
    pub endpoint_ref: Option<String>,
    pub status: String,
    #[serde(default)]
    pub role: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransportProperties {
    #[serde(default)]
    pub read_only: Option<bool>,
    #[serde(default)]
    pub sequence_neutral: Option<bool>,
    #[serde(default)]
    pub irreversible: Option<bool>,
    #[serde(default)]
    pub browser_resync: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransportFallback {
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub allowed_when: Vec<FallbackWhen>,
    #[serde(default)]
    pub otherwise: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackWhen {
    NoRequestSent,
    ReadOnlyAndSequenceNeutral,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Probe {
    #[serde(default)]
    pub level: Option<ProbeLevel>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub budget_ref: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub enum ProbeLevel {
    L0,
    L1,
    L2,
    L3,
    L4,
    L5,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransportPolicy {
    pub kill_switch_ref: String,
    pub probing: String,
    #[serde(default)]
    pub budget_ref: Option<String>,
    pub max_probes_per_run: u32,
    #[serde(default)]
    pub max_probes_per_day: Option<u32>,
    #[serde(default)]
    pub probe_window: Option<String>,
    #[serde(default)]
    pub not_during: Vec<String>,
    pub allow_direct_transport: bool,
    #[serde(default)]
    pub terms_confirmed_ref: Option<String>,
    pub never_probe: Vec<String>,
    #[serde(default)]
    pub candidacy: Option<Value>,
    #[serde(default)]
    pub demotion: Option<Value>,
    #[serde(default)]
    pub requires_privilege_separation_above: Option<ProbeLevel>,
}
