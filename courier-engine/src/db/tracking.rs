//! Shipments, subscriptions (tracking requests), jobs and events.
//!
//! Every user-facing read goes through `tracking_requests` filtered by the caller's user ID
//! and `status = 'active'`. That filter is the access-control rule: a user can only reach a
//! shipment through their own active subscription.

use crate::timestamp::Timestamp;
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::domain::{ErrorClass, ExecutionStatus, JobOutcome, JobTrigger, ShipmentStatus};

// ----------------------------------------------------------------------------- writes

#[derive(Debug, sqlx::FromRow)]
pub struct ShipmentRef {
    pub id: Uuid,
    pub current_status: ShipmentStatus,
}

/// Finds the active shipment for (provider, tracking number), or creates it.
///
/// `DO UPDATE` (instead of `DO NOTHING`) is deliberate: it always returns the row AND takes a
/// row lock on it. Concurrent requests for the same shipment therefore run one after another
/// for the rest of their transactions, which is what makes "one job per shipment" hold.
pub async fn upsert_active_shipment(
    conn: &mut PgConnection,
    provider_id: Uuid,
    tracking_number: &str,
    access_scope: &str,
) -> Result<ShipmentRef, sqlx::Error> {
    sqlx::query_as::<_, ShipmentRef>(
        "INSERT INTO shipments (id, provider_id, tracking_number, access_scope)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (provider_id, tracking_number, access_scope) WHERE archived_at IS NULL
         DO UPDATE SET updated_at = now()
         RETURNING id, current_status",
    )
    .bind(Uuid::now_v7())
    .bind(provider_id)
    .bind(tracking_number)
    .bind(access_scope)
    .fetch_one(conn)
    .await
}

/// Creates the caller's subscription. Returns `None` if they already have an active one.
pub async fn insert_request(
    conn: &mut PgConnection,
    user_id: Uuid,
    shipment_id: Uuid,
    reference: Option<&str>,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO tracking_requests (id, user_id, shipment_id, reference)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (user_id, shipment_id) WHERE status = 'active' DO NOTHING
         RETURNING id",
    )
    .bind(Uuid::now_v7())
    .bind(user_id)
    .bind(shipment_id)
    .bind(reference)
    .fetch_optional(conn)
    .await
}

pub async fn find_active_request_id(
    conn: &mut PgConnection,
    user_id: Uuid,
    shipment_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM tracking_requests WHERE user_id = $1 AND shipment_id = $2 AND status = 'active'",
    )
    .bind(user_id)
    .bind(shipment_id)
    .fetch_optional(conn)
    .await
}

pub struct NewJob {
    pub id: Uuid,
    pub shipment_id: Uuid,
    pub adapter_id: Uuid,
    pub trigger: JobTrigger,
    pub max_attempts: i32,
    pub queue_deadline_at: Timestamp,
    pub correlation_id: Uuid,
    /// The user whose request created the job; `None` for an automatic poll.
    pub initiated_by: Option<Uuid>,
}

/// Inserts a QUEUED job unless the shipment already has a non-terminal job.
/// Returns whether a row was inserted. The partial unique index is the final authority.
pub async fn insert_job_if_none_active(
    conn: &mut PgConnection,
    job: &NewJob,
) -> Result<bool, sqlx::Error> {
    let inserted = sqlx::query_scalar::<_, Uuid>(
        concat!(
            "INSERT INTO tracking_jobs
                 (id, shipment_id, adapter_id, trigger, status, attempt, max_attempts, queue_deadline_at,
                  correlation_id, initiated_by)
             VALUES ($1, $2, $3, $4, 'QUEUED', 1, $5, $6, $7, $8)
             ON CONFLICT (shipment_id) WHERE status IN ",
            active_job_statuses!(),
            " DO NOTHING
             RETURNING id"
        ),
    )
    .bind(job.id)
    .bind(job.shipment_id)
    .bind(job.adapter_id)
    .bind(job.trigger)
    .bind(job.max_attempts)
    .bind(job.queue_deadline_at)
    .bind(job.correlation_id)
    .bind(job.initiated_by)
    .fetch_optional(conn)
    .await?;
    Ok(inserted.is_some())
}

/// Opens a logical attempt. One row per (job, attempt).
pub async fn insert_attempt(
    conn: &mut PgConnection,
    job_id: Uuid,
    attempt: i32,
    dispatched_at: Timestamp,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO job_attempts (id, job_id, attempt, dispatched_at) VALUES ($1, $2, $3, $4)",
    )
    .bind(Uuid::now_v7())
    .bind(job_id)
    .bind(attempt)
    .bind(dispatched_at)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn find_active_job_id(
    conn: &mut PgConnection,
    shipment_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar::<_, Uuid>(concat!(
        "SELECT id FROM tracking_jobs WHERE shipment_id = $1 AND status IN ",
        active_job_statuses!()
    ))
    .bind(shipment_id)
    .fetch_optional(conn)
    .await
}

#[derive(Debug, sqlx::FromRow)]
pub struct OwnedShipment {
    pub shipment_id: Uuid,
    pub provider_id: Uuid,
    pub tracking_number: String,
    pub current_status: ShipmentStatus,
    /// Set when this generation of the tracking number is closed.
    pub archived_at: Option<Timestamp>,
}

/// Resolves the caller's request to its shipment and locks the shipment row, so a refresh
/// is serialized with any other transaction creating a job for the same shipment.
pub async fn lock_shipment_for_request(
    conn: &mut PgConnection,
    user_id: Uuid,
    request_id: Uuid,
) -> Result<Option<OwnedShipment>, sqlx::Error> {
    sqlx::query_as::<_, OwnedShipment>(
        "SELECT s.id AS shipment_id, s.provider_id, s.tracking_number, s.current_status, s.archived_at
         FROM tracking_requests r
         JOIN shipments s ON s.id = r.shipment_id
         WHERE r.id = $1 AND r.user_id = $2 AND r.status = 'active'
         FOR UPDATE OF s",
    )
    .bind(request_id)
    .bind(user_id)
    .fetch_optional(conn)
    .await
}

/// Cancels the caller's own subscription. Other subscribers of the shipment are unaffected.
pub async fn cancel_request(
    pool: &PgPool,
    user_id: Uuid,
    request_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE tracking_requests
         SET status = 'cancelled', cancelled_at = now(), updated_at = now()
         WHERE id = $1 AND user_id = $2 AND status = 'active'",
    )
    .bind(request_id)
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

// ----------------------------------------------------------------------------- reads

/// A request with its shipment status and its shipment's most recent job (if any).
#[derive(Debug, sqlx::FromRow)]
pub struct RequestRow {
    pub id: Uuid,
    pub provider_code: String,
    pub provider_name: String,
    pub provider_status: String,
    pub tracking_number: String,
    pub reference: Option<String>,
    pub shipment_status: ShipmentStatus,
    pub last_event_at: Option<Timestamp>,
    pub next_poll_at: Option<Timestamp>,
    pub archived_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub eta: Option<Timestamp>,
    pub origin: Option<Value>,
    pub destination: Option<Value>,
    pub weight_value: Option<f64>,
    pub weight_unit: Option<String>,
    pub job_id: Option<Uuid>,
    pub job_status: Option<ExecutionStatus>,
    pub job_attempt: Option<i32>,
    pub job_max_attempts: Option<i32>,
    pub job_trigger: Option<JobTrigger>,
    pub job_outcome: Option<JobOutcome>,
    pub job_last_error_class: Option<ErrorClass>,
    pub job_execution_count: Option<i32>,
    pub job_created_at: Option<Timestamp>,
    pub job_completed_at: Option<Timestamp>,
    // Where the courier stands, for the request's stage (Phase 3, `dto::stage`).
    pub discovery: Option<String>,
    pub waiting_for_login: bool,
    pub build_failure: Option<String>,
    /// The latest new-adapter task of the courier: its status, and when its pull request was
    /// merged.
    pub task_status: Option<String>,
    pub task_merged_at: Option<Timestamp>,
    /// A challenge of the shipment's lookups waits for a person.
    pub needs_person: bool,
    pub under_repair: bool,
    /// The requester's organization has secrets held for this courier and no login in use.
    pub secrets_held: bool,
    /// The requester's email: only in an organization admin's view.
    pub requested_by: Option<String>,
    /// Phase 6: a build paused for a login since, the kinds it asks for, a host the AI asked
    /// for that waits for a platform admin (a host name only, plain by design), and whether
    /// this request's lookups need a login nobody in its scope has given.
    pub needs_login_since: Option<Timestamp>,
    pub credential_kinds: Vec<String>,
    pub pending_host: Option<String>,
    pub login_missing: bool,
}

// `$by` is what `requested_by` shows: NULL for the caller's own requests.
macro_rules! request_select {
    ($by:literal) => {
        concat!(
            "SELECT r.id, p.code AS provider_code, p.name AS provider_name,
                p.status AS provider_status, s.tracking_number, r.reference,
                s.current_status AS shipment_status, s.last_event_at, s.next_poll_at, s.archived_at,
                r.created_at, s.eta, s.origin, s.destination, s.weight_value::float8 AS weight_value,
                s.weight_unit,
                j.id AS job_id, j.status AS job_status, j.attempt AS job_attempt,
                j.max_attempts AS job_max_attempts, j.trigger AS job_trigger, j.outcome AS job_outcome,
                j.last_error_class AS job_last_error_class, j.execution_count AS job_execution_count,
                j.created_at AS job_created_at, j.completed_at AS job_completed_at,
                p.discovery, p.waiting_for_login, p.build_failure,
                t.status AS task_status, t.merged_at AS task_merged_at,
                EXISTS (SELECT 1 FROM human_interventions hi
                          JOIN tracking_jobs hj ON hj.id = hi.job_id
                         WHERE hj.shipment_id = s.id AND hi.status = 'pending') AS needs_person,
                EXISTS (SELECT 1 FROM adapters ra JOIN repair_tasks rt ON rt.adapter_key = ra.key
                         WHERE ra.provider_id = p.id AND rt.kind = 'repair'
                           AND ((rt.status IN ('pending', 'running')
                                 AND rt.created_at > clock_timestamp() - interval '6 hours')
                             OR (rt.status = 'published'
                                 AND (rt.merged_at IS NULL
                                      OR (rt.verification IS NULL
                                          AND rt.merged_at > clock_timestamp() - interval '6 hours')))))
                    AS under_repair,
                (EXISTS (SELECT 1 FROM provider_credentials hc
                          WHERE hc.provider_id = p.id AND hc.organization_id = u.organization_id
                            AND hc.revoked_at IS NULL AND hc.held_at IS NOT NULL
                            AND NOT hc.link_only)
                 AND NOT EXISTS (SELECT 1 FROM provider_credentials ac
                                  WHERE ac.provider_id = p.id
                                    AND ac.organization_id = u.organization_id
                                    AND ac.revoked_at IS NULL AND ac.held_at IS NULL))
                    AS secrets_held,
                p.needs_login_since, p.credential_kinds,
                CASE WHEN p.pending_host_source = 'agent' THEN p.pending_host END AS pending_host,
                (p.credential_mode = 'required'
                 AND NOT EXISTS (SELECT 1 FROM provider_credentials lc
                                  WHERE lc.provider_id = p.id AND lc.revoked_at IS NULL
                                    AND lc.held_at IS NULL
                                    AND lc.organization_id IS NOT DISTINCT FROM
                                        CASE WHEN s.access_scope LIKE 'org:%'
                                             THEN substr(s.access_scope, 5)::uuid END))
                    AS login_missing,
                ",
            $by,
            " AS requested_by
         FROM tracking_requests r
         JOIN users u ON u.id = r.user_id
         JOIN shipments s ON s.id = r.shipment_id
         JOIN providers p ON p.id = s.provider_id
         LEFT JOIN LATERAL (
             SELECT j.*,
                    (SELECT COALESCE(SUM(a.execution_count), 0)::int
                     FROM job_attempts a WHERE a.job_id = j.id) AS execution_count
             FROM tracking_jobs j
             WHERE j.shipment_id = s.id
             ORDER BY j.created_at DESC, j.id DESC
             LIMIT 1
         ) j ON true
         LEFT JOIN LATERAL (
             SELECT t.status, t.merged_at FROM repair_tasks t
              WHERE t.adapter_key = p.code AND t.kind = 'new_provider'
              ORDER BY t.created_at DESC, t.id DESC
              LIMIT 1
         ) t ON true"
        )
    };
}

pub async fn find_request(
    pool: &PgPool,
    user_id: Uuid,
    request_id: Uuid,
) -> Result<Option<RequestRow>, sqlx::Error> {
    sqlx::query_as::<_, RequestRow>(concat!(
        request_select!("NULL::text"),
        " WHERE r.user_id = $1 AND r.status = 'active' AND r.id = $2"
    ))
    .bind(user_id)
    .bind(request_id)
    .fetch_optional(pool)
    .await
}

/// Newest first. `before` is the ID of the last item of the previous page.
pub async fn list_requests(
    pool: &PgPool,
    user_id: Uuid,
    before: Option<Uuid>,
    limit: i64,
) -> Result<Vec<RequestRow>, sqlx::Error> {
    sqlx::query_as::<_, RequestRow>(concat!(
        request_select!("NULL::text"),
        " WHERE r.user_id = $1 AND r.status = 'active'
            AND ($2::uuid IS NULL OR r.id < $2) ORDER BY r.id DESC LIMIT $3"
    ))
    .bind(user_id)
    .bind(before)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Every active request of the users of `organization`, newest first, with who asked: an
/// organization admin's view (Phase 3). Only the organization's own users' requests.
pub async fn list_requests_of_organization(
    pool: &PgPool,
    organization: Uuid,
    before: Option<Uuid>,
    limit: i64,
) -> Result<Vec<RequestRow>, sqlx::Error> {
    sqlx::query_as::<_, RequestRow>(concat!(
        request_select!("u.email"),
        " WHERE u.organization_id = $1 AND r.status = 'active'
            AND ($2::uuid IS NULL OR r.id < $2) ORDER BY r.id DESC LIMIT $3"
    ))
    .bind(organization)
    .bind(before)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// One active request of a user of `organization`, with who asked.
pub async fn find_request_in_organization(
    pool: &PgPool,
    organization: Uuid,
    request_id: Uuid,
) -> Result<Option<RequestRow>, sqlx::Error> {
    sqlx::query_as::<_, RequestRow>(concat!(
        request_select!("u.email"),
        " WHERE u.organization_id = $1 AND r.status = 'active' AND r.id = $2"
    ))
    .bind(organization)
    .bind(request_id)
    .fetch_optional(pool)
    .await
}

/// The shipment of an active request of a user of `organization`: an organization admin reads
/// its events and jobs, read-only (Phase 3).
pub async fn shipment_id_for_request_in_organization(
    pool: &PgPool,
    organization: Uuid,
    request_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT r.shipment_id FROM tracking_requests r JOIN users u ON u.id = r.user_id
          WHERE r.id = $1 AND u.organization_id = $2 AND r.status = 'active'",
    )
    .bind(request_id)
    .bind(organization)
    .fetch_optional(pool)
    .await
}

/// The access check used by the events and jobs endpoints.
pub async fn shipment_id_for_request(
    pool: &PgPool,
    user_id: Uuid,
    request_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT shipment_id FROM tracking_requests WHERE id = $1 AND user_id = $2 AND status = 'active'",
    )
    .bind(request_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await
}

#[derive(Debug, sqlx::FromRow)]
pub struct EventRow {
    pub id: Uuid,
    pub raw_status: String,
    pub raw_description: Option<String>,
    pub normalized_status: ShipmentStatus,
    pub occurred_at: Timestamp,
    pub location: Option<Value>,
}

/// The order the status is chosen in (`events::recompute_shipment_status`), for alias `$a`.
macro_rules! event_order {
    ($a:literal) => {
        concat!(
            "CASE WHEN ",
            $a,
            ".occurred_at > ",
            $a,
            ".created_at + interval '1 day' THEN ",
            $a,
            ".created_at ELSE ",
            $a,
            ".occurred_at END, ",
            $a,
            ".occurred_at, ",
            $a,
            ".id"
        )
    };
}

/// Oldest first, at most `limit`, after the event `after` (the last of the previous page;
/// bug fixes 4c4: a shipment's whole history came in one answer).
pub async fn list_events(
    pool: &PgPool,
    shipment_id: Uuid,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<EventRow>, sqlx::Error> {
    sqlx::query_as::<_, EventRow>(concat!(
        "SELECT e.id, e.raw_status, e.raw_description, e.normalized_status, e.occurred_at, e.location
         FROM tracking_events e
         WHERE e.shipment_id = $1
           AND ($2::uuid IS NULL OR (",
        event_order!("e"),
        ") > (SELECT ",
        event_order!("c"),
        " FROM tracking_events c WHERE c.id = $2 AND c.shipment_id = $1))
         ORDER BY ",
        event_order!("e"),
        " LIMIT $3"
    ))
    .bind(shipment_id)
    .bind(after)
    .bind(limit)
    .fetch_all(pool)
    .await
}

#[derive(Debug, sqlx::FromRow)]
pub struct JobRow {
    pub id: Uuid,
    pub status: ExecutionStatus,
    pub attempt: i32,
    pub max_attempts: i32,
    pub trigger: JobTrigger,
    pub outcome: Option<JobOutcome>,
    pub last_error_class: Option<ErrorClass>,
    pub execution_count: i32,
    pub created_at: Timestamp,
    pub completed_at: Option<Timestamp>,
}

macro_rules! job_select {
    () => {
        "SELECT j.id, j.status, j.attempt, j.max_attempts, j.trigger, j.outcome, j.last_error_class,
                (SELECT COALESCE(SUM(a.execution_count), 0)::int
                 FROM job_attempts a WHERE a.job_id = j.id) AS execution_count,
                j.created_at, j.completed_at
         FROM tracking_jobs j"
    };
}

/// Newest first, at most `limit`, after the job `after` (the last of the previous page; bug
/// fixes 4c4: a shipment polled for months has thousands).
pub async fn list_jobs(
    pool: &PgPool,
    shipment_id: Uuid,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<JobRow>, sqlx::Error> {
    sqlx::query_as::<_, JobRow>(concat!(
        job_select!(),
        " WHERE j.shipment_id = $1
            AND ($2::uuid IS NULL
                 OR (j.created_at, j.id) < (SELECT c.created_at, c.id FROM tracking_jobs c
                                             WHERE c.id = $2 AND c.shipment_id = $1))
          ORDER BY j.created_at DESC, j.id DESC LIMIT $3"
    ))
    .bind(shipment_id)
    .bind(after)
    .bind(limit)
    .fetch_all(pool)
    .await
}

pub async fn latest_job(pool: &PgPool, shipment_id: Uuid) -> Result<Option<JobRow>, sqlx::Error> {
    sqlx::query_as::<_, JobRow>(concat!(
        job_select!(),
        " WHERE j.shipment_id = $1 ORDER BY j.created_at DESC, j.id DESC LIMIT 1"
    ))
    .bind(shipment_id)
    .fetch_optional(pool)
    .await
}
