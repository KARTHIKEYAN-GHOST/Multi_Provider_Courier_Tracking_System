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
    /// The number was given again with a kind not tried before, and is looked up again
    /// (2026-12-10).
    #[sqlx(default)]
    pub rekinded: bool,
}

/// Finds the active shipment for (provider, tracking number), or creates it.
///
/// Two spellings of one number ("AB 12", "ab-12") are one shipment: an existing row is found
/// by `number_key`, and a transaction-scoped advisory lock on (provider, key, scope) stops two
/// spellings arriving together from inserting two rows. The first spelling stays the stored
/// one, unless the courier never found it and another spelling arrives (then that one is
/// tried). The row is returned locked (`FOR UPDATE`, or `DO UPDATE` on insert), so concurrent
/// requests for the same shipment run one after another for the rest of their transactions,
/// which is what makes "one job per shipment" hold.
pub async fn upsert_active_shipment(
    conn: &mut PgConnection,
    provider_id: Uuid,
    tracking_number: &str,
    number_type: Option<&str>,
    access_scope: &str,
) -> Result<ShipmentRef, sqlx::Error> {
    let key = crate::domain::tracking_number::match_key(tracking_number);
    sqlx::query(
        "SELECT pg_advisory_xact_lock(
                    hashtextextended('shipment:' || $1::text || ':' || $2 || ':' || $3, 0))",
    )
    .bind(provider_id)
    .bind(&key)
    .bind(access_scope)
    .execute(&mut *conn)
    .await?;
    // The same number given again with another kind ("319823622 (LRN)" after a bare
    // "319823622" the courier did not know; 2026-12-10, Delhivery tracks an LRN apart from an
    // AWB): the kind is the user's latest word, and the number is looked up again; only for a
    // kind not tried before, so switching back and forth starts nothing (review). Before the
    // update below, which fills a missing kind in.
    let rekinded = sqlx::query(
        "UPDATE shipments s SET number_type = $4,
                kinds_tried = s.kinds_tried || ARRAY[COALESCE(s.number_type, ''), $4],
                not_found_checks = 0, number_not_found_at = NULL, lookup_number = NULL,
                padding_tried = false,
                next_poll_at = LEAST(COALESCE(s.next_poll_at, clock_timestamp()),
                                     clock_timestamp())
          WHERE s.id = (SELECT id FROM shipments
                         WHERE provider_id = $1 AND access_scope = $3 AND archived_at IS NULL
                           AND (number_key = $2 OR (number_key_version = 1 AND number_key = $5))
                         ORDER BY created_at LIMIT 1)
            AND $4::text IS NOT NULL
            AND s.number_type IS DISTINCT FROM $4
            AND NOT ($4 = ANY(s.kinds_tried))
            AND (s.not_found_checks > 0 OR s.number_not_found_at IS NOT NULL)
            AND NOT EXISTS (SELECT 1 FROM tracking_events e WHERE e.shipment_id = s.id)",
    )
    .bind(provider_id)
    .bind(&key)
    .bind(access_scope)
    .bind(number_type)
    .bind(crate::domain::tracking_number::legacy_key(tracking_number))
    .execute(&mut *conn)
    .await?
    .rows_affected();
    let found = sqlx::query_as::<_, ShipmentRef>(
        "UPDATE shipments SET updated_at = now(), number_type = COALESCE(number_type, $4)
          WHERE id = (SELECT id FROM shipments
                       WHERE provider_id = $1 AND access_scope = $3 AND archived_at IS NULL
                         -- A row stored before Phase 9 still holds its old key until
                         -- maintenance rewrites it (A12).
                         AND (number_key = $2 OR (number_key_version = 1 AND number_key = $5))
                       ORDER BY created_at LIMIT 1 FOR UPDATE)
          RETURNING id, current_status",
    )
    .bind(provider_id)
    .bind(&key)
    .bind(access_scope)
    .bind(number_type)
    .bind(crate::domain::tracking_number::legacy_key(tracking_number))
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(found) = found {
        // A spelling the courier never found, given again in another spelling: the new one is
        // looked up instead, with its own label (review of Phase 7.3). Otherwise the first
        // requester's wrong spelling ("AB-12345" for a courier that knows "AB12345", or a
        // fullwidth one) was the only one ever sent, for every organization sharing the
        // shipment, and retyping the right one could not fix it. A shipment the courier has
        // shown keeps the spelling it answered to.
        sqlx::query(
            "UPDATE shipments s SET tracking_number = $2, number_type = $3,
                    not_found_checks = 0, number_not_found_at = NULL, lookup_number = NULL,
                    padding_tried = false,
                    -- Looked up again soon: the old spelling may have stopped its polling.
                    next_poll_at = LEAST(COALESCE(s.next_poll_at, clock_timestamp()),
                                         clock_timestamp())
              WHERE s.id = $1 AND s.tracking_number <> $2
                AND (s.not_found_checks > 0 OR s.number_not_found_at IS NOT NULL)
                AND NOT EXISTS (SELECT 1 FROM tracking_events e WHERE e.shipment_id = s.id)
                AND NOT EXISTS (SELECT 1 FROM shipments o
                                 WHERE o.provider_id = s.provider_id
                                   AND o.access_scope = s.access_scope
                                   AND o.tracking_number = $2 AND o.archived_at IS NULL)",
        )
        .bind(found.id)
        .bind(tracking_number)
        .bind(number_type)
        .execute(&mut *conn)
        .await?;
        if rekinded > 0 {
            // A courier being built that said it did not know this number (its proof) tries
            // it again: the new kind may be what its site wanted. Bounded by the kinds there
            // are (review: a respelling, unbounded, never starts a build again).
            sqlx::query(
                "UPDATE providers SET proof_numbers = array_remove(proof_numbers, $2)
                  WHERE id = $1 AND $2 = ANY(proof_numbers)",
            )
            .bind(provider_id)
            .bind(&key)
            .execute(&mut *conn)
            .await?;
        }
        return Ok(ShipmentRef {
            rekinded: rekinded > 0,
            ..found
        });
    }
    sqlx::query_as::<_, ShipmentRef>(
        "INSERT INTO shipments (id, provider_id, tracking_number, access_scope, number_key,
                                number_type)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (provider_id, tracking_number, access_scope) WHERE archived_at IS NULL
         DO UPDATE SET updated_at = now()
         RETURNING id, current_status",
    )
    .bind(Uuid::now_v7())
    .bind(provider_id)
    .bind(tracking_number)
    .bind(access_scope)
    .bind(&key)
    .bind(number_type)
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
         WHERE r.id = $1 AND r.user_id = $2 AND r.status = 'active' AND s.inputs IS NULL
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
    cancel_request_as(pool, user_id, None, request_id).await
}

/// Cancels a subscription: the caller's own, or, for an organization's admin
/// (`admin_of`), one of a user of their organization (Phase 9, A23: a colleague left or is
/// away). Anyone else's is not found.
pub async fn cancel_request_as(
    pool: &PgPool,
    user_id: Uuid,
    admin_of: Option<Uuid>,
    request_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE tracking_requests
         SET status = 'cancelled', cancelled_at = now(), updated_at = now()
         WHERE id = $1 AND status = 'active'
           -- A run of a task is removed by `services::tasks`, once it has ended.
           AND NOT EXISTS (SELECT 1 FROM shipments rs
                           WHERE rs.id = shipment_id AND rs.inputs IS NOT NULL)
           AND (user_id = $2
                OR ($3::uuid IS NOT NULL
                    AND user_id IN (SELECT id FROM users WHERE organization_id = $3)))",
    )
    .bind(request_id)
    .bind(user_id)
    .bind(admin_of)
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
    pub more_details: Option<String>,
    pub details_events: Option<Value>,
    pub details_at: Option<Timestamp>,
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
    /// DAF Phase 3: the job's run state and its last challenge's kind (progress, exception).
    pub job_run_state: Option<String>,
    pub job_challenge_kind: Option<String>,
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
    /// The kind of the newest such challenge (`otp`, `captcha`, `login`, `relogin`,
    /// `session`), and whether the requester may answer one of them (Phase 10, B3/B4): a
    /// challenge on the platform's own login is answered by its staff only.
    pub needs_person_kind: Option<String>,
    pub requester_answers: bool,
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
    /// How many times the courier said it does not know the number (none once it showed the
    /// shipment), and the label this requester gave with the number ("LR").
    pub not_found_checks: i32,
    pub number_type: Option<String>,
    /// A failed build of the courier starts again by itself then (Phase 7.4).
    pub next_round_at: Option<Timestamp>,
    /// Phase 9 (0b): when the build of the courier showed this shipment's first result, and
    /// whether the courier is switched on (an admin may switch it off).
    pub first_result_at: Option<Timestamp>,
    pub provider_enabled: bool,
    /// Phase 9: the courier's breaker is open until then (A17), its site shows a bot wall since
    /// (A19), it closed its tracking (retired) and names a successor.
    pub breaker_until: Option<Timestamp>,
    pub bot_wall_since: Option<Timestamp>,
    pub retired_at: Option<Timestamp>,
    pub successor_name: Option<String>,
    /// The spelling the courier knows the number by (A12, zero padding), when not as typed.
    pub lookup_number: Option<String>,
    /// The courier's number examples (Phase 7.3): a not-found number of another recognised
    /// format is named for what it looks like (A13).
    pub number_examples: Vec<String>,
    /// The courier's newest event (A9): its wording, time and status (UNKNOWN: not classified).
    pub latest_raw_status: Option<String>,
    pub latest_raw_description: Option<String>,
    pub latest_occurred_at: Option<Timestamp>,
    pub latest_normalized: Option<ShipmentStatus>,
    /// The courier's last build try or site search failed and the next starts then
    /// (2026-12-09); null while one runs, or when none failed. `retry_offline`: that try could
    /// not reach the internet.
    pub retry_at: Option<Timestamp>,
    pub retry_offline: bool,
    /// A task of the courier (search, build or repair) is waiting or running.
    pub task_open: bool,
    /// An early first result is shown to this request (2026-12-09).
    pub early_result: bool,
    /// The kind of the newest question the build of this request's courier asks that this
    /// request's user may answer (`otp`, `captcha`, `login`; 2026-12-09: the requester answers
    /// a first build's code, CAPTCHA or sign-in). None when none waits for them.
    pub build_question_kind: Option<String>,
    /// The courier has an adapter (its worker registered, or its migration ran): a merged
    /// build is being installed even before the Engine learns of the merge (2026-12-09).
    pub adapter_ready: bool,
    /// The courier is live, the request has no result yet and its lookup starts within a few
    /// minutes (its shipment is due, or the courier went live minutes ago and its worker is
    /// starting): `courier track` keeps waiting (2026-12-09).
    pub lookup_soon: bool,
    /// What the AI proposed the courier's newest wording means, while no admin decided
    /// (2026-12-09): shown as provisional, never applied.
    pub latest_proposed: Option<ShipmentStatus>,
}

// Whether the manual event `$e` may be seen through a request of user `$u` (a `users` row):
// only inside the recording organization (D6); a user of no organization sees only what they
// recorded themselves. Courier events are seen by every subscriber.
macro_rules! manual_seen_by {
    ($e:literal, $u:literal) => {
        concat!(
            "((",
            $u,
            ".organization_id IS NOT NULL AND ",
            $e,
            ".organization_id = ",
            $u,
            ".organization_id) OR (",
            $u,
            ".organization_id IS NULL AND ",
            $e,
            ".organization_id IS NULL AND ",
            $e,
            ".recorded_by = ",
            $u,
            ".id))"
        )
    };
}

// `$by` is what `requested_by` shows: NULL for the caller's own requests.
macro_rules! request_select {
    ($by:literal) => {
        concat!(
            "SELECT r.id, p.code AS provider_code, p.name AS provider_name,
                p.status AS provider_status, s.tracking_number, r.reference,
                -- The newer of the courier's status and an update the owner's organization
                -- recorded by hand (Phase 7.2): the shared shipment itself never changes.
                CASE WHEN m.occurred_at IS NOT NULL
                          AND (s.last_event_at IS NULL OR m.occurred_at > s.last_event_at)
                     THEN m.normalized_status ELSE s.current_status END AS shipment_status,
                GREATEST(s.last_event_at, m.occurred_at, eb.occurred_at) AS last_event_at,
                s.next_poll_at, s.archived_at,
                r.created_at, s.eta, s.origin, s.destination, s.weight_value::float8 AS weight_value,
                s.weight_unit, s.more_details, r.details_events, r.details_at,
                j.id AS job_id, j.status AS job_status, j.attempt AS job_attempt,
                j.max_attempts AS job_max_attempts, j.trigger AS job_trigger, j.outcome AS job_outcome,
                j.last_error_class AS job_last_error_class, j.execution_count AS job_execution_count,
                j.created_at AS job_created_at, j.completed_at AS job_completed_at,
                j.run_state AS job_run_state, (SELECT hk.kind FROM human_interventions hk WHERE hk.job_id = j.id ORDER BY hk.created_at DESC, hk.id DESC LIMIT 1) AS job_challenge_kind,
                p.discovery, p.waiting_for_login, p.build_failure,
                t.status AS task_status, t.merged_at AS task_merged_at,
                -- An expired challenge waits for nobody (2026-12-09).
                EXISTS (SELECT 1 FROM human_interventions hi
                          JOIN tracking_jobs hj ON hj.id = hi.job_id
                         WHERE hj.shipment_id = s.id AND hi.status = 'pending'
                           AND hi.expires_at > clock_timestamp()) AS needs_person,
                (SELECT hi.kind FROM human_interventions hi
                   JOIN tracking_jobs hj ON hj.id = hi.job_id
                  WHERE hj.shipment_id = s.id AND hi.status = 'pending'
                    AND hi.expires_at > clock_timestamp()
                  ORDER BY hi.created_at DESC, hi.id DESC LIMIT 1) AS needs_person_kind,
                -- Who may answer, as `interventions::visible_to_caller` says, for the requester.
                EXISTS (SELECT 1 FROM human_interventions hi
                          JOIN tracking_jobs hj ON hj.id = hi.job_id
                         WHERE hj.shipment_id = s.id AND hi.status = 'pending'
                           AND hi.expires_at > clock_timestamp()
                           AND u.status = 'active'
                           AND (u.role = 'admin'
                                OR (hi.organization_id IS NOT NULL
                                    AND hi.organization_id = u.organization_id
                                    AND (u.role = 'org_admin' OR hi.requester_id = u.id))
                                OR (hi.organization_id IS NULL
                                    AND hi.kind IN ('captcha', 'otp', 'session')
                                    AND hi.requester_id = u.id))) AS requester_answers,
                EXISTS (SELECT 1 FROM adapters ra JOIN repair_tasks rt ON rt.adapter_key = ra.key
                         WHERE ra.provider_id = p.id AND rt.kind = 'repair'
                           AND ((rt.status IN ('pending', 'running')
                                 AND NOT rt.request ? 'handoff_job'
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
                                    AND lc.held_at IS NULL AND lc.unreadable_at IS NULL
                                    AND lc.organization_id IS NOT DISTINCT FROM
                                        CASE WHEN s.access_scope LIKE 'org:%'
                                             THEN substr(s.access_scope, 5)::uuid END))
                    AS login_missing,
                s.not_found_checks, r.number_type, p.next_round_at,
                s.first_result_at, p.enabled AS provider_enabled,
                CASE WHEN p.breaker_until > clock_timestamp() THEN p.breaker_until END
                    AS breaker_until,
                p.bot_wall_since, p.retired_at,
                (SELECT sp.name FROM providers sp WHERE sp.id = p.successor_id) AS successor_name,
                s.lookup_number, p.number_examples,
                ce.raw_status AS latest_raw_status, ce.raw_description AS latest_raw_description,
                ce.occurred_at AS latest_occurred_at, ce.normalized_status AS latest_normalized,
                CASE WHEN p.status = 'building' AND lt.status = 'failed' AND NOT lt.dry_run
                          AND lt.retry_at > clock_timestamp() THEN lt.retry_at END AS retry_at,
                (lt.status = 'failed' AND lt.failure_reason = '",
            crate::network_unreachable_failure!(),
            "') IS TRUE AS retry_offline,
                EXISTS (SELECT 1 FROM repair_tasks ot
                         WHERE ot.status IN ('pending', 'running')
                           AND (ot.adapter_key = p.code
                                OR ot.adapter_key IN (SELECT a2.key FROM adapters a2
                                                       WHERE a2.provider_id = p.id)))
                    AS task_open,
                eb.occurred_at IS NOT NULL AS early_result,
                (SELECT bi.kind FROM human_interventions bi
                   JOIN repair_tasks bt ON bt.id = bi.repair_task_id
                  WHERE bt.kind = 'new_provider' AND bt.adapter_key = p.code
                    AND bi.status = 'pending' AND bi.expires_at > clock_timestamp()
                    AND u.status = 'active'
                    -- Who may answer, as `interventions::visible_to_caller` says.
                    AND (u.role = 'admin'
                         OR (bi.organization_id IS NOT NULL
                             AND bi.organization_id = u.organization_id
                             AND (u.role = 'org_admin' OR bi.requester_id = u.id))
                         OR (bi.organization_id IS NULL AND bi.requester_id = u.id))
                  ORDER BY bi.created_at DESC, bi.id DESC LIMIT 1) AS build_question_kind,
                EXISTS (SELECT 1 FROM adapters ad WHERE ad.provider_id = p.id) AS adapter_ready,
                (p.status = 'live' AND p.enabled AND s.archived_at IS NULL
                 AND s.last_event_at IS NULL
                 AND s.current_status NOT IN ('DELIVERED', 'RETURNED')
                 -- No lookup of the shipment ended since the request was made.
                 AND NOT EXISTS (SELECT 1 FROM tracking_jobs dj
                                  WHERE dj.shipment_id = s.id
                                    AND dj.status IN ('COMPLETED', 'FAILED', 'CANCELLED', 'EXPIRED')
                                    AND dj.completed_at >= r.created_at)
                 -- A courier that is never polled has no next time: no, not null.
                 AND (COALESCE(s.next_poll_at <= clock_timestamp() + interval '3 minutes', false)
                      OR EXISTS (SELECT 1 FROM adapters na
                                  WHERE na.provider_id = p.id
                                    AND na.created_at > clock_timestamp() - interval '10 minutes')))
                    AS lookup_soon,
                (SELECT mp.normalized_status FROM status_mapping_proposals mp
                  WHERE mp.provider_id = p.id AND mp.raw_status = ce.raw_status
                    AND mp.status = 'proposed'
                  ORDER BY mp.created_at DESC LIMIT 1) AS latest_proposed,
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
         ) t ON true
         LEFT JOIN LATERAL (
             SELECT me.normalized_status,
                    LEAST(me.occurred_at, me.created_at + interval '1 day') AS occurred_at
               FROM tracking_events me
              WHERE me.shipment_id = s.id AND me.source = 'manual'
                AND me.normalized_status <> 'UNKNOWN' AND ",
            manual_seen_by!("me", "u"),
            "
              ORDER BY LEAST(me.occurred_at, me.created_at + interval '1 day') DESC, me.id DESC
              LIMIT 1
         ) m ON true
         -- What the courier says now (A9): its newest event, classified or not.
         LEFT JOIN LATERAL (
             SELECT ce.raw_status, ce.raw_description, ce.occurred_at, ce.normalized_status
               FROM tracking_events ce
              WHERE ce.shipment_id = s.id AND ce.withdrawn_at IS NULL
                AND (ce.source = 'courier'
                     -- An early first result of this request's party (2026-12-09), while the
                     -- courier showed nothing itself.
                     OR (ce.source = 'early' AND s.last_event_at IS NULL AND ",
            manual_seen_by!("ce", "u"),
            "))
              ORDER BY event_rank_time(ce.occurred_at, ce.created_at, ce.time_precision) DESC,
                       ce.occurred_at DESC, ce.id DESC
              LIMIT 1
         ) ce ON true
         -- The newest early first result this request's party may see (2026-12-09).
         LEFT JOIN LATERAL (
             SELECT max(event_rank_time(ee.occurred_at, ee.created_at, ee.time_precision))
                        AS occurred_at
               FROM tracking_events ee
              WHERE ee.shipment_id = s.id AND ee.source = 'early' AND s.last_event_at IS NULL
                AND ",
            manual_seen_by!("ee", "u"),
            "
         ) eb ON true
         -- The courier's newest search or build try, and when the next may start.
         LEFT JOIN LATERAL (
             SELECT lt.status, lt.failure_reason, lt.dry_run, ",
            crate::next_try_at!("lt", 10),
            " AS retry_at
               FROM repair_tasks lt
              WHERE lt.adapter_key = p.code AND lt.kind IN ('discover', 'new_provider')
              ORDER BY lt.created_at DESC, lt.id DESC
              LIMIT 1
         ) lt ON true"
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
        " WHERE r.user_id = $1 AND r.status = 'active' AND s.inputs IS NULL AND r.id = $2"
    ))
    .bind(user_id)
    .bind(request_id)
    .fetch_optional(pool)
    .await
}

/// Newest first. `before` is the ID of the last item of the previous page. Runs of general
/// tasks (`services::tasks`) are no tracking requests: no read here returns one.
pub async fn list_requests(
    pool: &PgPool,
    user_id: Uuid,
    before: Option<Uuid>,
    limit: i64,
) -> Result<Vec<RequestRow>, sqlx::Error> {
    sqlx::query_as::<_, RequestRow>(concat!(
        request_select!("NULL::text"),
        " WHERE r.user_id = $1 AND r.status = 'active' AND s.inputs IS NULL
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
        " WHERE u.organization_id = $1 AND r.status = 'active' AND s.inputs IS NULL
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
        " WHERE u.organization_id = $1 AND r.status = 'active' AND s.inputs IS NULL AND r.id = $2"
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
          WHERE r.id = $1 AND u.organization_id = $2 AND r.status = 'active'
            AND NOT EXISTS (SELECT 1 FROM shipments rs
                           WHERE rs.id = r.shipment_id AND rs.inputs IS NOT NULL)",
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
        "SELECT r.shipment_id FROM tracking_requests r
          WHERE r.id = $1 AND r.user_id = $2 AND r.status = 'active'
            AND NOT EXISTS (SELECT 1 FROM shipments rs
                           WHERE rs.id = r.shipment_id AND rs.inputs IS NOT NULL)",
    )
    .bind(request_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await
}

/// Any user's active request, with who asked: a platform admin's view (2026-12-09: the
/// platform's admins answer the challenges of every request, so they read every request).
pub async fn find_request_any(
    pool: &PgPool,
    request_id: Uuid,
) -> Result<Option<RequestRow>, sqlx::Error> {
    sqlx::query_as::<_, RequestRow>(concat!(
        request_select!("u.email"),
        " WHERE r.status = 'active' AND s.inputs IS NULL AND r.id = $1"
    ))
    .bind(request_id)
    .fetch_optional(pool)
    .await
}

/// Every user's active requests, newest first, with who asked: a platform admin's view.
pub async fn list_all_requests(
    pool: &PgPool,
    before: Option<Uuid>,
    limit: i64,
) -> Result<Vec<RequestRow>, sqlx::Error> {
    sqlx::query_as::<_, RequestRow>(concat!(
        request_select!("u.email"),
        " WHERE r.status = 'active' AND s.inputs IS NULL
            AND ($1::uuid IS NULL OR r.id < $1) ORDER BY r.id DESC LIMIT $2"
    ))
    .bind(before)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// The shipment of any user's active request: a platform admin reads its events, jobs and
/// challenges.
pub async fn shipment_id_for_any_request(
    pool: &PgPool,
    request_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT r.shipment_id FROM tracking_requests r
          WHERE r.id = $1 AND r.status = 'active'
            AND NOT EXISTS (SELECT 1 FROM shipments rs
                           WHERE rs.id = r.shipment_id AND rs.inputs IS NOT NULL)",
    )
    .bind(request_id)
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
    /// `courier`, or `manual`: recorded by a user (Phase 7.2), with the recorder's email.
    pub source: String,
    pub recorded_by: Option<String>,
    /// `exact`, `date` (the courier gave a day only) or `none` (no date: when it was seen).
    pub time_precision: String,
    /// The courier stopped showing it (A6): kept, marked, no longer the status.
    pub withdrawn: bool,
}

/// The order the status is chosen in (`events::recompute_shipment_status`), for alias `$a`.
macro_rules! event_order {
    ($a:literal) => {
        concat!(
            "event_rank_time(",
            $a,
            ".occurred_at, ",
            $a,
            ".created_at, ",
            $a,
            ".time_precision), ",
            $a,
            ".occurred_at, ",
            $a,
            ".id"
        )
    };
}

/// Oldest first, at most `limit`, after the event `after` (the last of the previous page;
/// bug fixes 4c4: a shipment's whole history came in one answer). The courier's events, and
/// the updates recorded by hand that the owner of `request_id` may see (Phase 7.2).
pub async fn list_events(
    pool: &PgPool,
    shipment_id: Uuid,
    request_id: Uuid,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<EventRow>, sqlx::Error> {
    sqlx::query_as::<_, EventRow>(concat!(
        "SELECT e.id, e.raw_status, e.raw_description, e.normalized_status, e.occurred_at,
                e.location, e.source, ru.email AS recorded_by, e.time_precision,
                e.withdrawn_at IS NOT NULL AS withdrawn
         FROM tracking_events e
         LEFT JOIN users ru ON ru.id = e.recorded_by
         WHERE e.shipment_id = $1
           AND (e.source = 'courier'
                OR (EXISTS (SELECT 1 FROM tracking_requests vr JOIN users vu ON vu.id = vr.user_id
                             WHERE vr.id = $4 AND ",
        manual_seen_by!("e", "vu"),
        ")
                    -- An early first result only while the courier showed nothing itself.
                    AND (e.source = 'manual'
                         OR NOT EXISTS (SELECT 1 FROM shipments es
                                         WHERE es.id = e.shipment_id
                                           AND es.last_event_at IS NOT NULL))))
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
    .bind(request_id)
    .fetch_all(pool)
    .await
}

/// One event, as the event list shows it.
pub async fn event_by_id(pool: &PgPool, id: Uuid) -> Result<Option<EventRow>, sqlx::Error> {
    sqlx::query_as::<_, EventRow>(
        "SELECT e.id, e.raw_status, e.raw_description, e.normalized_status, e.occurred_at,
                e.location, e.source, ru.email AS recorded_by, e.time_precision,
                e.withdrawn_at IS NOT NULL AS withdrawn
           FROM tracking_events e LEFT JOIN users ru ON ru.id = e.recorded_by
          WHERE e.id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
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
    /// DAF Phase 3: the run state (migration 0075) and the last challenge's kind.
    pub run_state: String,
    pub challenge_kind: Option<String>,
}

macro_rules! job_select {
    () => {
        "SELECT j.id, j.status, j.attempt, j.max_attempts, j.trigger, j.outcome, j.last_error_class,
                (SELECT COALESCE(SUM(a.execution_count), 0)::int
                 FROM job_attempts a WHERE a.job_id = j.id) AS execution_count,
                j.created_at, j.completed_at,
                j.run_state, (SELECT hk.kind FROM human_interventions hk WHERE hk.job_id = j.id ORDER BY hk.created_at DESC, hk.id DESC LIMIT 1) AS challenge_kind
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
