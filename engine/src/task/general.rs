//! Any task, not only the one built in: a directory `tasks/<id>/` with a `task.json`
//! (09 §2, checked by every rule) and a `service.json` (what the user sees of the task and
//! the shape of each result). The Engine reads them all when it starts
//! (`services::tasks::register`); adding a task needs no change of the Engine's code, only its
//! files and its queue in `contracts/topology.yaml`, as any adapter.
//!
//! A general task runs on the Engine's own path: `queue` (the Engine publishes the run to the
//! adapter's queue) and then one stage with the handler `work` (the adapter does it, in a
//! worker); request types that differ in what they may do have a work stage each. A task that declares
//! anything the Engine does not do yet is refused when it is loaded, with the reason: it is
//! never run in part.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::files::{self, FileRules, GivenFile};
use super::load::load_dir;
use super::manifest::{Container, DeliveryTarget, Manifest, ResourceScope};
use super::rules::PluginNames;
use super::schema;
use super::strict::check_no_duplicate_keys;

/// The file that makes a task directory a general task's.
pub const SERVICE_FILE: &str = "service.json";
/// The stages of a general task, in order.
pub const QUEUE_STAGE: &str = "queue";
pub const WORK_HANDLER: &str = "work";
/// The most an adapter may take for one run (the limit of `providers.timeout_ms`).
pub const MAX_WORK_MS: u64 = 600_000;

pub const HANDLERS: &[&str] = &[
    // Engine: services/dispatch.rs publishes the run to the adapter's queue.
    "dispatch", // Worker SDK: the task adapter's `run` (courier_adapter_sdk/tasks.py).
    "work",
];
pub const VALIDATORS: &[&str] = &[
    // Engine: the job.result message is checked against contracts/schemas/v1 on receipt.
    "resultContract",
    // Engine: services/tasks.rs checks the result against the task's own schema.
    "resultSchema",
    // Engine: task/files.rs, when the worker hands a file over (DAF Phase 15).
    FILE_VALIDATORS[0],
    FILE_VALIDATORS[1],
];
/// What every file a task gives is checked by: the kind of its bytes, and its content.
const FILE_VALIDATORS: [&str; 2] = ["fileContainer", "fileContent"];
pub const ADAPTERS: &[&str] = &[
    // Engine: services/tasks.rs stores the accepted result with the job's completion.
    "resultStore",
    // Worker SDK: sessions.py closes or keeps the site's session after the run.
    "workerSession",
    // Worker SDK: errors.py classifies what the site answered.
    "adapterErrors",
    // Engine: the reaper and the question service classify what they end.
    "engineClassifier",
    // Engine: the API's question endpoints carry the person's answer.
    "engineApi",
    // Engine: services/deliveries.rs (DAF Phase 15).
    "sharedFolder",
    "folderListing",
    "mailer",
    "resultWebhook",
];
pub const PARSERS: &[&str] = &["challengeAnswer"];

/// What the Engine offers every general task, for rule 6.
pub fn plugin() -> PluginNames {
    PluginNames::from_lists(HANDLERS, &[], VALIDATORS, ADAPTERS, PARSERS, &[])
}

/// `service.json` as written.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Service {
    title: String,
    method: crate::domain::TrackingMethod,
    /// Offered only where the test tasks are switched on (`ENABLE_DUMMY_PROVIDER`).
    #[serde(default)]
    test: bool,
    /// The least time between two runs, for a site with a limit.
    #[serde(default)]
    min_interval_ms: u64,
    /// What the login asks for, for a task with a resource of scope `credential`.
    #[serde(default)]
    credential_kinds: Vec<String>,
    requests: BTreeMap<String, ServiceRequest>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ServiceRequest {
    title: String,
    result: Value,
    /// What is expected of each file it gives, by its artifact.
    #[serde(default)]
    files: BTreeMap<String, FileRules>,
}

/// Where a run's result can go besides the API (DAF Phase 15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Folder,
    Email,
    Webhook,
}

impl Target {
    pub const ALL: [Target; 3] = [Target::Folder, Target::Email, Target::Webhook];

    pub fn name(self) -> &'static str {
        match self {
            Target::Folder => "folder",
            Target::Email => "email",
            Target::Webhook => "webhook",
        }
    }

    /// The manifest's target, its adapter and the proof that it arrived (09 §6).
    fn declared(self) -> (DeliveryTarget, &'static str, &'static [&'static str]) {
        match self {
            Target::Folder => (
                DeliveryTarget::FileDrop,
                "sharedFolder",
                &["path", "sha256"],
            ),
            Target::Email => (
                DeliveryTarget::Email,
                "mailer",
                &["messageId", "serverReply"],
            ),
            Target::Webhook => (
                DeliveryTarget::Api,
                "resultWebhook",
                &["deliveryId", "httpStatus"],
            ),
        }
    }
}

/// One thing a task does: what it needs and what it gives back.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Request {
    pub title: String,
    /// The schema of its inputs (`parameters` in the manifest).
    pub inputs: Value,
    /// The schema of its result.
    pub result: Value,
    /// It does something that cannot be taken back (an irreversible stage or step): it is
    /// tried once and never repeated by the system.
    pub once: bool,
    /// The files it gives, by artifact (DAF Phase 15).
    #[serde(default)]
    pub files: BTreeMap<String, GivenFile>,
    /// Where its result can be delivered.
    #[serde(default)]
    pub deliver: Vec<Target>,
}

impl Request {
    /// The inputs that are uploaded files, and the kinds each may be.
    pub fn file_inputs(&self) -> Vec<(&str, Vec<Container>)> {
        self.inputs
            .get("properties")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(_, rule)| is_file(rule))
            .map(|(name, rule)| (name.as_str(), file_types(rule).unwrap_or_default()))
            .collect()
    }
}

/// A general task as the Engine stores it (`providers.task_definition`).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Definition {
    pub id: String,
    pub version: String,
    pub title: String,
    pub description: String,
    pub requests: BTreeMap<String, Request>,
    /// The steps that may leave the browser (DAF Phase 16).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub transport: super::ladder::Stored,
}

/// A general task read from its directory, with what its rows need.
#[derive(Debug, Clone)]
pub struct Task {
    pub definition: Definition,
    pub method: crate::domain::TrackingMethod,
    pub test: bool,
    pub min_interval_ms: i32,
    pub needs_login: bool,
    pub credential_kinds: Vec<String>,
    pub timeout_ms: i32,
    pub queue_wait_ms: i32,
    pub max_attempts: i32,
    pub retry_base_ms: i32,
}

impl Task {
    /// The task's code: its id as a name the adapter, its queue and its Python package can
    /// have (`supplier-report` → `supplier_report`). Ids hold no `_`, so no two ids share one.
    pub fn code(&self) -> String {
        code_of(&self.definition.id)
    }
}

pub fn code_of(id: &str) -> String {
    id.replace('-', "_")
}

/// A task directory that could not be loaded, and why.
pub type Broken = (String, String);

/// Every general task of `root`, and the directories that could not be loaded with the
/// reason. One broken task never keeps the others from running.
pub fn load_all(root: &Path) -> std::io::Result<(Vec<Task>, Vec<Broken>)> {
    let mut names: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if entry.path().join(SERVICE_FILE).is_file() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    let mut tasks = Vec::new();
    let mut broken = Vec::new();
    for name in names {
        match load(&root.join(&name)) {
            Ok(task) if task.definition.id == name => tasks.push(task),
            Ok(task) => broken.push((
                name,
                format!("the directory must be named {}", task.definition.id),
            )),
            Err(reason) => broken.push((name, reason)),
        }
    }
    Ok((tasks, broken))
}

/// Reads and checks one general task.
pub fn load(dir: &Path) -> Result<Task, String> {
    let (manifest, _) = load_dir(dir, Some(plugin()), false).map_err(|fault| fault.to_string())?;
    let text = std::fs::read_to_string(dir.join(SERVICE_FILE))
        .map_err(|e| format!("{SERVICE_FILE} cannot be read: {e}"))?;
    with_service(&manifest, &text)
}

/// The same for a task that is not installed yet, from the texts of its two files (DAF Phase
/// 14: a draft is judged by the rules it will be loaded with).
pub fn load_texts(task: &str, service: &str) -> Result<Task, String> {
    let context = super::rules::Context {
        plugin: Some(plugin()),
        ..super::rules::Context::default()
    };
    let manifest = super::load::load_str(task, &context).map_err(|fault| fault.to_string())?;
    with_service(&manifest, service)
}

fn with_service(manifest: &Manifest, text: &str) -> Result<Task, String> {
    check_no_duplicate_keys(text).map_err(|e| format!("{SERVICE_FILE}: {e}"))?;
    let service: Service =
        serde_json::from_str(text).map_err(|e| format!("{SERVICE_FILE}: {e}"))?;
    build(manifest, service)
}

fn build(m: &Manifest, service: Service) -> Result<Task, String> {
    unsupported(m)?;
    let description = m.description.clone().unwrap_or_default();
    if description.trim().is_empty() {
        return Err("task.json needs a description: the user reads it".into());
    }
    if service.title.trim().is_empty() {
        return Err(format!("{SERVICE_FILE} needs a title"));
    }
    if let Some(extra) = service
        .requests
        .keys()
        .find(|name| !m.request_types.contains_key(*name))
    {
        return Err(format!(
            "{SERVICE_FILE} describes {extra}, which task.json does not have"
        ));
    }
    let mut requests = BTreeMap::new();
    for (name, declared) in m.request_types.iter() {
        let Some(said) = service.requests.get(name) else {
            return Err(format!(
                "{SERVICE_FILE} does not describe the request type {name}"
            ));
        };
        let does_the_work = |stage: &String| {
            m.stages
                .get(stage)
                .is_some_and(|s| s.handler == WORK_HANDLER)
        };
        if declared.path.len() != 2
            || declared.path[0] != QUEUE_STAGE
            || !does_the_work(&declared.path[1])
        {
            return Err(format!(
                "request type {name}: its path must be {QUEUE_STAGE} and one stage with the \
                 handler {WORK_HANDLER}"
            ));
        }
        let inputs = Value::Object(declared.parameters.clone());
        inputs_schema(&inputs).map_err(|e| format!("request type {name}, inputs: {e}"))?;
        schema::check(&said.result).map_err(|e| format!("request type {name}, result: {e}"))?;
        if said.result.get("type") != Some(&Value::from("object")) {
            return Err(format!(
                "request type {name}: the result must be of type object"
            ));
        }
        requests.insert(
            name.clone(),
            Request {
                title: said.title.clone(),
                inputs,
                result: said.result.clone(),
                once: declared
                    .path
                    .iter()
                    .filter_map(|stage| m.stages.get(stage))
                    .any(|stage| stage.has_irreversible_action()),
                files: given_files(m, name, &said.files, declared)
                    .map_err(|e| format!("request type {name}, {e}"))?,
                deliver: Vec::new(),
            },
        );
    }
    for (name, request) in &mut requests {
        request.deliver =
            targets(m, name, request).map_err(|e| format!("request type {name}, {e}"))?;
    }
    let queue = m.stages.get(QUEUE_STAGE).ok_or("there is no queue stage")?;
    // One time budget for the task's worker: the longest of its work stages.
    let work_ms = m
        .stages
        .iter()
        .filter(|(name, _)| name.as_str() != QUEUE_STAGE)
        .map(|(_, stage)| stage.budget_ms)
        .max()
        .ok_or("there is no work stage")?;
    if work_ms > MAX_WORK_MS {
        return Err(format!(
            "a work stage may take {MAX_WORK_MS} ms at most in this system"
        ));
    }
    let needs_login = m
        .resources
        .iter()
        .any(|r| r.scope == ResourceScope::Credential);
    if needs_login == service.credential_kinds.is_empty() {
        return Err(format!(
            "a task with a resource of scope credential names its credentialKinds in {SERVICE_FILE}, \
             and no other task does"
        ));
    }
    let whole =
        |value: u64, what: &str| i32::try_from(value).map_err(|_| format!("{what} is too large"));
    let retry = queue.retry.as_ref();
    Ok(Task {
        method: service.method,
        test: service.test,
        min_interval_ms: whole(service.min_interval_ms, "minIntervalMs")?,
        needs_login,
        credential_kinds: service.credential_kinds,
        timeout_ms: whole(work_ms, "the work stage's budget")?,
        queue_wait_ms: whole(queue.budget_ms, "the queue stage's budget")?,
        max_attempts: whole(
            u64::from(retry.map_or(1, |r| r.max_attempts)),
            "retry.maxAttempts",
        )?,
        retry_base_ms: whole(
            retry
                .and_then(|r| r.backoff_ms.first().copied())
                .unwrap_or(5_000)
                .max(1),
            "retry.backoffMs",
        )?,
        definition: Definition {
            id: m.id.clone(),
            version: m.version.clone(),
            title: service.title,
            description,
            requests,
            transport: super::ladder::stored(m),
        },
    })
}

/// What a manifest may say that the Engine does not do (yet) for a general task.
fn unsupported(m: &Manifest) -> Result<(), String> {
    if let Some((stage, _)) = m
        .stages
        .iter()
        .find(|(name, stage)| name.as_str() != QUEUE_STAGE && stage.handler != WORK_HANDLER)
    {
        return Err(format!(
            "stage {stage}: this system runs the stage {QUEUE_STAGE} and stages with the \
             handler {WORK_HANDLER}"
        ));
    }
    if !m
        .triggers
        .iter()
        .all(|t| matches!(t, super::manifest::Trigger::Api { .. }))
    {
        return Err(
            "only api triggers are offered for a general task: whoever uses it sets its times \
             (courier schedule)"
                .into(),
        );
    }
    Ok(())
}

fn applies(request_types: Option<&Vec<String>>, request: &str) -> bool {
    request_types.is_none_or(|only| only.iter().any(|r| r == request))
}

/// The files request type `name` gives: each one an artifact of task.json that the file checks
/// validate, described in service.json, and nothing described that is none.
fn given_files(
    m: &Manifest,
    name: &str,
    said: &BTreeMap<String, FileRules>,
    declared: &super::manifest::RequestType,
) -> Result<BTreeMap<String, GivenFile>, String> {
    let mut given = BTreeMap::new();
    for (artifact, a) in m.artifacts.iter() {
        let checked = FILE_VALIDATORS
            .iter()
            .filter(|v| a.validators.iter().any(|w| w == *v))
            .count();
        if checked == 0 || !applies(a.request_types.as_ref(), name) {
            continue;
        }
        let at = format!("file {artifact}");
        if checked != FILE_VALIDATORS.len() {
            return Err(format!(
                "{at}: its validators must be {}",
                FILE_VALIDATORS.join(" and ")
            ));
        }
        if !declared.path.contains(&a.produced_by) {
            return Err(format!("{at}: no stage of this request type makes it"));
        }
        let rules = said
            .get(artifact)
            .ok_or_else(|| format!("{at}: {SERVICE_FILE} does not describe it (files)"))?;
        let container = a
            .container
            .ok_or_else(|| format!("{at}: needs a container"))?;
        files::check_rules(container, rules).map_err(|e| format!("{at}: {e}"))?;
        let inputs = declared.parameters.get("properties");
        if let Some(unknown) = rules
            .mentions
            .iter()
            .find(|i| inputs.and_then(|p| p.get(i.as_str())).is_none_or(is_file))
        {
            return Err(format!("{at}: mentions {unknown}, which is no plain input"));
        }
        given.insert(
            artifact.clone(),
            GivenFile {
                container,
                substitute: a.allow_generated_substitute == Some(true),
                rules: rules.clone(),
            },
        );
    }
    if let Some(extra) = said.keys().find(|artifact| !given.contains_key(*artifact)) {
        return Err(format!(
            "file {extra}: no artifact of this request type in task.json has that name and the \
             validators {}",
            FILE_VALIDATORS.join(" and ")
        ));
    }
    if given.len() > files::MAX_FILES {
        return Err(format!("gives more than {} files", files::MAX_FILES));
    }
    Ok(given)
}

/// Where the result of request type `name` can go. A delivery hands over everything the
/// request gives, and is proven by exactly the receipt the Engine writes.
fn targets(m: &Manifest, name: &str, request: &Request) -> Result<Vec<Target>, String> {
    let mut found = Vec::new();
    for d in &m.delivery {
        let at = format!("delivery {}", d.key);
        if d.adapter.as_deref() == Some("resultStore") && d.target == DeliveryTarget::Api {
            continue; // the result kept with the run: always
        }
        let Some(target) = Target::ALL.into_iter().find(|t| {
            let (target, adapter, _) = t.declared();
            d.target == target && d.adapter.as_deref() == Some(adapter)
        }) else {
            return Err(format!(
                "{at}: this system delivers with resultStore (api), sharedFolder (file_drop), \
                 mailer (email) and resultWebhook (api)"
            ));
        };
        let proof = target.declared().2;
        if d.receipt.as_ref().is_none_or(|r| r.proof_fields != proof) {
            return Err(format!(
                "{at}: its proofFields must be {}",
                proof.join(", ")
            ));
        }
        if !applies(d.request_types.as_ref(), name) {
            continue;
        }
        if let Some(left) = request.files.keys().find(|f| !d.artifacts.contains(f)) {
            return Err(format!(
                "{at}: a delivery hands over everything the request gives; {left} is missing"
            ));
        }
        if !found.contains(&target) {
            found.push(target);
        }
    }
    found.sort();
    Ok(found)
}

fn is_file(rule: &Value) -> bool {
    rule.get("format").and_then(Value::as_str) == Some(schema::FILE)
}

/// The kinds an input file may be (`fileTypes`).
fn file_types(rule: &Value) -> Option<Vec<Container>> {
    let names = rule.get("fileTypes")?.as_array()?;
    let kinds: Vec<Container> = names
        .iter()
        .map(|n| n.as_str().and_then(Container::named))
        .collect::<Option<_>>()?;
    (!kinds.is_empty()).then_some(kinds)
}

/// The names of inputs that are secrets: those go in a stored login (encrypted), never in a
/// run's inputs, which are kept and shown.
const SECRET_NAMES: &[&str] = &[
    "password", "passcode", "passwd", "secret", "apikey", "token", "otp", "pin", "cvv",
];

fn inputs_schema(inputs: &Value) -> Result<(), String> {
    // An input that is a file is read here; the rest is checked without it.
    let mut plain = inputs.clone();
    let mut count = 0;
    for (name, rule) in plain
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .into_iter()
        .flatten()
        .filter(|(_, rule)| is_file(rule))
    {
        count += 1;
        let known = ["type", "format", "fileTypes", "title", "description"];
        if rule.get("type") != Some(&Value::from("string"))
            || file_types(rule).is_none()
            || rule
                .as_object()
                .is_some_and(|r| r.keys().any(|k| !known.contains(&k.as_str())))
        {
            return Err(format!(
                "{name}: an input that is a file has the type string, the format file and \
                 fileTypes, a list of pdf, xls, xlsx, csv, png, json or other"
            ));
        }
        *rule = serde_json::json!({"type": "string"});
    }
    if count > files::MAX_FILES {
        return Err(format!("at most {} inputs may be files", files::MAX_FILES));
    }
    // `writeOnly` and `format: password` (how JSON Schema marks a secret) are not in the
    // subset, so `check` refuses them too.
    schema::check(&plain)?;
    if inputs.get("type") != Some(&Value::from("object")) {
        return Err("must be of type object".into());
    }
    if inputs.get("additionalProperties") != Some(&Value::Bool(false)) {
        return Err("additionalProperties must be false: a misspelt input is refused".into());
    }
    let none = serde_json::Map::new();
    let properties = inputs
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&none);
    for name in properties.keys() {
        if !is_input_name(name) {
            return Err(format!(
                "{name}: an input's name is a letter, then at most 63 letters, digits or _"
            ));
        }
        let plain: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        if SECRET_NAMES
            .iter()
            .any(|secret| plain == *secret || (secret.len() > 3 && plain.ends_with(secret)))
        {
            return Err(format!(
                "{name} looks like a secret: a login is stored with the task (credentialKinds), \
                 never given as an input"
            ));
        }
    }
    Ok(())
}

fn is_input_name(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}
