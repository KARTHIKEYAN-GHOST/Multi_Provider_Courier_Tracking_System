//! Human interventions: a lookup that stops for a one-time code, a CAPTCHA answer, a login or
//! a session (Review_1 part 2), and the AI build asking a person the same (`ask`).
//!
//! 1. The worker reports `job.intervention_required`. The job leaves PROCESSING for
//!    WAITING_FOR_CAPTCHA (a CAPTCHA) or WAITING_FOR_OTP (anything else a person types) and a
//!    challenge row is created. It belongs to the organization whose login the lookup uses
//!    (none: the platform's). Nothing is held open while waiting: the worker has saved its
//!    session and moved on.
//! 2. A platform admin, an admin of that organization, or the user whose lookup it is answers
//!    through the public API: one text value, or a JSON object of the fields asked for. The
//!    answer is stored encrypted, the job goes back to QUEUED (same attempt) and `job.resume`
//!    is sent. The answer is not in the message.
//! 3. The worker fetches the answer over the internal API — allowed only for that job and
//!    attempt while it is in flight — and continues. A result closes the attempt as usual;
//!    another challenge (wrong code) starts at 1 again, up to the provider's `max_challenges`.
//! 4. A challenge nobody answers in time ends the job as EXPIRED.
//!
//! The answer is deleted as soon as the lookup has gone on with it or the challenge is over.

use crate::timestamp::Timestamp;
use base64::Engine as _;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use time::Duration;
use uuid::Uuid;

use super::close_attempt::{ClosedBy, Closure, RetryPolicy, close_attempt};
use super::credentials::{Audit, audit};
use super::crypto::{MasterKey, Sealed};
use super::events::{Handled, count_execution, lock_job_attempt};
use super::worker_tokens::WorkerIdentity;
use crate::db;
use crate::domain::ErrorClass;
use crate::messaging::{
    contracts::{Envelope, InterventionRequired, JOB_RESUME, JobTrack},
    outbox, routing,
};

/// Wrong-format answers tolerated per challenge before it stops accepting any.
pub const MAX_SUBMIT_FAILURES: i32 = 5;
/// What a closed challenge no longer needs: the stored answer and the CAPTCHA picture.
/// Wrong CAPTCHA answers a requester may give at one courier within an hour on the platform's
/// login before its challenges go to the platform admins only (review of Phase 9).
pub const MAX_REQUESTER_WRONG_CAPTCHAS: i64 = 3;
/// Wrong picture answers by everyone at one courier within an hour after which its pictures
/// go to the platform admins (review, 2026-12-10).
pub const MAX_WRONG_CAPTCHAS_AT_A_COURIER: i64 = 10;
/// Wrong one-time codes one requester may give at one courier within an hour on the
/// platform's login before its codes go to the platform admins only (security review,
/// 2026-12-10): many requests by one user could otherwise get the platform's single account
/// locked at the courier for everyone.
pub const MAX_REQUESTER_WRONG_CODES: i64 = 3;
/// Wrong one-time codes all requesters together may give at one courier within an hour on the
/// platform's login before its codes go to the platform admins only (the same review).
pub const MAX_WRONG_CODES_AT_A_COURIER: i64 = 10;

const WIPE: &str = "wrapped_key = NULL, key_nonce = NULL, ciphertext = NULL, nonce = NULL, \
     key_version = NULL, image = NULL, image_content_type = NULL";

pub(crate) fn binding(intervention_id: Uuid, job_id: Uuid) -> Vec<u8> {
    format!("intervention:{intervention_id}:job:{job_id}").into_bytes()
}

/// What an answer to a question of the AI build is bound to: it opens for that task only.
pub(crate) fn build_binding(intervention_id: Uuid, task_id: Uuid) -> Vec<u8> {
    format!("intervention:{intervention_id}:repair:{task_id}").into_bytes()
}

/// Ends every open challenge of a job with the given status and deletes any stored answer.
pub(crate) async fn close_open(
    conn: &mut PgConnection,
    job_id: Uuid,
    status: &'static str,
) -> Result<u64, sqlx::Error> {
    // WIPE and the statuses are constants of this module, never caller input.
    let sql = format!(
        "UPDATE human_interventions SET status = $2, closed_at = clock_timestamp(), {WIPE}
         WHERE job_id = $1 AND status IN ('pending', 'answered')"
    );
    Ok(sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(job_id)
        .bind(status)
        .execute(conn)
        .await?
        .rows_affected())
}

// ----------------------------------------------------------------------------- the worker asks

#[derive(sqlx::FromRow)]
struct OpenJob {
    challenge_count: i32,
    max_challenges: i32,
    intervention_ttl_s: i32,
    access_scope: String,
    initiated_by: Option<Uuid>,
    initiator_organization: Option<Uuid>,
    wants_details: bool,
}

/// Handles `job.intervention_required`. Idempotent and order-independent like the other
/// event handlers: it only acts on the job's current attempt while that attempt is running.
pub(crate) async fn on_intervention_required(
    conn: &mut PgConnection,
    envelope: &Envelope<InterventionRequired>,
    policy: RetryPolicy,
) -> Result<Handled, sqlx::Error> {
    let p = &envelope.payload;
    if !lock_job_attempt(conn, p.job_id, p.attempt).await? {
        return Ok(Handled::Rejected("unknown job or attempt".into()));
    }
    // What a login, relogin or session asks for; the contract check let only good ones in.
    let fields = match &p.fields {
        Some(fields) if super::answers::takes_fields(&p.kind) => {
            match super::answers::check_fields(fields) {
                Ok(fields) => Some(json!(fields)),
                Err(problem) => return Ok(Handled::Rejected(format!("payload.fields: {problem}"))),
            }
        }
        None if !super::answers::takes_fields(&p.kind) => None,
        _ => {
            return Ok(Handled::Rejected(
                "payload.fields: do not fit the kind".into(),
            ));
        }
    };
    let image = match &p.image {
        Some(image) => match base64::engine::general_purpose::STANDARD.decode(&image.data) {
            Ok(bytes) => Some((image.content_type.as_str(), bytes)),
            Err(_) => {
                return Ok(Handled::Rejected(
                    "payload.image: data is not base64".into(),
                ));
            }
        },
        None => None,
    };

    // The execution that asked is over. Recorded once; a repeated report changes nothing.
    let recorded: Option<bool> = sqlx::query_scalar(
        "INSERT INTO adapter_execution_logs
             (execution_id, job_id, attempt, worker_id, adapter_version, delivery_count,
              started_at, finished_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (execution_id) DO UPDATE SET
             finished_at = EXCLUDED.finished_at,
             started_at = COALESCE(adapter_execution_logs.started_at, EXCLUDED.started_at)
         WHERE adapter_execution_logs.finished_at IS NULL
           AND adapter_execution_logs.job_id = EXCLUDED.job_id
           AND adapter_execution_logs.attempt = EXCLUDED.attempt
         RETURNING (xmax = 0)",
    )
    .bind(p.execution_id)
    .bind(p.job_id)
    .bind(p.attempt)
    .bind(&p.worker_id)
    .bind(&p.adapter_version)
    .bind(p.delivery_count)
    .bind(p.started_at)
    .bind(p.finished_at)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(inserted) = recorded else {
        // Another job's or attempt's execution is not touched (bug fixes 6c); this one's
        // repeated report changes nothing.
        let owner: (Uuid, i32) = sqlx::query_as(
            "SELECT job_id, attempt FROM adapter_execution_logs WHERE execution_id = $1",
        )
        .bind(p.execution_id)
        .fetch_one(&mut *conn)
        .await?;
        if owner != (p.job_id, p.attempt) {
            return Ok(Handled::Rejected(
                "the execution belongs to another job or attempt".into(),
            ));
        }
        return Ok(Handled::Processed);
    };
    if inserted {
        count_execution(conn, p.job_id, p.attempt).await?;
    }

    let job = sqlx::query_as::<_, OpenJob>(
        "SELECT j.challenge_count, p.max_challenges, p.intervention_ttl_s, s.access_scope,
                j.initiated_by, u.organization_id AS initiator_organization, j.wants_details
         FROM tracking_jobs j
         JOIN shipments s ON s.id = j.shipment_id
         JOIN providers p ON p.id = s.provider_id
         LEFT JOIN users u ON u.id = j.initiated_by
         WHERE j.id = $1 AND j.attempt = $2 AND j.status IN ('QUEUED', 'PROCESSING')
           -- Not a job whose result the operator holds (DAF Phase 5).
           AND NOT EXISTS (SELECT 1 FROM daf_holds h WHERE h.job_id = j.id AND h.state = 'held')
         FOR UPDATE OF j",
    )
    .bind(p.job_id)
    .bind(p.attempt)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(job) = job else {
        // The attempt is closed, or already waiting for another execution's challenge.
        set_disposition(conn, p.execution_id, "stale").await?;
        return Ok(Handled::Processed);
    };

    // A challenge that follows an answered one means the provider refused that answer.
    close_open(conn, p.job_id, "rejected").await?;
    // The courier replied to the answers handed out before it (DAF 09 §3.4).
    super::journal::complete_open(conn, p.job_id, "challenge_shown").await?;

    if job.challenge_count >= job.max_challenges {
        let closure = Closure::Failed {
            class: ErrorClass::ChallengeLimitExceeded,
            message: "the provider kept asking for a code or CAPTCHA; the limit for one job is reached",
            retryable: false,
            retry_after_ms: None,
            closed_by: ClosedBy::Result,
            execution_id: Some(p.execution_id),
        };
        close_attempt(conn, p.job_id, p.attempt, &closure, policy).await?;
        set_disposition(conn, p.execution_id, "accepted").await?;
        return Ok(Handled::Processed);
    }

    let wait_s = p
        .expires_in_s
        .map_or(job.intervention_ttl_s, |s| s.min(job.intervention_ttl_s));
    let status = if p.kind == "captcha" {
        "WAITING_FOR_CAPTCHA"
    } else {
        "WAITING_FOR_OTP"
    };
    // Whose login it is: the organization's own (its scope), or the platform's (public). The
    // user whose lookup hit it may answer only a challenge on their own organization's login:
    // the platform's login is answered by platform admins (its codes go to the platform).
    let organization = db::providers::scope_organization(&job.access_scope);
    // A CAPTCHA on the platform's login holds no secret of the platform: the user whose own
    // lookup raised it may answer it too (Phase 9, A20). So may a one-time code (2026-12-09,
    // the owner): a courier sends it to the phone or email registered for the shipment, which
    // is the customer's, and the user types it like a picture check; its wrong answers are
    // bounded by the job's `max_challenges` only. A login, relogin or session on the
    // platform's own account stays with platform admins: the user must never learn the
    // service's password.
    // In a lookup the person started for the more a courier shows after their own details
    // (2026-12-10, the owner: Delhivery after the mobile number given at booking and a code
    // sent there), every session question is theirs, a password for their own account at the
    // courier too: it is used for that lookup only (which never gets the platform's login),
    // stored encrypted like every answer, and never kept as a login. In any other lookup a
    // session question stays with the platform admins (review: it may be about the platform's
    // account).
    let customers_details = p.kind == "session" && job.wants_details;
    let mut requester = job.initiated_by.filter(|_| {
        (organization.is_some() && job.initiator_organization == organization)
            || (organization.is_none() && (requester_kind(&p.kind) || customers_details))
    });
    // A one-time code goes to the customer's phone, which the staff never see: within one job
    // its requester keeps answering up to the job's `max_challenges` (checked above;
    // 2026-12-09). A requester who misread a picture gets the next one (2026-12-10, the owner:
    // a wrong answer sent the new picture to the staff). Each wrong answer counts against the
    // platform's account at the courier, which may lock it for everyone (review of Phase 9):
    // across jobs the wrong answers at the courier are capped per requester and for everyone
    // (security reviews, 2026-12-10); past a cap the platform admins answer instead, and the
    // request says so.
    // A run of a task that asks for its sign-in (DAF Phase 13) uses the person's own account, or
    // the login their own organization stored (DAF Phase 18), never the platform's: every
    // question is theirs, a sign-in too.
    let (is_run, own_run): (bool, bool) = sqlx::query_as(
        "SELECT s.inputs IS NOT NULL, s.inputs IS NOT NULL AND NOT p.requires_credential
           FROM tracking_jobs j
           JOIN shipments s ON s.id = j.shipment_id
           JOIN providers p ON p.id = s.provider_id
          WHERE j.id = $1",
    )
    .bind(p.job_id)
    .fetch_one(&mut *conn)
    .await?;
    if own_run {
        requester = job.initiated_by;
    }
    if organization.is_none()
        && !own_run
        && let Some((mine, everyone)) = match p.kind.as_str() {
            "otp" => Some((MAX_REQUESTER_WRONG_CODES, MAX_WRONG_CODES_AT_A_COURIER)),
            "captcha" => Some((
                MAX_REQUESTER_WRONG_CAPTCHAS,
                MAX_WRONG_CAPTCHAS_AT_A_COURIER,
            )),
            _ => None,
        }
        && let Some(user) = requester
    {
        let wrong: (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE h.answered_by = $1), count(*)
               FROM human_interventions h
               JOIN tracking_jobs j ON j.id = h.job_id
               JOIN shipments s ON s.id = j.shipment_id
              WHERE h.kind = $3 AND h.status = 'rejected'
                AND h.organization_id IS NULL
                AND h.answered_at > clock_timestamp() - interval '1 hour'
                AND s.provider_id = (SELECT provider_id FROM shipments
                                      WHERE id = (SELECT shipment_id FROM tracking_jobs
                                                   WHERE id = $2))",
        )
        .bind(user)
        .bind(p.job_id)
        .bind(&p.kind)
        .fetch_one(&mut *conn)
        .await?;
        if wrong.0 >= mine || wrong.1 >= everyone {
            if is_run {
                // Nobody else answers a run's question: it ends, and its user is told.
                let closure = Closure::Failed {
                    class: ErrorClass::ChallengeLimitExceeded,
                    message: "too many wrong answers were given here in the last hour; try again later",
                    retryable: false,
                    retry_after_ms: None,
                    closed_by: ClosedBy::Result,
                    execution_id: Some(p.execution_id),
                };
                close_attempt(conn, p.job_id, p.attempt, &closure, policy).await?;
                set_disposition(conn, p.execution_id, "accepted").await?;
                return Ok(Handled::Processed);
            }
            requester = None;
        }
    }
    let expires_at: Timestamp = sqlx::query_scalar(
        "UPDATE tracking_jobs SET
             status = $2::text::execution_status,
             intervention_deadline_at = clock_timestamp() + $3 * interval '1 second',
             execution_deadline_at = NULL,
             challenge_count = challenge_count + 1,
             updated_at = clock_timestamp()
         WHERE id = $1
         RETURNING intervention_deadline_at",
    )
    .bind(p.job_id)
    .bind(status)
    .bind(wait_s)
    .fetch_one(&mut *conn)
    .await?;

    sqlx::query(
        "INSERT INTO human_interventions
             (id, job_id, attempt, sequence, kind, prompt, image_content_type, image, response_format,
              session_ref, execution_id, expires_at, answer_fields, organization_id, requester_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
    )
    .bind(Uuid::now_v7())
    .bind(p.job_id)
    .bind(p.attempt)
    .bind(job.challenge_count + 1)
    .bind(&p.kind)
    .bind(&p.prompt)
    .bind(image.as_ref().map(|(content_type, _)| *content_type))
    .bind(image.as_ref().map(|(_, bytes)| bytes.as_slice()))
    .bind(p.response_format.as_ref().map(|f| json!(f)))
    .bind(p.session_ref)
    .bind(p.execution_id)
    .bind(expires_at)
    .bind(&fields)
    .bind(organization)
    .bind(requester)
    .execute(&mut *conn)
    .await?;
    if is_run && p.kind == "login" {
        remember_login_fields(conn, p.job_id, fields.as_ref()).await?;
    }
    set_disposition(conn, p.execution_id, "suspended").await?;
    Ok(Handled::Processed)
}

/// `credentials::validate_secret` takes as many.
const MAX_LOGIN_FIELDS: usize = 20;

/// What a general task's site wants at a sign-in (DAF Phase 18): the values' names, so that an
/// organization's admin can store them once and later runs need not ask. Never a label or the
/// prompt: the adapter wrote those for one person's run.
async fn remember_login_fields(
    conn: &mut PgConnection,
    job_id: Uuid,
    fields: Option<&Value>,
) -> Result<(), sqlx::Error> {
    let names: Vec<Value> = fields
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|f| json!({ "name": f["name"], "secret": f["secret"] != json!(false) }))
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    let known: Option<(Uuid, Option<Value>)> = sqlx::query_as(
        "SELECT p.id, p.login_fields
           FROM tracking_jobs j
           JOIN shipments s ON s.id = j.shipment_id
           JOIN providers p ON p.id = s.provider_id
          WHERE j.id = $1 AND p.kind = 'task' AND NOT p.requires_credential",
    )
    .bind(job_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((provider_id, known)) = known else {
        return Ok(());
    };
    // A sign-in on two pages asks twice: what an earlier question named stays known.
    let before = known.as_ref().and_then(Value::as_array);
    let mut all: Vec<Value> = before
        .into_iter()
        .flatten()
        .filter(|old| !names.iter().any(|new| new["name"] == old["name"]))
        .cloned()
        .collect();
    all.extend(names);
    // As many values as a stored login may have; the oldest go first.
    let surplus = all.len().saturating_sub(MAX_LOGIN_FIELDS);
    all.drain(..surplus);
    let same = before.is_some_and(|before| {
        before.len() == all.len() && all.iter().all(|field| before.contains(field))
    });
    if same {
        return Ok(());
    }
    sqlx::query("UPDATE providers SET login_fields = $2 WHERE id = $1")
        .bind(provider_id)
        .bind(Value::Array(all))
        .execute(conn)
        .await?;
    Ok(())
}

async fn set_disposition(
    conn: &mut PgConnection,
    execution_id: Uuid,
    disposition: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE adapter_execution_logs SET disposition = $2::text::execution_disposition
         WHERE execution_id = $1 AND disposition = 'incomplete'",
    )
    .bind(execution_id)
    .bind(disposition)
    .execute(conn)
    .await?;
    Ok(())
}

/// The kinds of challenge on the platform's own login that the user whose lookup raised it may
/// answer: a picture check and a one-time code (2026-12-09). Never a login, relogin or session:
/// those would show the platform's account to the user.
pub fn requester_kind(kind: &str) -> bool {
    matches!(kind, "captcha" | "otp")
}

// ----------------------------------------------------------------------------- the user answers

/// A challenge as a person who may answer it sees it. No job, shipment or session identifiers.
#[derive(Debug, sqlx::FromRow)]
pub struct InterventionRow {
    pub id: Uuid,
    pub kind: String,
    pub prompt: String,
    pub status: String,
    pub response_format: Option<Value>,
    /// What a login, relogin or session asks for.
    pub fields: Option<Value>,
    pub has_image: bool,
    pub expires_at: Timestamp,
    pub created_at: Timestamp,
    pub provider_code: String,
    /// None for a question of the AI build.
    pub tracking_number: Option<String>,
    /// The question of a general task's run (DAF Phase 13): `request_id` is the run's id.
    pub is_run: bool,
    /// `lookup` or `build`.
    pub purpose: String,
    /// The caller's own active request the challenge waits on behalf of (2026-12-09: after an
    /// answer, `courier answer` waits for that request's result): one on the lookup's
    /// shipment, or for a build's question one on the courier being built. None when the
    /// caller has none (an admin answering for someone else).
    pub request_id: Option<Uuid>,
}

/// Who sees and answers a challenge (`i`), for the user `$1`: a platform admin every one; an
/// organization's admin those on the organization's own login; a user those their own lookup
/// hit on the organization's login (Review_1 part 2), and the questions a first build of a
/// courier asks them (2026-12-09, `ask`). Inactive users none.
///
/// A run of a general task (DAF Phase 13) is its user's alone: the person who asked answers,
/// and nobody else sees the question. Staff see one only when it is not for that person (a
/// sign-in of the platform's own account).
macro_rules! visible_to_caller {
    () => {
        "EXISTS (SELECT 1 FROM users u WHERE u.id = $1 AND u.status = 'active'
                   AND (i.requester_id IS NULL OR i.requester_id = u.id
                        OR NOT EXISTS (SELECT 1 FROM tracking_jobs vj
                                         JOIN shipments vs ON vs.id = vj.shipment_id
                                        WHERE vj.id = i.job_id AND vs.inputs IS NOT NULL)
                           -- Nor does anybody else see what a task they asked for, or its
                           -- repair, asks them while it is built (DAF Phase 14).
                           AND NOT EXISTS (SELECT 1 FROM repair_tasks vt
                                            WHERE vt.id = i.repair_task_id
                                              AND vt.task_request_id IS NOT NULL))
                   AND (u.role = 'admin'
                        OR (i.requester_id = u.id
                            AND EXISTS (SELECT 1 FROM tracking_jobs vj
                                          JOIN shipments vs ON vs.id = vj.shipment_id
                                         WHERE vj.id = i.job_id AND vs.inputs IS NOT NULL))
                        OR (i.organization_id IS NOT NULL AND i.organization_id = u.organization_id
                            AND (u.role = 'org_admin' OR i.requester_id = u.id))
                        -- A public CAPTCHA or one-time code: the user whose lookup raised it
                        -- (A20; the code since 2026-12-09); and a question for the customer's
                        -- own details (a session asking only for shown values, 2026-12-10).
                        OR (i.organization_id IS NULL AND i.kind IN ('captcha', 'otp', 'session')
                            AND i.requester_id = u.id)
                        -- A first build's question to the requester of no organization.
                        OR (i.organization_id IS NULL AND i.repair_task_id IS NOT NULL
                            AND i.requester_id = u.id)))"
    };
}

macro_rules! intervention_select {
    () => {
        concat!(
            "SELECT i.id, i.kind, i.prompt,
                CASE WHEN i.status = 'pending' AND i.expires_at <= clock_timestamp()
                     THEN 'expired' ELSE i.status END AS status,
                i.response_format, i.answer_fields AS fields, i.image IS NOT NULL AS has_image,
                i.expires_at, i.created_at,
                COALESCE(p.code, adapter_courier(t.adapter_key)) AS provider_code,
                s.tracking_number, COALESCE(s.inputs IS NOT NULL, false) AS is_run,
                CASE WHEN i.repair_task_id IS NULL THEN 'lookup' ELSE 'build' END AS purpose,
                CASE WHEN i.job_id IS NOT NULL THEN
                    (SELECT mr.id FROM tracking_requests mr
                      WHERE mr.shipment_id = j.shipment_id AND mr.user_id = $1
                        AND mr.status = 'active'
                      ORDER BY mr.created_at DESC, mr.id DESC LIMIT 1)
                -- A task being built or repaired waits for nobody's run (DAF Phase 14).
                WHEN t.task_request_id IS NOT NULL THEN NULL
                ELSE
                    (SELECT mr.id FROM tracking_requests mr
                       JOIN shipments ms ON ms.id = mr.shipment_id
                       JOIN providers mp ON mp.id = ms.provider_id
                      WHERE mp.code = adapter_courier(t.adapter_key) AND mr.user_id = $1
                        AND mr.status = 'active' AND ms.archived_at IS NULL
                      ORDER BY mr.created_at DESC, mr.id DESC LIMIT 1)
                END AS request_id
         FROM human_interventions i
         LEFT JOIN tracking_jobs j ON j.id = i.job_id
         LEFT JOIN shipments s ON s.id = j.shipment_id
         LEFT JOIN providers p ON p.id = s.provider_id
         LEFT JOIN repair_tasks t ON t.id = i.repair_task_id
         WHERE ",
            visible_to_caller!()
        )
    };
}

/// Every challenge the caller may answer that still waits, oldest first.
/// At most `limit`, after the challenge `after` (the last of the previous page; bug fixes 4c4).
pub async fn list_pending(
    pool: &PgPool,
    user_id: Uuid,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<InterventionRow>, sqlx::Error> {
    sqlx::query_as::<_, InterventionRow>(concat!(
        intervention_select!(),
        " AND i.status = 'pending' AND i.expires_at > clock_timestamp()
          AND ($2::uuid IS NULL
               OR (i.created_at, i.id) > (SELECT c.created_at, c.id FROM human_interventions c
                                           WHERE c.id = $2))
          ORDER BY i.created_at, i.id LIMIT $3"
    ))
    .bind(user_id)
    .bind(after)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// The challenges that wait for an answer on one tracking request's behalf (2026-12-09: the
/// owner gave `courier answer` the request's id, as `courier track` shows it, not the
/// challenge's): those of the lookups of its shipment `shipment_id`, and the questions of a
/// build or repair of its courier. Returns the ones the caller `user_id` may answer, oldest
/// first, and how many others wait on the platform's own login, that only the service's staff
/// may answer. Another organization's challenges are never counted: a public shipment is
/// shared between organizations, and neither their number nor their existence is the caller's
/// to know. The caller must be allowed to read the request; that is checked before.
pub async fn waiting_for_request(
    pool: &PgPool,
    user_id: Uuid,
    shipment_id: Uuid,
) -> Result<(Vec<InterventionRow>, i64), sqlx::Error> {
    let rows = sqlx::query_as::<_, InterventionRow>(concat!(
        intervention_select!(),
        " AND i.status = 'pending' AND i.expires_at > clock_timestamp()
          AND (j.shipment_id = $2
               OR (i.repair_task_id IS NOT NULL
                   AND adapter_courier(t.adapter_key) = (SELECT rp.code FROM shipments rs
                                                           JOIN providers rp ON rp.id = rs.provider_id
                                                          WHERE rs.id = $2)))
          ORDER BY i.created_at, i.id LIMIT 50"
    ))
    .bind(user_id)
    .bind(shipment_id)
    .fetch_all(pool)
    .await?;
    // Those on the platform's own login (no organization) that the caller may not answer.
    let others: i64 = sqlx::query_scalar(concat!(
        "SELECT count(*) FROM human_interventions i
           LEFT JOIN tracking_jobs j ON j.id = i.job_id
           LEFT JOIN repair_tasks t ON t.id = i.repair_task_id
          WHERE i.status = 'pending' AND i.expires_at > clock_timestamp()
            AND i.organization_id IS NULL
            AND (j.shipment_id = $2
                 OR (i.repair_task_id IS NOT NULL
                     AND adapter_courier(t.adapter_key) = (SELECT rp.code FROM shipments rs
                                                             JOIN providers rp ON rp.id = rs.provider_id
                                                            WHERE rs.id = $2)))
            AND NOT ",
        visible_to_caller!()
    ))
    .bind(user_id)
    .bind(shipment_id)
    .fetch_one(pool)
    .await?;
    Ok((rows, others))
}

/// What the AI asks the caller while it works on what they asked for (DAF Phase 14).
pub async fn waiting_for_task_request(
    pool: &PgPool,
    user_id: Uuid,
    request_id: Uuid,
) -> Result<Vec<InterventionRow>, sqlx::Error> {
    sqlx::query_as::<_, InterventionRow>(concat!(
        intervention_select!(),
        " AND i.status = 'pending' AND i.expires_at > clock_timestamp()
          AND t.task_request_id = $2
          ORDER BY i.created_at, i.id LIMIT 50"
    ))
    .bind(user_id)
    .bind(request_id)
    .fetch_all(pool)
    .await
}

/// One challenge the caller may answer, in any state, with its picture if it has one.
pub async fn find(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
) -> Result<Option<(InterventionRow, Option<(String, Vec<u8>)>)>, sqlx::Error> {
    let Some(row) =
        sqlx::query_as::<_, InterventionRow>(concat!(intervention_select!(), " AND i.id = $2"))
            .bind(user_id)
            .bind(id)
            .fetch_optional(pool)
            .await?
    else {
        return Ok(None);
    };
    let image: Option<(Option<String>, Option<Vec<u8>>)> =
        sqlx::query_as("SELECT image_content_type, image FROM human_interventions WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    let image = match image {
        Some((Some(content_type), Some(bytes))) => Some((content_type, bytes)),
        _ => None,
    };
    Ok(Some((row, image)))
}

/// A person's answer: one text value (otp, captcha) or the values of the fields asked for
/// (login, relogin, session).
#[derive(Debug, Clone)]
pub enum Answer {
    Text(String),
    Fields(serde_json::Map<String, Value>),
}

impl Answer {
    /// The answer as stored (encrypted) and handed to the worker: the text itself, or the
    /// object as JSON.
    fn plaintext(&self) -> Vec<u8> {
        match self {
            Answer::Text(text) => text.as_bytes().to_vec(),
            Answer::Fields(fields) => serde_json::to_vec(fields).unwrap_or_default(),
        }
    }

    /// The stored answer of a challenge of `kind`, read back.
    fn from_plaintext(kind: &str, plain: Vec<u8>) -> Option<Answer> {
        if super::answers::takes_fields(kind) {
            match serde_json::from_slice::<Value>(&plain).ok()? {
                Value::Object(fields) => Some(Answer::Fields(fields)),
                _ => None,
            }
        } else {
            String::from_utf8(plain).ok().map(Answer::Text)
        }
    }

    /// How the internal API hands it over: `{"response": ...}` or `{"answer": {...}}`.
    pub fn to_json(&self) -> Value {
        match self {
            Answer::Text(text) => json!({ "response": text }),
            Answer::Fields(fields) => json!({ "answer": fields }),
        }
    }
}

/// Checks that the answer has the shape the challenge asks for, and fits it.
fn check_answer(
    kind: &str,
    answer: &Answer,
    response_format: Option<&Value>,
    fields: Option<&Value>,
) -> Result<(), &'static str> {
    match answer {
        Answer::Text(_) if super::answers::takes_fields(kind) => {
            Err("this challenge asks for several values: send them as \"answer\"")
        }
        Answer::Fields(_) if !super::answers::takes_fields(kind) => {
            Err("this challenge asks for one value: send it as \"response\"")
        }
        Answer::Text(text) => validate_response(text, response_format),
        Answer::Fields(values) => {
            let fields = fields
                .map(super::answers::check_fields)
                .transpose()?
                .ok_or("the challenge does not say what it asks for")?;
            super::answers::check_answer(values, &fields)
        }
    }
}

/// Records who answered which challenge (never the answer).
async fn audit_answer(
    conn: &mut PgConnection,
    user_id: Uuid,
    intervention_id: Uuid,
    job: Option<(Uuid, i32)>,
    repair_task_id: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    audit(
        conn,
        Audit {
            actor_type: "user",
            actor_id: Some(user_id.to_string()),
            action: "intervention.answered",
            job_id: job.map(|(id, _)| id),
            attempt: job.map(|(_, attempt)| attempt),
            details: Some(json!({
                "intervention_id": intervention_id, "repair_task_id": repair_task_id,
            })),
            ..Audit::default()
        },
    )
    .await
}

#[derive(Debug, thiserror::Error)]
pub enum SubmitError {
    #[error("intervention not found")]
    NotFound,
    #[error("the challenge has already been answered")]
    NotPending,
    #[error("the challenge is no longer open")]
    Expired,
    #[error("too many invalid answers")]
    TooManyAttempts,
    #[error("{0}")]
    Invalid(&'static str),
    /// The lookup cannot continue: its courier was switched off, or the courier refused the
    /// stored login meanwhile. The answer is not stored; the challenge expires as usual.
    #[error("{0}")]
    Unavailable(&'static str),
    /// The adapter is being repaired: the answer is not used, and the lookup is held for the
    /// repair and starts again by itself (bug fixes 4c3).
    #[error(
        "the courier's adapter is being repaired; the lookup starts again by itself once the repair is done"
    )]
    HeldForRepair,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Checks an answer against what the adapter said a valid one looks like. This only refuses
/// what cannot be right; whether it IS right is for the provider to say.
pub fn validate_response(response: &str, format: Option<&Value>) -> Result<(), &'static str> {
    let length = response.chars().count();
    if length == 0 {
        return Err("the answer is empty");
    }
    if length > 64 || response.chars().any(char::is_control) {
        return Err("the answer is too long or contains control characters");
    }
    let Some(format) = format else {
        return Ok(());
    };
    let bound = |key: &str, default: usize| {
        format
            .get(key)
            .and_then(Value::as_u64)
            .map_or(default, |n| n as usize)
    };
    if length < bound("min_length", 1) || length > bound("max_length", 64) {
        return Err("the answer does not have the expected length");
    }
    let fits = match format.get("charset").and_then(Value::as_str) {
        Some("digits") => response.bytes().all(|c| c.is_ascii_digit()),
        Some("alphanumeric") => response.bytes().all(|c| c.is_ascii_alphanumeric()),
        _ => true,
    };
    if fits {
        Ok(())
    } else {
        Err("the answer contains characters that cannot be part of it")
    }
}

#[derive(sqlx::FromRow)]
struct WaitingJob {
    status: String,
    attempt: i32,
    adapter_id: Uuid,
    correlation_id: Uuid,
    tracking_number: String,
    shipment_id: Uuid,
}

#[derive(sqlx::FromRow)]
struct Challenge {
    attempt: Option<i32>,
    kind: String,
    status: String,
    overdue: bool,
    response_format: Option<Value>,
    fields: Option<Value>,
    submit_failures: i32,
    session_ref: Option<Uuid>,
}

/// Counts an answer that cannot be right, and refuses it.
async fn refuse_answer(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    intervention_id: Uuid,
    problem: &'static str,
) -> Result<(), SubmitError> {
    sqlx::query(
        "UPDATE human_interventions SET submit_failures = submit_failures + 1 WHERE id = $1",
    )
    .bind(intervention_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Err(SubmitError::Invalid(problem))
}

/// Stores the person's answer and sends the lookup on its way (or leaves it for the AI build
/// that asked). One answer per challenge: a second submission is refused.
pub async fn submit(
    pool: &PgPool,
    master: &MasterKey,
    user_id: Uuid,
    intervention_id: Uuid,
    answer: &Answer,
) -> Result<(), SubmitError> {
    let mut tx = pool.begin().await?;
    // A caller who may not answer it and a challenge that does not exist look the same.
    let owner: (Option<Uuid>, Option<Uuid>) = sqlx::query_as(concat!(
        "SELECT i.job_id, i.repair_task_id FROM human_interventions i
         WHERE i.id = $2 AND ",
        visible_to_caller!()
    ))
    .bind(user_id)
    .bind(intervention_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(SubmitError::NotFound)?;
    let job_id = match owner {
        (Some(job_id), _) => job_id,
        (None, Some(task_id)) => {
            return submit_for_build(tx, master, user_id, intervention_id, task_id, answer).await;
        }
        (None, None) => return Err(SubmitError::NotFound),
    };

    // Job first, then the challenge: the order the event handlers use.
    let job = sqlx::query_as::<_, WaitingJob>(
        "SELECT j.status::text AS status, j.attempt, j.adapter_id, j.correlation_id, s.tracking_number,
                j.shipment_id
         FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
         WHERE j.id = $1 FOR UPDATE OF j",
    )
    .bind(job_id)
    .fetch_one(&mut *tx)
    .await?;
    let challenge = sqlx::query_as::<_, Challenge>(
        "SELECT attempt, kind, status, expires_at <= clock_timestamp() AS overdue, response_format,
                answer_fields AS fields, submit_failures, session_ref
         FROM human_interventions WHERE id = $1 FOR UPDATE",
    )
    .bind(intervention_id)
    .fetch_one(&mut *tx)
    .await?;
    let (Some(challenge_attempt), Some(session_ref)) = (challenge.attempt, challenge.session_ref)
    else {
        return Err(SubmitError::NotFound);
    };

    if challenge.status == "answered" || challenge.status == "completed" {
        return Err(SubmitError::NotPending);
    }
    let waiting = matches!(
        job.status.as_str(),
        "WAITING_FOR_OTP" | "WAITING_FOR_CAPTCHA"
    );
    if challenge.status != "pending"
        || challenge.overdue
        || !waiting
        || job.attempt != challenge_attempt
    {
        return Err(SubmitError::Expired);
    }
    if challenge.submit_failures >= MAX_SUBMIT_FAILURES {
        return Err(SubmitError::TooManyAttempts);
    }
    if let Err(problem) = check_answer(
        &challenge.kind,
        answer,
        challenge.response_format.as_ref(),
        challenge.fields.as_ref(),
    ) {
        return refuse_answer(tx, intervention_id, problem).await;
    }

    // A resume gets the checks a retry gets, from the same function (bug fixes 2, item 2; bug
    // fixes 3c): it must not sign in again with a login the courier refused meanwhile, nor run
    // without a login, for a courier switched off, or with an adapter about to be replaced.
    let target = db::providers::dispatch_target_by_adapter(&mut tx, job.adapter_id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let target = db::providers::scoped(&mut tx, target, job.shipment_id).await?;
    match super::retry_scheduler::may_continue(&target) {
        super::retry_scheduler::MayContinue::Yes => {}
        super::retry_scheduler::MayContinue::Held => {
            // The answer belongs to the adapter being replaced and is not used; the lookup is
            // held for the repair like a retry, instead of expiring with its challenge (bug
            // fixes 4c3: it was lost, and the person had to look the shipment up again).
            let ended = hold_for_repair(&mut tx, job_id, job.attempt).await?;
            tx.commit().await?;
            return Err(ended.map_or(SubmitError::HeldForRepair, SubmitError::Unavailable));
        }
        super::retry_scheduler::MayContinue::No(_, reason) => {
            return Err(SubmitError::Unavailable(reason));
        }
    }

    let sealed = master.seal(&answer.plaintext(), &binding(intervention_id, job_id));
    sqlx::query(
        "UPDATE human_interventions SET
             status = 'answered', answered_at = clock_timestamp(), answered_by = $7,
             wrapped_key = $2, key_nonce = $3, ciphertext = $4, nonce = $5, key_version = $6
         WHERE id = $1",
    )
    .bind(intervention_id)
    .bind(&sealed.wrapped_key)
    .bind(sealed.key_nonce.as_slice())
    .bind(&sealed.ciphertext)
    .bind(sealed.nonce.as_slice())
    .bind(sealed.key_version)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;

    // The lookup continues on the same attempt. It is QUEUED again, so the ordinary
    // queue-wait deadline (and the reaper) covers a resume that no worker picks up.
    let now: Timestamp = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    // The resume asks the courier like any lookup, so it takes the courier's next free slot
    // (bug fixes 4c3: it was sent at once, past the rate limit). Job row first, then the
    // provider's: the order the retry scheduler uses.
    let slot = if target.min_dispatch_interval_ms > 0 {
        db::providers::reserve_dispatch_slot(&mut tx, target.provider_id, now).await?
    } else {
        now
    };
    let queue_deadline_at = slot + Duration::milliseconds(i64::from(target.queue_wait_max_ms));
    sqlx::query(
        "UPDATE tracking_jobs SET status = 'QUEUED', queue_deadline_at = $2,
                intervention_deadline_at = NULL, updated_at = clock_timestamp()
         WHERE id = $1",
    )
    .bind(job_id)
    .bind(queue_deadline_at)
    .execute(&mut *tx)
    .await?;

    // The same number and params the lookup was started with (review of Phase 7.3).
    let lookup = super::dispatch::lookup_of(&mut tx, job_id).await?;
    let message = Envelope::new(
        JOB_RESUME,
        job.correlation_id,
        now,
        JobTrack {
            job_id,
            attempt: job.attempt,
            adapter_key: target.adapter_key.clone(),
            provider_code: target.provider_code.clone(),
            tracking_number: lookup.number.unwrap_or(job.tracking_number),
            params: lookup.params,
            timeout_ms: target.timeout_ms,
            expires_at: queue_deadline_at,
            credential_ref: target.credential_ref().filter(|_| lookup.with_login),
            intervention_id: Some(intervention_id),
            session_ref: Some(session_ref),
            // At most an hour, as the contract allows (review of M18).
            min_interval_ms: (target.min_dispatch_interval_ms > 0)
                .then_some(target.min_dispatch_interval_ms.min(3_600_000)),
        },
    );
    outbox::enqueue_at(
        &mut tx,
        routing::JOBS_EXCHANGE,
        &routing::job_resume(&target.adapter_key),
        &message,
        slot,
    )
    .await?;
    audit_answer(
        &mut tx,
        user_id,
        intervention_id,
        Some((job_id, job.attempt)),
        None,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Stores the answer to a question of the AI build. The build fetches it itself (it polls);
/// nothing is sent. Only while the task still runs under the claim that asked.
async fn submit_for_build(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    master: &MasterKey,
    user_id: Uuid,
    intervention_id: Uuid,
    task_id: Uuid,
    answer: &Answer,
) -> Result<(), SubmitError> {
    // The task first, then the question: the order the internal API uses.
    let running: bool =
        sqlx::query_scalar("SELECT status = 'running' FROM repair_tasks WHERE id = $1 FOR UPDATE")
            .bind(task_id)
            .fetch_optional(&mut *tx)
            .await?
            .unwrap_or(false);
    let challenge = sqlx::query_as::<_, Challenge>(
        "SELECT attempt, kind, status, expires_at <= clock_timestamp() AS overdue, response_format,
                answer_fields AS fields, submit_failures, session_ref
         FROM human_interventions WHERE id = $1 FOR UPDATE",
    )
    .bind(intervention_id)
    .fetch_one(&mut *tx)
    .await?;
    if challenge.status == "answered" || challenge.status == "completed" {
        return Err(SubmitError::NotPending);
    }
    if challenge.status != "pending" || challenge.overdue || !running {
        return Err(SubmitError::Expired);
    }
    if challenge.submit_failures >= MAX_SUBMIT_FAILURES {
        return Err(SubmitError::TooManyAttempts);
    }
    if let Err(problem) = check_answer(
        &challenge.kind,
        answer,
        challenge.response_format.as_ref(),
        challenge.fields.as_ref(),
    ) {
        return refuse_answer(tx, intervention_id, problem).await;
    }
    let sealed = master.seal(
        &answer.plaintext(),
        &build_binding(intervention_id, task_id),
    );
    sqlx::query(
        "UPDATE human_interventions SET
             status = 'answered', answered_at = clock_timestamp(), answered_by = $7,
             wrapped_key = $2, key_nonce = $3, ciphertext = $4, nonce = $5, key_version = $6
         WHERE id = $1",
    )
    .bind(intervention_id)
    .bind(&sealed.wrapped_key)
    .bind(sealed.key_nonce.as_slice())
    .bind(&sealed.ciphertext)
    .bind(sealed.nonce.as_slice())
    .bind(sealed.key_version)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    audit_answer(&mut tx, user_id, intervention_id, None, Some(task_id)).await?;
    tx.commit().await?;
    Ok(())
}

/// Ends the waiting attempt of a job whose challenge was answered while its adapter is being
/// repaired, and leaves the job RETRYING: the retry scheduler holds it until the repair is
/// done and then looks the shipment up afresh. The try and the challenge are given back (it
/// was not the lookup's fault): with `max_challenges` 1, the retry's challenge failed at once.
/// The caller holds the job row, waiting at `attempt`.
///
/// A job that already handed a person's answer to a worker is not retried (DAF 09 §3.5): it
/// ends FAILED instead, and this returns `false`.
async fn hold_for_repair(
    conn: &mut PgConnection,
    job_id: Uuid,
    attempt: i32,
) -> Result<Option<&'static str>, sqlx::Error> {
    const MESSAGE: &str =
        "the courier's adapter is being repaired; the lookup starts again once it is done";
    // A run of a task (DAF Phase 13) is never begun again by the system.
    let is_run: bool = sqlx::query_scalar(
        "SELECT s.inputs IS NOT NULL FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
          WHERE j.id = $1",
    )
    .bind(job_id)
    .fetch_one(&mut *conn)
    .await?;
    if is_run || super::journal::state(conn, job_id).await?.any_intent {
        let why = if is_run {
            RUN_ENDED_FOR_REPAIR
        } else {
            ENDED_FOR_REPAIR
        };
        let ended: Option<(Uuid,)> = sqlx::query_as(
            "UPDATE tracking_jobs SET status = 'FAILED', outcome = 'FAILURE',
                    next_attempt_at = NULL, intervention_deadline_at = NULL,
                    last_error_class = 'INTERNAL', last_error_message = $3,
                    completed_at = clock_timestamp(), updated_at = clock_timestamp()
              WHERE id = $1 AND attempt = $2 AND status IN ('WAITING_FOR_OTP', 'WAITING_FOR_CAPTCHA')
              RETURNING shipment_id",
        )
        .bind(job_id)
        .bind(attempt)
        .bind(why)
        .fetch_optional(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE job_attempts SET closed_at = clock_timestamp(), outcome = 'FAILURE',
                    error_class = 'INTERNAL', error_message = $3, closed_by = 'engine'
              WHERE job_id = $1 AND attempt = $2 AND closed_at IS NULL",
        )
        .bind(job_id)
        .bind(attempt)
        .bind(why)
        .execute(&mut *conn)
        .await?;
        close_open(conn, job_id, "closed").await?;
        // As when the retry scheduler ends a lookup: polling picks the shipment up again.
        if let Some((shipment_id,)) = ended {
            super::polling::schedule_next_poll_unless_busy(conn, shipment_id).await?;
        }
        tracing::info!(%job_id, attempt, "a challenge was answered during a repair; the lookup used an earlier answer, so it ends");
        return Ok(Some(why));
    }
    sqlx::query(
        "UPDATE tracking_jobs SET status = 'RETRYING', max_attempts = max_attempts + 1,
                challenge_count = GREATEST(challenge_count - 1, 0),
                next_attempt_at = clock_timestamp(), intervention_deadline_at = NULL,
                last_error_class = 'INTERNAL', last_error_message = $3,
                updated_at = clock_timestamp()
          WHERE id = $1 AND attempt = $2 AND status IN ('WAITING_FOR_OTP', 'WAITING_FOR_CAPTCHA')",
    )
    .bind(job_id)
    .bind(attempt)
    .bind(MESSAGE)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE job_attempts SET closed_at = clock_timestamp(), outcome = 'FAILURE',
                error_class = 'INTERNAL', error_message = $3, closed_by = 'engine'
          WHERE job_id = $1 AND attempt = $2 AND closed_at IS NULL",
    )
    .bind(job_id)
    .bind(attempt)
    .bind(MESSAGE)
    .execute(&mut *conn)
    .await?;
    close_open(conn, job_id, "closed").await?;
    tracing::info!(%job_id, attempt, "a challenge was answered during a repair; the lookup is held for it");
    Ok(None)
}

/// The same for a run of a task: it is never begun again by the system.
const RUN_ENDED_FOR_REPAIR: &str = "this task is being repaired, so the run ended and your answer \
    was not used. Run it again once the repair is done";

/// Why a lookup answered during a repair ends instead of waiting for it.
const ENDED_FOR_REPAIR: &str = "the courier's adapter is being repaired, and this lookup already \
    used an earlier answer, so it cannot start again by itself; this answer was not used. Look \
    the shipment up again once the repair is done";

// ----------------------------------------------------------------------------- the worker fetches

pub struct ResponseRequest {
    pub intervention_id: Uuid,
    /// Reference of the session the worker holds for this challenge.
    pub session_ref: Uuid,
    pub job_id: Uuid,
    pub attempt: i32,
    /// The execution asking, when the worker says (recorded with the journal's intent).
    pub execution_id: Option<Uuid>,
}

pub enum ResponseResolved {
    Response(Answer),
    /// Refused; the reason goes to the audit log, not to the caller.
    Denied(&'static str),
}

#[derive(sqlx::FromRow)]
struct StoredAnswer {
    job_id: Option<Uuid>,
    session_ref: Option<Uuid>,
    attempt: Option<i32>,
    kind: String,
    status: String,
    key_version: Option<i32>,
    wrapped_key: Option<Vec<u8>>,
    key_nonce: Option<Vec<u8>>,
    ciphertext: Option<Vec<u8>>,
    nonce: Option<Vec<u8>>,
}

/// Hands a worker the user's answer for the job it is resuming. Allowed only to the worker
/// of the job's adapter, for the job's current attempt while it is in flight, for the exact
/// session the challenge was raised with, and only once: the hand-out is journalled (DAF
/// M3) and a second request is refused, so a redelivered `job.resume` cannot submit the
/// answer twice.
/// Every request is audited (never with the answer).
/// The most age (ms) a person's answer may have when it is used: the smallest `maxAgeMs` of
/// the task's human inputs (one hour without a manifest).
fn max_answer_age_ms() -> f64 {
    crate::task::courier::load()
        .ok()
        .and_then(|m| m.human_inputs.0.values().map(|h| h.max_age_ms).min())
        .unwrap_or(3_600_000) as f64
}

pub async fn resolve_response(
    pool: &PgPool,
    master: &MasterKey,
    worker: &WorkerIdentity,
    request: ResponseRequest,
) -> Result<ResponseResolved, sqlx::Error> {
    // One transaction: the job row is held while the answer is journalled, so it cannot be
    // handed out twice nor while the attempt is being closed.
    let mut conn = pool.begin().await?;
    let job: Option<(String, i32, Uuid)> = sqlx::query_as(
        "SELECT status::text, attempt, adapter_id FROM tracking_jobs WHERE id = $1 FOR UPDATE",
    )
    .bind(request.job_id)
    .fetch_optional(&mut *conn)
    .await?;
    let stored = sqlx::query_as::<_, StoredAnswer>(
        "SELECT job_id, session_ref, attempt, kind, status, key_version, wrapped_key, key_nonce,
                ciphertext, nonce
         FROM human_interventions WHERE id = $1",
    )
    .bind(request.intervention_id)
    .fetch_optional(&mut *conn)
    .await?;

    let mut decision: Result<Answer, &'static str> = 'decide: {
        let Some((status, attempt, adapter_id)) = job else {
            break 'decide Err("unknown_job");
        };
        if adapter_id != worker.adapter_id {
            break 'decide Err("job_belongs_to_another_adapter");
        }
        if attempt != request.attempt || !matches!(status.as_str(), "QUEUED" | "PROCESSING") {
            break 'decide Err("attempt_not_in_flight");
        }
        let Some(stored) = stored else {
            break 'decide Err("unknown_intervention");
        };
        if stored.job_id != Some(request.job_id) || stored.attempt != Some(request.attempt) {
            break 'decide Err("intervention_not_for_this_attempt");
        }
        // The answer belongs to one session: the one the challenge was raised with. A worker
        // holding any other session (an older challenge's, another job's) gets nothing.
        if stored.session_ref != Some(request.session_ref) {
            break 'decide Err("session_mismatch");
        }
        let (Some(key_version), Some(wrapped_key), Some(key_nonce), Some(ciphertext), Some(nonce)) = (
            stored.key_version,
            stored.wrapped_key,
            stored.key_nonce,
            stored.ciphertext,
            stored.nonce,
        ) else {
            break 'decide Err("no_answer_stored");
        };
        if stored.status != "answered" {
            break 'decide Err("no_answer_stored");
        }
        // 04 §2.2, 05 L5: the answer's age is checked right before it is used. One older than
        // the manifest's maxAgeMs (a backlog held the resume back) is not handed out.
        let stale: Option<bool> = sqlx::query_scalar(
            "SELECT answered_at < clock_timestamp() - $2 * interval '1 millisecond'
               FROM human_interventions WHERE id = $1",
        )
        .bind(request.intervention_id)
        .bind(max_answer_age_ms())
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
        if stale == Some(true) {
            break 'decide Err("answer_too_old");
        }
        let (Ok(key_nonce), Ok(nonce)) = (key_nonce.try_into(), nonce.try_into()) else {
            break 'decide Err("decryption_failed");
        };
        let sealed = Sealed {
            key_version,
            wrapped_key,
            key_nonce,
            ciphertext,
            nonce,
        };
        match master.open(&sealed, &binding(request.intervention_id, request.job_id)) {
            Ok(plain) => Answer::from_plaintext(&stored.kind, plain).ok_or("decryption_failed"),
            Err(error) => {
                tracing::error!(%error, intervention_id = %request.intervention_id, "stored answer cannot be decrypted");
                Err("decryption_failed")
            }
        }
    };
    // A stale answer ends the lookup as an expired answer (the person is told to try again);
    // nothing was handed out, so nothing may have been submitted.
    if matches!(decision, Err("answer_too_old")) {
        let closure = Closure::Failed {
            class: ErrorClass::InterventionExpired,
            message: "the answer was too old to use when the lookup went on; look the shipment up again",
            retryable: false,
            retry_after_ms: None,
            closed_by: ClosedBy::Engine,
            execution_id: None,
        };
        close_attempt(
            &mut conn,
            request.job_id,
            request.attempt,
            &closure,
            RetryPolicy::default(),
        )
        .await?;
    }
    // DAF Phase 3 (M6): the kill switch is checked before the irreversible stage. The answer
    // is not handed out (nor journalled) while it stops the job's courier.
    if decision.is_ok() {
        let code: Option<String> = sqlx::query_scalar(
            "SELECT daf_paused(p.code) FROM tracking_jobs j
               JOIN shipments s ON s.id = j.shipment_id
               JOIN providers p ON p.id = s.provider_id
              WHERE j.id = $1",
        )
        .bind(request.job_id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
        if code.is_some() {
            decision = Err("kill_switch");
        }
    }
    // 09 §13: a run the kill switch stops while it runs ends `disabled` (the Engine closes it;
    // the worker's own failure for the refused answer then finds the attempt closed).
    if matches!(decision, Err("kill_switch")) {
        let closure = Closure::Failed {
            class: ErrorClass::Disabled,
            message: "the operator paused the courier while the lookup ran",
            retryable: false,
            retry_after_ms: None,
            closed_by: ClosedBy::Engine,
            execution_id: None,
        };
        close_attempt(
            &mut conn,
            request.job_id,
            request.attempt,
            &closure,
            RetryPolicy::default(),
        )
        .await?;
    }
    // The submission journal's intent (DAF M3): an answer is handed out once. A second
    // request (a redelivered `job.resume`, a copy of the worker) is refused; the courier
    // may have seen the answer already, so it is never submitted again.
    if decision.is_ok()
        && !super::journal::record_intent(
            &mut conn,
            request.job_id,
            request.attempt,
            request.intervention_id,
            request.execution_id,
        )
        .await?
    {
        decision = Err("answer_already_handed_out");
    }

    audit(
        &mut conn,
        Audit {
            actor_type: "worker",
            actor_id: Some(worker.token_id.to_string()),
            action: "intervention.resolve",
            allowed: decision.is_ok(),
            reason: decision.as_ref().err().copied(),
            job_id: Some(request.job_id),
            attempt: Some(request.attempt),
            details: Some(json!({
                "adapter_key": worker.adapter_key, "intervention_id": request.intervention_id,
            })),
            ..Audit::default()
        },
    )
    .await?;
    conn.commit().await?;
    Ok(match decision {
        Ok(response) => ResponseResolved::Response(response),
        Err(reason) => ResponseResolved::Denied(reason),
    })
}

// ----------------------------------------------------------------------------- nobody answers

/// Ends up to `limit` jobs whose challenge was not answered in time: the job becomes EXPIRED
/// (terminal), its attempt is closed and the challenge is marked expired. Also tidies up
/// challenges left open by an attempt that ended some other way. Returns how many jobs expired.
pub async fn expire_due(pool: &PgPool, limit: i64) -> Result<usize, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let overdue: Vec<(Uuid, i32)> = sqlx::query_as(
        "SELECT id, attempt FROM tracking_jobs
         WHERE status IN ('WAITING_FOR_OTP', 'WAITING_FOR_CAPTCHA')
           AND intervention_deadline_at < clock_timestamp()
         ORDER BY id
         LIMIT $1
         FOR UPDATE SKIP LOCKED",
    )
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    const MESSAGE: &str = "the challenge was not answered in time";
    for (job_id, attempt) in &overdue {
        sqlx::query(
            "UPDATE tracking_jobs SET
                 status = 'EXPIRED', outcome = 'FAILURE', last_error_class = 'INTERVENTION_EXPIRED',
                 last_error_message = $2, completed_at = clock_timestamp(),
                 intervention_deadline_at = NULL, updated_at = clock_timestamp()
             WHERE id = $1",
        )
        .bind(job_id)
        .bind(MESSAGE)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE job_attempts SET
                 closed_at = clock_timestamp(), outcome = 'FAILURE', error_class = 'INTERVENTION_EXPIRED',
                 error_message = $3, closed_by = 'reaper'
             WHERE job_id = $1 AND attempt = $2 AND closed_at IS NULL",
        )
        .bind(job_id)
        .bind(attempt)
        .bind(MESSAGE)
        .execute(&mut *tx)
        .await?;
        close_open(&mut tx, *job_id, "expired").await?;
        tracing::warn!(%job_id, attempt, "challenge expired unanswered; job EXPIRED");
    }
    tx.commit().await?;

    // Challenges whose attempt ended without a result (reaper, dead-letter) or moved on.
    let sql = format!(
        "UPDATE human_interventions i SET status = 'closed', closed_at = clock_timestamp(), {WIPE}
         FROM tracking_jobs j
         WHERE j.id = i.job_id AND i.status IN ('pending', 'answered')
           AND (j.attempt <> i.attempt OR j.status IN ('COMPLETED', 'FAILED', 'CANCELLED', 'EXPIRED', 'RETRYING'))"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql)).execute(pool).await?;

    // Questions of the AI build: nobody answered in time, the answer was never fetched, or the
    // task ended or was claimed again (a new claim asks its own questions).
    let sql = format!(
        "UPDATE human_interventions i SET
             status = CASE WHEN i.status = 'pending' AND i.expires_at <= clock_timestamp()
                           THEN 'expired' ELSE 'closed' END,
             closed_at = clock_timestamp(), {WIPE}
         FROM repair_tasks t
         WHERE t.id = i.repair_task_id AND i.status IN ('pending', 'answered')
           AND (t.status <> 'running' OR t.claimed_at > i.created_at
                OR (i.status = 'pending' AND i.expires_at <= clock_timestamp())
                OR i.expires_at + interval '2 minutes' <= clock_timestamp())"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql)).execute(pool).await?;
    Ok(overdue.len())
}

// ----------------------------------------------------------------------------- the AI build asks

/// How long the AI build waits for a person (the user's choice, Review_1 part 2).
pub const BUILD_QUESTION_WAIT_S: i64 = 15 * 60;
/// Questions one claim of a task may ask.
pub const MAX_BUILD_QUESTIONS: i64 = 3;
/// The largest picture a question of the build may show (decoded).
pub const MAX_BUILD_IMAGE_BYTES: usize = 100 * 1024;

/// A question of the AI build, checked (`check_question`).
#[derive(Debug, Clone)]
pub struct Question {
    pub kind: String,
    pub prompt: String,
    pub fields: Option<Value>,
    pub response_format: Option<Value>,
    pub image: Option<(String, Vec<u8>)>,
}

/// Checks what the build asks: otp, captcha or login; a short prompt; fields for a login only;
/// a format and a picture for a code or CAPTCHA only.
pub fn check_question(
    kind: &str,
    prompt: &str,
    fields: Option<&Value>,
    response_format: Option<&Value>,
    image: Option<(&str, &str)>,
) -> Result<Question, &'static str> {
    if !matches!(kind, "otp" | "captcha" | "login") {
        return Err("kind must be otp, captcha or login");
    }
    let length = prompt.chars().count();
    if !(1..=500).contains(&length)
        || prompt
            .chars()
            .any(|c| crate::text::unsafe_to_show(c) && c != '\n')
    {
        return Err("prompt must be 1 to 500 characters, without control or direction characters");
    }
    let fields = match (kind, fields) {
        ("login", Some(fields)) => Some(json!(super::answers::check_fields(fields)?)),
        ("login", None) => return Err("a login question must list its fields"),
        (_, Some(_)) => return Err("only a login question has fields"),
        (_, None) => None,
    };
    if kind == "login" && (response_format.is_some() || image.is_some()) {
        return Err("a login question takes no response_format and no image");
    }
    let response_format = match response_format {
        None => None,
        Some(format) => {
            let format: crate::messaging::contracts::ResponseFormat =
                serde_json::from_value(format.clone())
                    .map_err(|_| "response_format is malformed")?;
            if !(1..=64).contains(&format.min_length)
                || !(1..=64).contains(&format.max_length)
                || format.min_length > format.max_length
                || !matches!(format.charset.as_str(), "digits" | "alphanumeric" | "any")
            {
                return Err("response_format is malformed");
            }
            Some(json!(format))
        }
    };
    let image = match image {
        None => None,
        Some((content_type, data)) => {
            if !matches!(
                content_type,
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ) {
                return Err("the picture must be png, jpeg, gif or webp");
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|_| "the picture is not base64")?;
            if bytes.is_empty() || bytes.len() > MAX_BUILD_IMAGE_BYTES {
                return Err("the picture must be at most 100 KiB");
            }
            Some((content_type.to_owned(), bytes))
        }
    };
    Ok(Question {
        kind: kind.to_owned(),
        prompt: prompt.to_owned(),
        fields,
        response_format,
        image,
    })
}

#[derive(Debug)]
pub enum Asked {
    Asked {
        id: Uuid,
        expires_at: Timestamp,
    },
    /// No running build or repair under that claim (or a search for a site, which asks nobody).
    NotRunning,
    TooMany,
}

#[derive(sqlx::FromRow)]
struct AskingTask {
    kind: String,
    running: bool,
    claim_token: Option<Uuid>,
    claimed_at: Option<Timestamp>,
    login_scope: Option<String>,
}

async fn asking_task(
    conn: &mut PgConnection,
    task_id: Uuid,
    claim_token: Uuid,
) -> Result<Option<AskingTask>, sqlx::Error> {
    let task = sqlx::query_as::<_, AskingTask>(
        "SELECT kind, status = 'running' AS running, claim_token, claimed_at, login_scope
         FROM repair_tasks WHERE id = $1 FOR UPDATE",
    )
    .bind(task_id)
    .fetch_optional(conn)
    .await?;
    Ok(task.filter(|t| t.running && t.claim_token == Some(claim_token) && t.kind != "discover"))
}

/// Who a build's question goes to: (the organization, the requester). A repair's, or a build's
/// on the platform's own login: the organization whose login the task uses (none: the
/// platform's staff), as before. A new courier's first build that uses an organization's login
/// or none at all (2026-12-09, the owner: the agent asks for a code, a CAPTCHA or a login "just
/// like a tracking id given now"): also the user who waits on the courier longest (in that
/// organization, when it uses one), who then sees it in `courier challenges` and answers it,
/// with the admins of their organization. A build that uses no login and that nobody waits on
/// asks the platform's staff.
async fn build_question_owner(
    conn: &mut PgConnection,
    task_id: Uuid,
    task: &AskingTask,
) -> Result<(Option<Uuid>, Option<Uuid>), sqlx::Error> {
    let scope = task.login_scope.as_deref();
    let organization = scope.and_then(db::providers::scope_organization);
    // A task somebody asked for, and its repair (DAF Phase 14): theirs alone, about their own
    // account at the site.
    let asked_by: Option<(Uuid,)> = sqlx::query_as(
        "SELECT u.id FROM repair_tasks t
           JOIN task_requests q ON q.id = t.task_request_id
           JOIN users u ON u.id = q.user_id AND u.status = 'active'
          WHERE t.id = $1",
    )
    .bind(task_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((user,)) = asked_by {
        return Ok((None, Some(user)));
    }
    if task.kind != "new_provider" || scope == Some("public") {
        return Ok((organization, None));
    }
    let waiting: Option<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT u.id, u.organization_id
           FROM repair_tasks t
           JOIN providers p ON p.code = t.adapter_key
           JOIN shipments s ON s.provider_id = p.id
           JOIN tracking_requests r ON r.shipment_id = s.id
           JOIN users u ON u.id = r.user_id
          WHERE t.id = $1 AND r.status = 'active' AND u.status = 'active'
            AND s.archived_at IS NULL
            AND ($2::uuid IS NULL OR u.organization_id = $2)
          ORDER BY r.created_at, r.id LIMIT 1",
    )
    .bind(task_id)
    .bind(organization)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match waiting {
        Some((user, user_organization)) => (organization.or(user_organization), Some(user)),
        None => (organization, None),
    })
}

/// The AI build asks a person (Review_1 part 2). The question belongs to the organization whose
/// login the task uses (none: the platform's), waits 15 minutes, and replaces the task's open
/// one. Raises the alert and the webhook like a lookup's challenge (database triggers).
pub async fn ask(
    pool: &PgPool,
    task_id: Uuid,
    claim_token: Uuid,
    question: &Question,
) -> Result<Asked, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some(task) = asking_task(&mut tx, task_id, claim_token).await? else {
        return Ok(Asked::NotRunning);
    };
    let asked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM human_interventions
         WHERE repair_task_id = $1 AND created_at >= $2",
    )
    .bind(task_id)
    .bind(task.claimed_at)
    .fetch_one(&mut *tx)
    .await?;
    if asked >= MAX_BUILD_QUESTIONS {
        return Ok(Asked::TooMany);
    }
    let sql = format!(
        "UPDATE human_interventions SET status = 'closed', closed_at = clock_timestamp(), {WIPE}
         WHERE repair_task_id = $1 AND status IN ('pending', 'answered')"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
    let (organization, requester) = build_question_owner(&mut tx, task_id, &task).await?;
    let id = Uuid::now_v7();
    let expires_at: Timestamp = sqlx::query_scalar(
        "INSERT INTO human_interventions
             (id, repair_task_id, kind, prompt, image_content_type, image, response_format,
              answer_fields, organization_id, expires_at, requester_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, clock_timestamp() + $10 * interval '1 second',
                 $11)
         RETURNING expires_at",
    )
    .bind(id)
    .bind(task_id)
    .bind(&question.kind)
    .bind(&question.prompt)
    .bind(
        question
            .image
            .as_ref()
            .map(|(content_type, _)| content_type.as_str()),
    )
    .bind(question.image.as_ref().map(|(_, bytes)| bytes.as_slice()))
    .bind(&question.response_format)
    .bind(&question.fields)
    .bind(organization)
    .bind(BUILD_QUESTION_WAIT_S)
    .bind(requester)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Asked::Asked { id, expires_at })
}

/// Where a question of the build stands, for the build that asked.
#[derive(Debug)]
pub enum BuildAnswer {
    NotRunning,
    Unknown,
    Pending,
    /// Handed out once: the question is then completed and its answer deleted.
    Answered(Answer),
    Expired,
    Closed,
}

/// The answer to a question of the build, once. Only to the task that asked, while it runs
/// under the claim that asked. Every answer handed out, and every refusal, is audited.
pub async fn build_answer(
    pool: &PgPool,
    master: &MasterKey,
    task_id: Uuid,
    claim_token: Uuid,
    intervention_id: Uuid,
) -> Result<BuildAnswer, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let outcome = 'decide: {
        let Some(task) = asking_task(&mut tx, task_id, claim_token).await? else {
            break 'decide BuildAnswer::NotRunning;
        };
        let stored = sqlx::query_as::<_, StoredAnswer>(
            "SELECT job_id, session_ref, attempt, kind,
                    CASE WHEN status = 'pending' AND expires_at <= clock_timestamp()
                         THEN 'expired' ELSE status END AS status,
                    key_version, wrapped_key, key_nonce, ciphertext, nonce
             FROM human_interventions
             WHERE id = $1 AND repair_task_id = $2 AND created_at >= $3 FOR UPDATE",
        )
        .bind(intervention_id)
        .bind(task_id)
        .bind(task.claimed_at)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(stored) = stored else {
            break 'decide BuildAnswer::Unknown;
        };
        match stored.status.as_str() {
            "pending" => break 'decide BuildAnswer::Pending,
            "answered" => {}
            "expired" => break 'decide BuildAnswer::Expired,
            _ => break 'decide BuildAnswer::Closed,
        }
        let (Some(key_version), Some(wrapped_key), Some(key_nonce), Some(ciphertext), Some(nonce)) = (
            stored.key_version,
            stored.wrapped_key,
            stored.key_nonce,
            stored.ciphertext,
            stored.nonce,
        ) else {
            break 'decide BuildAnswer::Closed;
        };
        let (Ok(key_nonce), Ok(nonce)) = (key_nonce.try_into(), nonce.try_into()) else {
            break 'decide BuildAnswer::Closed;
        };
        let sealed = Sealed {
            key_version,
            wrapped_key,
            key_nonce,
            ciphertext,
            nonce,
        };
        let answer = match master.open(&sealed, &build_binding(intervention_id, task_id)) {
            Ok(plain) => Answer::from_plaintext(&stored.kind, plain),
            Err(error) => {
                tracing::error!(%error, %intervention_id, "stored answer cannot be decrypted");
                None
            }
        };
        let sql = format!(
            "UPDATE human_interventions SET status = $2, closed_at = clock_timestamp(), {WIPE}
             WHERE id = $1"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(intervention_id)
            .bind(if answer.is_some() {
                "completed"
            } else {
                "closed"
            })
            .execute(&mut *tx)
            .await?;
        match answer {
            Some(answer) => BuildAnswer::Answered(answer),
            None => BuildAnswer::Closed,
        }
    };
    let refused = match &outcome {
        BuildAnswer::NotRunning => Some("task_not_running_under_this_claim"),
        BuildAnswer::Unknown => Some("unknown_question"),
        _ => None,
    };
    if refused.is_some() || matches!(outcome, BuildAnswer::Answered(_)) {
        audit(
            &mut tx,
            Audit {
                actor_type: "ai_repair",
                action: "intervention.resolve",
                allowed: refused.is_none(),
                reason: refused,
                details: Some(
                    json!({ "repair_task_id": task_id, "intervention_id": intervention_id }),
                ),
                ..Audit::default()
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(outcome)
}
