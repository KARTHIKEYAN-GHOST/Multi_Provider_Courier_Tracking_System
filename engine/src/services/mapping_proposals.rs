//! Review_1 part 3c: the AI proposes what a courier's unmapped wordings mean; a platform admin
//! accepts or rejects each proposal.
//!
//! The AI repair service asks for a batch of wordings ([`wanted`]): ones events carry, no
//! mapping covers, and nobody has decided on (no open or rejected proposal, no "unsure" in the
//! last week). It asks its model once and sends back what the model thinks ([`propose`]) with
//! the tokens that used, which count for the platform's daily cap. A proposal is only ever a
//! suggestion: nothing is mapped until an admin accepts it ([`accept`]), and then it goes
//! through `mappings::set_mapping_on` like any mapping, audited. A person is told by a
//! `needs_person` alert (reason `mapping_proposed`, once a day).
//!
//! What comes back is the model's answer and untrusted: only wordings of the batch are taken,
//! only the seven known statuses, and its reason is kept only if it is safe to show.

use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::credentials::{Audit, audit};
use super::mappings::{self, Applied, MappingError};
use super::spend::Limits;
use crate::domain::ShipmentStatus;
use crate::timestamp::Timestamp;

/// Wordings in one batch.
pub const BATCH: i64 = 20;
/// The most tokens one batch may use.
pub const BATCH_TOKENS: i64 = 50_000;
/// An "unsure" answer is asked again after this many days.
pub const UNSURE_DAYS: i32 = 7;
/// The longest reason kept, in characters.
pub const MAX_REASON: usize = 300;

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Wording {
    pub provider_code: String,
    pub provider_name: String,
    /// Courier text: untrusted. Only the status wording goes to the model, never the event's
    /// description (it often names the recipient: "Delivered to ...").
    pub raw_status: String,
    pub events: i64,
}

#[derive(Debug, Serialize)]
pub struct Batch {
    /// The most tokens the batch may use.
    pub token_budget: i64,
    pub wordings: Vec<Wording>,
}

/// The next wordings to ask the AI about; None when there are none, or the platform's tokens
/// for the day are used up.
pub async fn wanted(pool: &PgPool, limits: Limits) -> Result<Option<Batch>, sqlx::Error> {
    let left: Option<i64> = if limits.tokens_per_day == 0 {
        None
    } else {
        Some(
            sqlx::query_scalar(
                "SELECT $1 - coalesce(sum(input_tokens + output_tokens), 0)::bigint
               FROM ai_usage WHERE recorded_at > now() - interval '24 hours'",
            )
            .bind(limits.tokens_per_day)
            .fetch_one(pool)
            .await?,
        )
    };
    if left.is_some_and(|left| left <= 0) {
        return Ok(None);
    }
    let wordings: Vec<Wording> = sqlx::query_as(
        "SELECT p.code AS provider_code, p.name AS provider_name, e.raw_status, count(*) AS events
           FROM tracking_events e
           JOIN shipments s ON s.id = e.shipment_id
           JOIN providers p ON p.id = s.provider_id
          WHERE e.normalized_status = 'UNKNOWN' AND e.source = 'courier'
            AND e.withdrawn_at IS NULL
            -- A wording that still holds a long number or an address (A15: masking could not
            -- recognise it) never goes to the AI model.
            AND e.raw_status !~ '[0-9]{7}' AND strpos(e.raw_status, '@') = 0
            AND NOT EXISTS (SELECT 1 FROM provider_status_mappings m
                             WHERE m.provider_id = p.id AND m.raw_status = e.raw_status)
            AND NOT EXISTS (SELECT 1 FROM status_mapping_proposals o
                             WHERE o.provider_id = p.id AND o.raw_status = e.raw_status
                               AND (o.status IN ('proposed', 'rejected')
                                    OR (o.status = 'unsure'
                                        AND o.created_at > now() - make_interval(days => $2))))
          GROUP BY p.code, p.name, e.raw_status
          ORDER BY count(*) DESC, p.code, e.raw_status
          LIMIT $1",
    )
    .bind(BATCH)
    .bind(UNSURE_DAYS)
    .fetch_all(pool)
    .await?;
    if wordings.is_empty() {
        return Ok(None);
    }
    Ok(Some(Batch {
        token_budget: left.map_or(BATCH_TOKENS, |left| left.min(BATCH_TOKENS)),
        wordings,
    }))
}

/// What the AI thinks one wording means. `normalized_status` None: it could not tell.
#[derive(Debug, Clone)]
pub struct Proposal {
    pub provider_code: String,
    pub raw_status: String,
    pub normalized_status: Option<ShipmentStatus>,
    pub reason: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Proposed {
    /// New proposals waiting for an admin.
    pub proposed: u64,
    /// Wordings the AI could not tell.
    pub unsure: u64,
    /// Ones not taken: not an unmapped wording, already decided, or UNKNOWN.
    pub ignored: u64,
}

/// The reason, if it is safe to show, cut to `MAX_REASON` characters.
fn kept_reason(reason: Option<&str>) -> Option<String> {
    let reason = reason?.trim();
    if reason.is_empty() || reason.chars().any(crate::text::unsafe_to_show) {
        return None;
    }
    Some(reason.chars().take(MAX_REASON).collect())
}

/// Stores the AI's answers and the tokens they used (the platform's).
pub async fn propose(
    pool: &PgPool,
    model: Option<&str>,
    input_tokens: i64,
    output_tokens: i64,
    proposals: &[Proposal],
) -> Result<Proposed, sqlx::Error> {
    let mut tx = pool.begin().await?;
    if input_tokens > 0 || output_tokens > 0 {
        sqlx::query("INSERT INTO ai_usage (id, input_tokens, output_tokens) VALUES ($1, $2, $3)")
            .bind(Uuid::now_v7())
            .bind(input_tokens)
            .bind(output_tokens)
            .execute(&mut *tx)
            .await?;
    }
    if input_tokens > 0 || output_tokens > 0 {
        // One batch of proposals is one agent session, over when it is stored (13 record 7).
        sqlx::query(
            "INSERT INTO agent_sessions (session_ref, purpose, model, tokens_in, tokens_out,
                                         reports, usage_source, ended_at, outcome)
             VALUES ($1, 'candidate_proposal', $2, $3, $4, 1, 'host_accounting', now(), 'delivered')",
        )
        .bind(Uuid::now_v7())
        .bind(crate::services::spend::session_model(model))
        .bind(input_tokens)
        .bind(output_tokens)
        .execute(&mut *tx)
        .await?;
    }
    let model = model
        .map(str::trim)
        .filter(|m| !m.is_empty() && !m.chars().any(crate::text::unsafe_to_show))
        .map(|m| m.chars().take(200).collect::<String>());
    let mut done = Proposed::default();
    for proposal in proposals {
        let status = match proposal.normalized_status {
            Some(ShipmentStatus::Unknown) => {
                done.ignored += 1;
                continue;
            }
            Some(_) => "proposed",
            None => "unsure",
        };
        let added = add(&mut tx, proposal, status, model.as_deref()).await?;
        match (added, status) {
            (false, _) => done.ignored += 1,
            (true, "proposed") => done.proposed += 1,
            (true, _) => done.unsure += 1,
        }
    }
    if done.proposed > 0 {
        sqlx::query(
            "SELECT raise_alert('needs_person', NULL,
                                jsonb_build_object('reason', 'mapping_proposed', 'proposals', $1::bigint),
                                'mapping_proposed:' || current_date::text)",
        )
        .bind(done.proposed as i64)
        .execute(&mut *tx)
        .await?;
    }
    audit(
        &mut tx,
        Audit {
            actor_type: "ai_repair",
            action: "status_mapping.proposed",
            details: Some(serde_json::json!({
                "proposed": done.proposed, "unsure": done.unsure, "ignored": done.ignored,
                "input_tokens": input_tokens, "output_tokens": output_tokens,
            })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(done)
}

/// Adds one answer if it is about an unmapped wording nobody has decided on. False: not added.
async fn add(
    conn: &mut PgConnection,
    proposal: &Proposal,
    status: &str,
    model: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let added = sqlx::query(
        "INSERT INTO status_mapping_proposals
             (id, provider_id, raw_status, normalized_status, reason, model, status)
         SELECT $1, p.id, $3, $4, $5, $6, $7
           FROM providers p
          WHERE p.code = $2
            AND EXISTS (SELECT 1 FROM tracking_events e JOIN shipments s ON s.id = e.shipment_id
                         WHERE s.provider_id = p.id AND e.raw_status = $3
                           AND e.normalized_status = 'UNKNOWN' AND e.source = 'courier'
                           AND e.withdrawn_at IS NULL)
            AND NOT EXISTS (SELECT 1 FROM provider_status_mappings m
                             WHERE m.provider_id = p.id AND m.raw_status = $3)
            AND NOT EXISTS (SELECT 1 FROM status_mapping_proposals o
                             WHERE o.provider_id = p.id AND o.raw_status = $3
                               AND (o.status IN ('proposed', 'rejected')
                                    OR (o.status = 'unsure'
                                        AND o.created_at > now() - make_interval(days => $8))))
         ON CONFLICT DO NOTHING",
    )
    .bind(Uuid::now_v7())
    .bind(&proposal.provider_code)
    .bind(&proposal.raw_status)
    .bind(proposal.normalized_status)
    .bind(kept_reason(proposal.reason.as_deref()))
    .bind(model)
    .bind(status)
    .bind(UNSURE_DAYS)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(added > 0)
}

#[derive(Debug, sqlx::FromRow)]
pub struct ProposalRow {
    pub id: Uuid,
    pub provider_code: String,
    pub raw_status: String,
    pub normalized_status: Option<ShipmentStatus>,
    /// The AI's words: untrusted.
    pub reason: Option<String>,
    pub model: Option<String>,
    pub status: String,
    pub created_at: Timestamp,
    pub decided_at: Option<Timestamp>,
    pub decided_by: Option<String>,
}

/// Proposals with this status (`proposed` by default), newest first.
pub async fn list(
    pool: &PgPool,
    status: &str,
    offset: i64,
    limit: i64,
) -> Result<Vec<ProposalRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT o.id, p.code AS provider_code, o.raw_status, o.normalized_status, o.reason, o.model,
                o.status, o.created_at, o.decided_at, o.decided_by
           FROM status_mapping_proposals o JOIN providers p ON p.id = o.provider_id
          WHERE o.status = $1
          ORDER BY o.created_at DESC, o.id DESC
          OFFSET $2 LIMIT $3",
    )
    .bind(status)
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await
}

#[derive(Debug, thiserror::Error)]
pub enum DecideError {
    #[error("no proposal waits with that id")]
    NotWaiting,
    #[error("the wording has been mapped since; reject the proposal or change the mapping")]
    AlreadyMapped,
    #[error(transparent)]
    Mapping(#[from] MappingError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// The waiting proposal, locked: its courier, wording and status.
async fn waiting(
    conn: &mut PgConnection,
    id: Uuid,
) -> Result<(String, String, Option<ShipmentStatus>, bool), DecideError> {
    let found: Option<(String, String, Option<ShipmentStatus>, bool)> = sqlx::query_as(
        "SELECT p.code, o.raw_status, o.normalized_status,
                EXISTS (SELECT 1 FROM provider_status_mappings m
                         WHERE m.provider_id = o.provider_id AND m.raw_status = o.raw_status)
           FROM status_mapping_proposals o JOIN providers p ON p.id = o.provider_id
          WHERE o.id = $1 AND o.status = 'proposed'
          FOR UPDATE OF o",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    found.ok_or(DecideError::NotWaiting)
}

async fn decide(
    conn: &mut PgConnection,
    id: Uuid,
    status: &str,
    actor: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE status_mapping_proposals SET status = $2, decided_at = now(),
                decided_by = coalesce($3, 'command line')
          WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(actor)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Accepts a waiting proposal: its wording is mapped (source `ai`, audited as the admin's) and
/// the stored events follow, in one transaction.
pub async fn accept(
    pool: &PgPool,
    id: Uuid,
    actor: Option<String>,
) -> Result<Applied, DecideError> {
    let mut tx = pool.begin().await?;
    let (code, raw_status, normalized, _) = waiting(&mut tx, id).await?;
    // Held, then looked at again: a mapping set by hand meanwhile is seen, not replaced.
    mappings::lock_wording(&mut tx, &code, &raw_status).await?;
    let mapped: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM provider_status_mappings m
                          JOIN providers p ON p.id = m.provider_id
                         WHERE p.code = $1 AND m.raw_status = $2)",
    )
    .bind(&code)
    .bind(&raw_status)
    .fetch_one(&mut *tx)
    .await?;
    if mapped {
        return Err(DecideError::AlreadyMapped);
    }
    let Some(normalized) = normalized else {
        return Err(DecideError::NotWaiting);
    };
    decide(&mut tx, id, "accepted", actor.as_deref()).await?;
    let applied =
        mappings::set_mapping_on(&mut tx, &code, &raw_status, normalized, "ai", actor).await?;
    tx.commit().await?;
    Ok(applied)
}

/// Rejects a waiting proposal: the AI does not propose that wording again.
pub async fn reject(pool: &PgPool, id: Uuid, actor: Option<String>) -> Result<(), DecideError> {
    let mut tx = pool.begin().await?;
    waiting(&mut tx, id).await?;
    decide(&mut tx, id, "rejected", actor.as_deref()).await?;
    audit(
        &mut tx,
        Audit {
            actor_type: "admin",
            actor_id: actor,
            action: "status_mapping.rejected",
            details: Some(serde_json::json!({ "proposal_id": id })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_is_kept_only_when_safe_to_show() {
        assert_eq!(
            kept_reason(Some("  says delivered  ")),
            Some("says delivered".into())
        );
        assert_eq!(kept_reason(Some("evil\u{202E}txt")), None);
        assert_eq!(kept_reason(Some("line\nbreak")), None);
        assert_eq!(kept_reason(Some("   ")), None);
        assert_eq!(kept_reason(None), None);
        assert_eq!(
            kept_reason(Some(&"é".repeat(400))).unwrap().chars().count(),
            MAX_REASON
        );
    }
}
