//! A run's result delivered to a folder, by e-mail or to the organization's webhook (DAF
//! Phase 15; 09 §6).
//!
//! One outbox for all three: the rows are made with the run (`waiting`). Once its result is
//! there, the intent is committed (`sending`), then it is sent, then the receipt is written
//! (`sent`). The receipt is the only proof. What was sent without one is never sent again by the
//! system: a folder is looked into (`folderListing`: found, or proven missing and written
//! then); an e-mail and a webhook leave nothing to look into, so they become `uncertain`, and
//! the person says what happened ([`decide`]).
//!
//! Who may receive: a person's own address, or one their organization's admins listed; the
//! organization's own webhook; the one folder the operator set. It is checked when the run is
//! asked for and again right before it is sent.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::credentials::PgSecretStore;
use super::mail::{self, Attachment, Mail, MailSettings, Outcome};
use super::webhooks;
use crate::task::general::{Request, Target};
use crate::timestamp::Timestamp;

/// Tries of one delivery that certainly did not arrive; then it is given up (`failed`).
pub const MAX_TRIES: i32 = 6;
/// Deliveries one run may ask for.
pub const MAX_WANTED: usize = 5;
/// A claim older than this was made by an Engine that stopped: longer than any send takes.
const STALE_S: i64 = 900;
const SEND_BUDGET: Duration = Duration::from_secs(600);
/// Webhooks called side by side, one for each organization: a receiver that hangs does not hold
/// up the others. Their files are small; an e-mail or a folder takes 20 MB of files several
/// times over, so those go one after the other.
const WEBHOOKS: usize = 4;
/// A webhook gets the content of the files up to this, together; more and it gets their names only.
const WEBHOOK_CONTENT: usize = 5 * 1024 * 1024;

/// What the operator set up.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub folder: Option<PathBuf>,
    pub mail: Option<MailSettings>,
}

/// One delivery asked for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Wanted {
    pub target: Target,
    /// For e-mail: the address; none is the person's own.
    pub to: Option<String>,
}

/// Reads `folder`, `webhook`, `email` or `email:<address>`.
pub fn parse(given: &[String]) -> Result<Vec<Wanted>, String> {
    if given.len() > MAX_WANTED {
        return Err(format!("at most {MAX_WANTED} deliveries"));
    }
    let mut wanted = Vec::new();
    for one in given {
        let (name, to) = match one.split_once(':') {
            Some((name, to)) => (name, Some(to)),
            None => (one.as_str(), None),
        };
        let target = Target::ALL
            .into_iter()
            .find(|t| t.name() == name)
            .ok_or("say folder, webhook, email or email:<address>")?;
        let to = match (target, to) {
            (Target::Email, Some(to)) => {
                Some(mail::check_address(to).map_err(|problem| format!("the address {problem}"))?)
            }
            (_, None) => None,
            _ => return Err("only email takes an address".into()),
        };
        let one = Wanted { target, to };
        if !wanted.contains(&one) {
            wanted.push(one);
        }
    }
    Ok(wanted)
}

/// Whether one delivery can be made for this person now: its recipient, or why not.
async fn allowed(
    conn: &mut PgConnection,
    settings: &Settings,
    user_id: Uuid,
    wanted: &Wanted,
) -> Result<Result<Option<String>, String>, sqlx::Error> {
    let no = |why: &str| Ok(Err(why.to_string()));
    match wanted.target {
        Target::Folder if settings.folder.is_none() => {
            no("no folder is set up for results; the operator sets ENGINE_DELIVERY_DIR")
        }
        Target::Folder => Ok(Ok(None)),
        Target::Webhook => {
            let set: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM users u JOIN organization_webhooks w
                                    ON w.organization_id = u.organization_id WHERE u.id = $1)",
            )
            .bind(user_id)
            .fetch_one(conn)
            .await?;
            if set {
                Ok(Ok(None))
            } else {
                no("your organization has no webhook; one of its admins sets it (PUT /v1/webhook)")
            }
        }
        Target::Email => {
            if settings.mail.is_none() {
                return no("no mail server is set up; the operator sets ENGINE_SMTP_HOST");
            }
            let own: String = sqlx::query_scalar("SELECT email FROM users WHERE id = $1")
                .bind(user_id)
                .fetch_one(&mut *conn)
                .await?;
            let own = mail::check_address(&own);
            match (&wanted.to, own) {
                (None, Ok(own)) => Ok(Ok(Some(own))),
                (None, Err(problem)) => Ok(Err(format!("your own address {problem}"))),
                (Some(to), own) if own.as_ref() == Ok(to) => Ok(Ok(Some(to.clone()))),
                (Some(to), _) => {
                    let listed: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM users u JOIN organization_recipients a
                                            ON a.organization_id = u.organization_id
                                         WHERE u.id = $1 AND a.address = $2)",
                    )
                    .bind(user_id)
                    .bind(to)
                    .fetch_one(conn)
                    .await?;
                    if listed {
                        Ok(Ok(Some(to.clone())))
                    } else {
                        no("results are e-mailed to your own address or to one your \
                             organization's admins listed (courier recipients add <address>)")
                    }
                }
            }
        }
    }
}

/// Whether everything asked for can be delivered, before a run or a schedule is made: the
/// recipients, or why not.
pub(crate) async fn check(
    conn: &mut PgConnection,
    settings: &Settings,
    user_id: Uuid,
    request: &Request,
    wanted: &[Wanted],
) -> Result<Result<Vec<(Target, Option<String>)>, String>, sqlx::Error> {
    let mut found = Vec::new();
    for one in wanted {
        if !request.deliver.contains(&one.target) {
            let offered: Vec<&str> = request.deliver.iter().map(|t| t.name()).collect();
            return Ok(Err(if offered.is_empty() {
                "the result of this task is not delivered anywhere; read it with the run".into()
            } else {
                format!(
                    "the result of this task is not delivered by {}; it can go to: {}",
                    one.target.name(),
                    offered.join(", ")
                )
            }));
        }
        match allowed(conn, settings, user_id, one).await? {
            Ok(to) => {
                if !found.contains(&(one.target, to.clone())) {
                    found.push((one.target, to));
                }
            }
            Err(why) => return Ok(Err(format!("{}: {why}", one.target.name()))),
        }
    }
    Ok(Ok(found))
}

/// Writes down what a run's result has to be delivered to. Asked again for a run under way:
/// only what is new is added.
pub(crate) async fn plan(
    conn: &mut PgConnection,
    shipment_id: Uuid,
    user_id: Uuid,
    to: &[(Target, Option<String>)],
) -> Result<(), sqlx::Error> {
    for (target, recipient) in to {
        sqlx::query(
            "INSERT INTO run_deliveries (id, shipment_id, user_id, target, recipient)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
        )
        .bind(Uuid::now_v7())
        .bind(shipment_id)
        .bind(user_id)
        .bind(target.name())
        .bind(recipient)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

// ------------------------------------------------------------------------------ what is seen

/// A delivery as its run shows it.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Seen {
    pub id: Uuid,
    pub target: String,
    pub recipient: Option<String>,
    pub status: String,
    pub receipt: Option<Value>,
    pub error: Option<String>,
}

impl Seen {
    fn place(&self) -> String {
        match (self.target.as_str(), &self.recipient) {
            ("email", Some(to)) => format!("by e-mail to {to}"),
            ("folder", _) => "to the folder".into(),
            (_, _) => "to your organization's webhook".into(),
        }
    }
}

/// Where a run with a result stands by its deliveries: the state, whether nothing more will
/// happen by itself, and a sentence. None when all arrived or none was asked for.
pub fn standing(all: &[Seen]) -> Option<(&'static str, bool, String)> {
    let at = |status: &[&str]| -> Vec<&Seen> {
        all.iter()
            .filter(|d| status.contains(&d.status.as_str()))
            .collect()
    };
    let places = |list: &[&Seen]| {
        list.iter()
            .map(|d| d.place())
            .collect::<Vec<_>>()
            .join(" and ")
    };
    let open = at(&["waiting", "sending"]);
    if !open.is_empty() {
        return Some((
            "delivering",
            false,
            format!(
                "The result is there; it is being delivered {}.",
                places(&open)
            ),
        ));
    }
    let mut said = Vec::new();
    for d in at(&["failed", "dropped"]) {
        said.push(format!(
            "It was not delivered {}: {}.",
            d.place(),
            d.error.as_deref().unwrap_or("the reason is not known")
        ));
    }
    let unsure = at(&["uncertain"]);
    if !unsure.is_empty() {
        said.push(format!(
            "It was sent {}, and nobody knows whether it arrived, so it is not sent again by \
             itself: look there, then say so.",
            places(&unsure)
        ));
    }
    (!said.is_empty()).then(|| {
        (
            "undelivered",
            true,
            format!("The result is there. {}", said.join(" ")),
        )
    })
}

/// Where everything arrived, for the sentence of a run that is done.
pub fn arrived(all: &[Seen]) -> Option<String> {
    let places: Vec<String> = all
        .iter()
        .filter(|d| d.status == "sent")
        .map(Seen::place)
        .collect();
    (!places.is_empty()).then(|| format!("Delivered {}.", places.join(" and ")))
}

/// What a person says of a delivery that failed or is uncertain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// It is not there: send it (again).
    Send,
    /// It is there.
    Arrived,
}

/// `false`: no such delivery of this person's run, or it is in no state to decide on.
pub async fn decide(
    pool: &PgPool,
    user_id: Uuid,
    run_id: Uuid,
    id: Uuid,
    decision: Decision,
) -> Result<bool, sqlx::Error> {
    let sql = match decision {
        Decision::Send => {
            "UPDATE run_deliveries d SET status = 'waiting', attempts = 0, last_error = NULL,
                    settled_at = NULL, next_attempt_at = clock_timestamp()
               FROM tracking_requests r
              WHERE r.id = $3 AND r.shipment_id = d.shipment_id AND r.user_id = $2
                AND r.status = 'active'
                AND d.id = $1 AND d.user_id = $2 AND d.status IN ('failed', 'uncertain')"
        }
        Decision::Arrived => {
            "UPDATE run_deliveries d SET status = 'sent', last_error = NULL,
                    receipt = jsonb_build_object('confirmedBy', 'person',
                                                 'confirmedAt', clock_timestamp()),
                    settled_at = clock_timestamp()
               FROM tracking_requests r
              WHERE r.id = $3 AND r.shipment_id = d.shipment_id AND r.user_id = $2
                AND r.status = 'active'
                AND d.id = $1 AND d.user_id = $2 AND d.status = 'uncertain'"
        }
    };
    Ok(sqlx::query(sql)
        .bind(id)
        .bind(user_id)
        .bind(run_id)
        .execute(pool)
        .await?
        .rows_affected()
        == 1)
}

// --------------------------------------------------------------------- what is handed over

/// Everything a run gave, as it is delivered.
#[derive(Debug, Clone)]
pub struct Parcel {
    pub delivery_id: Uuid,
    pub run_id: Uuid,
    pub organization_id: Option<Uuid>,
    /// The task's code, its title, the request.
    pub task: String,
    pub title: String,
    pub request: String,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    pub result: Value,
    pub files: Vec<ParcelFile>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ParcelFile {
    pub name: String,
    pub container: String,
    pub generated: bool,
    pub sha256: Vec<u8>,
    pub deleted: bool,
    pub content: Option<Vec<u8>>,
}

impl Parcel {
    /// The result and what comes with it, the same for every try.
    fn summary(&self) -> Value {
        json!({
            "run_id": self.run_id,
            "task": self.task,
            "request": self.request,
            "started_at": self.started_at,
            "finished_at": self.finished_at,
            "result": self.result,
            "files": self.files.iter().map(|f| json!({
                "name": f.name, "type": f.container, "sha256": hex::encode(&f.sha256),
                // 09 §5: what the task made itself is never passed off as the site's.
                "generated": f.generated,
            })).collect::<Vec<_>>(),
        })
    }

    /// The e-mail's text.
    fn text(&self) -> String {
        let mut out = format!("{}: {}\n\n", self.title, self.request);
        for (name, value) in self.result.as_object().into_iter().flatten() {
            let shown = match value {
                Value::String(text) => text.clone(),
                Value::Null => "-".into(),
                Value::Array(_) | Value::Object(_) => {
                    format!(
                        "\n{}",
                        serde_json::to_string_pretty(value).unwrap_or_default()
                    )
                }
                other => other.to_string(),
            };
            out.push_str(&format!("{name}: {shown}\n"));
        }
        if !self.files.is_empty() {
            out.push_str("\nFiles:\n");
            for f in &self.files {
                let note = if f.generated {
                    " (made by the task itself: the site had none)"
                } else {
                    ""
                };
                out.push_str(&format!("- {}{note}\n", f.name));
            }
        }
        out.push_str(&format!("\nRun {}\n", self.run_id));
        out
    }

    /// The names the files have side by side: two of the same name are told apart, and none is
    /// `result.json`, the result's own.
    fn named(&self) -> Vec<(String, &ParcelFile)> {
        let mut taken = vec!["result.json".to_string()];
        self.files
            .iter()
            .map(|f| {
                let mut name = f.name.clone();
                let mut n = 2;
                while taken.contains(&name.to_lowercase()) {
                    name = match f.name.rsplit_once('.') {
                        Some((stem, ending)) => format!("{stem} ({n}).{ending}"),
                        None => format!("{} ({n})", f.name),
                    };
                    n += 1;
                }
                taken.push(name.to_lowercase());
                (name, f)
            })
            .collect()
    }
}

/// Hands a parcel over. The Engine's is [`Carriers`]; tests have their own.
pub trait Carrier: Send + Sync {
    fn hand_over(
        &self,
        target: Target,
        recipient: Option<&str>,
        webhook: Option<(reqwest::Url, Vec<u8>)>,
        parcel: &Parcel,
    ) -> impl Future<Output = Outcome> + Send;

    /// Looks for a delivery whose outcome was never written: `Some` when its place can tell.
    fn look(&self, target: Target, parcel: &Parcel)
    -> impl Future<Output = Option<Outcome>> + Send;
}

pub struct Carriers {
    pub settings: Settings,
    pub http: webhooks::HttpSender,
}

impl Carrier for Carriers {
    async fn hand_over(
        &self,
        target: Target,
        recipient: Option<&str>,
        webhook: Option<(reqwest::Url, Vec<u8>)>,
        parcel: &Parcel,
    ) -> Outcome {
        match (target, recipient, webhook) {
            (Target::Folder, _, _) => match &self.settings.folder {
                Some(root) => into_folder(root.clone(), parcel.clone()).await,
                None => Outcome::Refused("no folder is set up for results".into()),
            },
            (Target::Email, Some(to), _) => match &self.settings.mail {
                Some(settings) => {
                    let attachments: Vec<Attachment> = parcel
                        .named()
                        .into_iter()
                        .map(|(name, f)| Attachment {
                            name,
                            data: f.content.as_deref().unwrap_or_default(),
                        })
                        .collect();
                    mail::send(
                        settings,
                        &Mail {
                            to,
                            subject: &format!("{}: your result", parcel.title),
                            text: &parcel.text(),
                            attachments: &attachments,
                            id: &parcel.delivery_id.to_string(),
                        },
                    )
                    .await
                }
                None => Outcome::Refused("no mail server is set up".into()),
            },
            (Target::Webhook, _, Some((url, secret))) => {
                let call = webhook_call(url, &secret, parcel);
                match self.http.post(&call, Duration::from_secs(30)).await {
                    Ok(status) => answered(status, parcel.delivery_id),
                    Err(webhooks::SendError::NotSent(why)) => Outcome::NotSent(why),
                    Err(webhooks::SendError::Unknown(why)) => Outcome::Uncertain(why),
                }
            }
            _ => Outcome::Refused("it has no receiver any more".into()),
        }
    }

    async fn look(&self, target: Target, parcel: &Parcel) -> Option<Outcome> {
        match (target, &self.settings.folder) {
            (Target::Folder, Some(root)) => {
                let (root, parcel) = (root.clone(), parcel.clone());
                tokio::task::spawn_blocking(move || folder_listing(&root, &parcel))
                    .await
                    .ok()
            }
            _ => None,
        }
    }
}

/// What a receiver's answer says of the delivery.
fn answered(status: u16, delivery: Uuid) -> Outcome {
    match status {
        200..300 => Outcome::Sent(json!({ "deliveryId": delivery, "httpStatus": status })),
        // 500, 502, 504 ...: something behind the receiver failed, perhaps after it took the
        // call. 503 says that nothing was done.
        503 => Outcome::NotSent("the receiver answered HTTP 503".into()),
        500.. => Outcome::Uncertain(format!("the receiver answered HTTP {status}")),
        _ => Outcome::NotSent(format!("the receiver answered HTTP {status}")),
    }
}

/// The signed call with a run's result: `run.finished`.
fn webhook_call(url: reqwest::Url, secret: &[u8], parcel: &Parcel) -> webhooks::Outgoing {
    use base64::Engine as _;
    let whole: usize = parcel
        .files
        .iter()
        .filter_map(|f| f.content.as_ref().map(Vec::len))
        .sum();
    let mut body = parcel.summary();
    body["event"] = json!("run.finished");
    body["delivery_id"] = json!(parcel.delivery_id);
    for (index, file) in parcel.files.iter().enumerate() {
        // Null when the files are too large together: they are read with the run then.
        body["files"][index]["content"] = match &file.content {
            Some(data) if whole <= WEBHOOK_CONTENT => {
                json!(base64::engine::general_purpose::STANDARD.encode(data))
            }
            _ => Value::Null,
        };
    }
    let body = serde_json::to_vec(&body).unwrap_or_default();
    let timestamp = time::OffsetDateTime::now_utc().unix_timestamp();
    webhooks::Outgoing {
        url,
        signature: webhooks::signature(secret, timestamp, &body),
        body,
        delivery_id: parcel.delivery_id,
        timestamp,
    }
}

// ------------------------------------------------------------------------------- the folder

/// The run's own folder under the operator's: by organization, task, day and run. Made of ids
/// and the task's code only, so it stays inside the root whatever a task or a person wrote.
fn place(root: &Path, parcel: &Parcel) -> PathBuf {
    let owner = match parcel.organization_id {
        Some(id) => id.to_string(),
        None => "platform".into(),
    };
    root.join(owner).join(&parcel.task).join(format!(
        "{}_{}",
        parcel.started_at.date(),
        parcel.run_id
    ))
}

/// What the folder must hold: each file's name and bytes.
fn contents(parcel: &Parcel) -> Vec<(String, Vec<u8>)> {
    let mut all = vec![(
        "result.json".to_string(),
        serde_json::to_vec_pretty(&parcel.summary()).unwrap_or_default(),
    )];
    all.extend(
        parcel
            .named()
            .into_iter()
            .map(|(name, f)| (name, f.content.clone().unwrap_or_default())),
    );
    all
}

fn receipt(at: &Path, all: &[(String, Vec<u8>)]) -> Outcome {
    Outcome::Sent(json!({
        "path": at.display().to_string(),
        "sha256": all.iter()
            .map(|(name, data)| (name.clone(), json!(hex::encode(Sha256::digest(data)))))
            .collect::<serde_json::Map<_, _>>(),
    }))
}

/// Whether the run's folder is there with exactly its files: found, proven missing, or
/// something else of that name.
fn folder_listing(root: &Path, parcel: &Parcel) -> Outcome {
    let at = place(root, parcel);
    match std::fs::symlink_metadata(&at) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Outcome::NotSent("it is not in the folder".into())
        }
        Err(_) => Outcome::NotSent("the folder cannot be read".into()),
        Ok(_) => {
            let all = contents(parcel);
            if all
                .iter()
                .all(|(name, data)| std::fs::read(at.join(name)).is_ok_and(|there| there == *data))
            {
                receipt(&at, &all)
            } else {
                Outcome::Refused(
                    "the run's folder is there already with other files; it was not written over"
                        .into(),
                )
            }
        }
    }
}

/// Writes the run's folder: complete or not at all (a folder beside it, synced, then renamed).
async fn into_folder(root: PathBuf, parcel: Parcel) -> Outcome {
    tokio::task::spawn_blocking(move || {
        if !root.is_dir() {
            return Outcome::NotSent("the folder for results is not there".into());
        }
        match folder_listing(&root, &parcel) {
            Outcome::NotSent(_) => {}
            settled => return settled,
        }
        let at = place(&root, &parcel);
        let write = || -> std::io::Result<Outcome> {
            let parent = at.parent().unwrap_or(&root);
            std::fs::create_dir_all(parent)?;
            let part = parent.join(format!(".{}.part", parcel.delivery_id));
            if part.exists() {
                std::fs::remove_dir_all(&part)?; // of a try that stopped half way
            }
            std::fs::create_dir(&part)?;
            let all = contents(&parcel);
            for (name, data) in &all {
                use std::io::Write as _;
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(part.join(name))?;
                file.write_all(data)?;
                file.sync_all()?;
            }
            std::fs::File::open(&part)?.sync_all()?;
            std::fs::rename(&part, &at)?;
            std::fs::File::open(parent)?.sync_all()?;
            Ok(receipt(&at, &all))
        };
        write().unwrap_or_else(|error| {
            Outcome::NotSent(format!(
                "the folder could not be written ({})",
                error.kind()
            ))
        })
    })
    .await
    .unwrap_or_else(|_| Outcome::NotSent("the folder could not be written".into()))
}

// ---------------------------------------------------------------------------------- the loop

#[derive(sqlx::FromRow)]
struct Due {
    id: Uuid,
    target: String,
    recipient: Option<String>,
    status: String,
    attempts: i32,
    user_id: Uuid,
    shipment_id: Uuid,
    run_id: Option<Uuid>,
    /// The person may still use the system, and did not remove the run.
    wanted: bool,
    organization_id: Option<Uuid>,
    task: String,
    title: String,
    request: String,
    started_at: Timestamp,
    finished_at: Option<Timestamp>,
    result: Option<Value>,
}

/// Sends every delivery that is due, one after the other. Returns how many were handled.
pub async fn deliver_due(
    pool: &PgPool,
    secrets: Option<&PgSecretStore>,
    settings: &Settings,
    carrier: &impl Carrier,
) -> Result<usize, sqlx::Error> {
    let mut handled = 0;
    while deliver_one(pool, secrets, settings, carrier, &Target::ALL).await? {
        handled += 1;
    }
    Ok(handled)
}

/// Sends the next delivery to one of `targets` that is due, or settles one that an Engine left
/// behind. `false`: there is none.
async fn deliver_one(
    pool: &PgPool,
    secrets: Option<&PgSecretStore>,
    settings: &Settings,
    carrier: &impl Carrier,
    targets: &[Target],
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let due = sqlx::query_as::<_, Due>(
        "SELECT d.id, d.target, d.recipient, d.status, d.attempts, d.user_id, d.shipment_id,
                r.id AS run_id,
                (r.id IS NOT NULL AND u.status = 'active'
                 AND (u.organization_id IS NULL OR o.status = 'active')) AS wanted,
                u.organization_id, p.code AS task, p.name AS title, s.request_type AS request,
                s.created_at AS started_at, j.completed_at AS finished_at, t.result
           FROM run_deliveries d
           JOIN shipments s ON s.id = d.shipment_id
           JOIN providers p ON p.id = s.provider_id
           JOIN users u ON u.id = d.user_id
           LEFT JOIN organizations o ON o.id = u.organization_id
           LEFT JOIN tracking_requests r ON r.shipment_id = s.id AND r.user_id = d.user_id
                                        AND r.status = 'active'
           JOIN LATERAL (SELECT * FROM tracking_jobs j WHERE j.shipment_id = s.id
                          ORDER BY j.created_at DESC, j.id DESC LIMIT 1) j ON true
           LEFT JOIN task_results t ON t.job_id = j.id
          WHERE d.target = ANY($3)
            -- One webhook call at a time for each organization.
            AND (d.target <> 'webhook' OR d.status = 'sending' OR NOT EXISTS (
                 SELECT 1 FROM run_deliveries x JOIN users xu ON xu.id = x.user_id
                  WHERE x.target = 'webhook' AND x.status = 'sending'
                    AND xu.organization_id = u.organization_id))
            AND ((d.status = 'waiting' AND d.next_attempt_at <= clock_timestamp()
                 AND j.status IN ('COMPLETED', 'FAILED', 'CANCELLED', 'EXPIRED'))
             OR (d.status = 'sending'
                 AND d.sending_since < clock_timestamp() - $2 * interval '1 second'))
          ORDER BY d.next_attempt_at
          LIMIT $1
          FOR UPDATE OF d SKIP LOCKED",
    )
    .bind(1_i64)
    .bind(STALE_S)
    .bind(targets.iter().map(|t| t.name()).collect::<Vec<_>>())
    .fetch_all(&mut *tx)
    .await?;
    let mut ready = Vec::new();
    for d in &due {
        let target = Target::ALL
            .into_iter()
            .find(|t| t.name() == d.target)
            .unwrap_or(Target::Folder);
        let stale = d.status == "sending";
        if stale && target != Target::Folder {
            settle(
                &mut tx,
                d.id,
                d.attempts,
                &Outcome::Uncertain("the Engine stopped before it recorded the answer".into()),
            )
            .await?;
            continue;
        }
        // What cannot be sent is settled now, without a try.
        let refused = if d.run_id.is_none() || !d.wanted {
            Some("the run was removed".to_string())
        } else if d.result.is_none() {
            Some("the run gave no result".to_string())
        } else {
            allowed(
                &mut tx,
                settings,
                d.user_id,
                &Wanted {
                    target,
                    to: d.recipient.clone(),
                },
            )
            .await?
            .err()
        };
        if let (Some(why), false) = (&refused, stale) {
            drop_one(&mut tx, d.id, why).await?;
            continue;
        }
        let files = sqlx::query_as::<_, ParcelFile>(
            "SELECT name, container, generated, sha256, content IS NULL AS deleted,
                    CASE WHEN $2::bigint IS NULL OR sum(size) OVER () <= $2 THEN content END AS content
               FROM task_files
              WHERE shipment_id = $1 AND accepted_at IS NOT NULL ORDER BY artifact",
        )
        .bind(d.shipment_id)
        .bind((target == Target::Webhook).then_some(WEBHOOK_CONTENT as i64))
        .fetch_all(&mut *tx)
        .await?;
        if files.iter().any(|f| f.deleted) && !stale {
            drop_one(&mut tx, d.id, "its files were deleted").await?;
            continue;
        }
        let webhook = match (target, d.organization_id, secrets) {
            (Target::Webhook, Some(organization), Some(store)) => {
                webhooks::address_and_secret(&mut tx, store.master(), organization).await?
            }
            _ => None,
        };
        sqlx::query(
            "UPDATE run_deliveries SET status = 'sending', sending_since = clock_timestamp(),
                    attempts = attempts + 1
              WHERE id = $1",
        )
        .bind(d.id)
        .execute(&mut *tx)
        .await?;
        let parcel = Parcel {
            delivery_id: d.id,
            run_id: d.run_id.unwrap_or_default(),
            organization_id: d.organization_id,
            task: d.task.clone(),
            title: d.title.clone(),
            request: d.request.clone(),
            started_at: d.started_at,
            finished_at: d.finished_at,
            result: d.result.clone().unwrap_or(Value::Null),
            files,
        };
        ready.push((
            d.id,
            d.attempts + 1,
            target,
            d.recipient.clone(),
            webhook,
            parcel,
            stale,
            refused,
        ));
    }
    // The intent is there before anything leaves.
    tx.commit().await?;

    let outcomes = futures_util::future::join_all(ready.iter().map(
        |(_, _, target, recipient, webhook, parcel, stale, refused)| async move {
            if *stale {
                match carrier.look(*target, parcel).await {
                    // Proven missing: written once more below, unless it may not be any more.
                    Some(Outcome::NotSent(_)) | None => {
                        if let Some(why) = refused {
                            return Outcome::Refused(why.clone());
                        }
                    }
                    Some(found) => return found,
                }
            }
            tokio::time::timeout(
                SEND_BUDGET,
                carrier.hand_over(*target, recipient.as_deref(), webhook.clone(), parcel),
            )
            .await
            .unwrap_or_else(|_| Outcome::Uncertain("it took too long".into()))
        },
    ))
    .await;
    for ((id, tries, ..), outcome) in ready.iter().zip(outcomes) {
        // What was sent must be written down: a database that is away for a moment is waited for.
        for wait_s in [1, 5, 20, 0] {
            let written = async {
                let mut conn = pool.acquire().await?;
                settle(&mut conn, *id, *tries, &outcome).await
            };
            match written.await {
                Ok(()) => break,
                Err(error) if wait_s == 0 => return Err(error),
                Err(error) => {
                    tracing::warn!(%error, delivery = %id, "a receipt is not written yet")
                }
            }
            tokio::time::sleep(Duration::from_secs(wait_s)).await;
        }
    }
    Ok(!due.is_empty())
}

async fn drop_one(conn: &mut PgConnection, id: Uuid, why: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE run_deliveries SET status = 'dropped', last_error = left($2, 300),
                settled_at = clock_timestamp() WHERE id = $1",
    )
    .bind(id)
    .bind(why)
    .execute(conn)
    .await?;
    Ok(())
}

/// Writes how try number `tries` ended, if it is still that try's to write.
async fn settle(
    conn: &mut PgConnection,
    id: Uuid,
    tries: i32,
    outcome: &Outcome,
) -> Result<(), sqlx::Error> {
    let (status, receipt, error) = match outcome {
        Outcome::Sent(receipt) => ("sent", Some(receipt), None),
        Outcome::NotSent(why) if tries < MAX_TRIES => ("waiting", None, Some(why)),
        Outcome::NotSent(why) | Outcome::Refused(why) => ("failed", None, Some(why)),
        Outcome::Uncertain(why) => ("uncertain", None, Some(why)),
    };
    if let Some(error) = error {
        tracing::warn!(delivery = %id, tries, status, %error, "result not delivered");
    }
    sqlx::query(
        "UPDATE run_deliveries SET status = $2, receipt = $3, last_error = left($4, 300),
                sending_since = NULL,
                settled_at = CASE WHEN $2 <> 'waiting' THEN clock_timestamp() END,
                next_attempt_at = clock_timestamp() + $5 * interval '1 second'
          WHERE id = $1 AND status = 'sending' AND attempts = $6",
    )
    .bind(id)
    .bind(status)
    .bind(receipt)
    .bind(error)
    .bind(webhooks::backoff(tries))
    .bind(tries)
    .execute(conn)
    .await?;
    Ok(())
}

/// Delivers until shutdown.
pub async fn run_loop(
    pool: PgPool,
    secrets: Option<Arc<PgSecretStore>>,
    settings: Settings,
    shutdown: CancellationToken,
) {
    let carriers = Carriers {
        settings: settings.clone(),
        http: webhooks::HttpSender::default(),
    };
    let one = |targets: &'static [Target]| {
        let (pool, secrets, settings, carriers, shutdown) =
            (&pool, &secrets, &settings, &carriers, &shutdown);
        async move {
            while !shutdown.is_cancelled() {
                match deliver_one(pool, secrets.as_deref(), settings, carriers, targets).await {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => tracing::error!(%error, "delivering results failed"),
                }
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        }
    };
    tokio::join!(
        one(&[Target::Folder]),
        one(&[Target::Email]),
        futures_util::future::join_all((0..WEBHOOKS).map(|_| one(&[Target::Webhook]))),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parcel(sizes: &[usize]) -> Parcel {
        Parcel {
            delivery_id: Uuid::now_v7(),
            run_id: Uuid::now_v7(),
            organization_id: None,
            task: "demo_desk".into(),
            title: "Demo Desk".into(),
            request: "report".into(),
            started_at: Timestamp::now(),
            finished_at: None,
            result: json!({ "total": 4 }),
            files: sizes
                .iter()
                .map(|size| ParcelFile {
                    name: "report.csv".into(),
                    container: "csv".into(),
                    generated: false,
                    sha256: vec![1; 32],
                    deleted: false,
                    content: Some(vec![b'a'; *size]),
                })
                .collect(),
        }
    }

    #[test]
    fn a_webhook_gets_the_files_unless_they_are_too_large_and_can_check_who_sent_them() {
        let url: reqwest::Url = "https://hooks.example.com/x".parse().unwrap();
        let call = webhook_call(url.clone(), b"secret", &parcel(&[3]));
        let body: Value = serde_json::from_slice(&call.body).unwrap();
        assert_eq!(body["event"], "run.finished");
        assert_eq!(body["files"][0]["content"], "YWFh");
        assert_eq!(
            call.signature,
            webhooks::signature(b"secret", call.timestamp, &call.body)
        );
        let large = webhook_call(url, b"secret", &parcel(&[WEBHOOK_CONTENT, 1]));
        let body: Value = serde_json::from_slice(&large.body).unwrap();
        assert_eq!(body["files"][0]["content"], Value::Null);
        assert_eq!(body["files"][1]["sha256"], json!("01".repeat(32)));
    }

    #[test]
    fn an_error_behind_the_receiver_is_never_followed_by_a_second_call() {
        for (status, sent, again) in [
            (200, true, false),
            (204, true, false),
            (302, false, true),
            (404, false, true),
            (503, false, true),
            (500, false, false),
            (502, false, false),
            (504, false, false),
        ] {
            let outcome = answered(status, Uuid::nil());
            assert_eq!(matches!(outcome, Outcome::Sent(_)), sent, "{status}");
            assert_eq!(matches!(outcome, Outcome::NotSent(_)), again, "{status}");
        }
    }

    #[test]
    fn files_of_one_name_are_told_apart() {
        let two = parcel(&[1, 2]);
        let names: Vec<String> = two.named().into_iter().map(|(name, _)| name).collect();
        assert_eq!(names.len(), 2);
        assert_ne!(names[0], names[1]);
    }
}
