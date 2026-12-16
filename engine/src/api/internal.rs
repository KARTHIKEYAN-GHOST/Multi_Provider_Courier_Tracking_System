//! Internal HTTP API, for adapter workers only.
//!
//! It listens on its own address (`ENGINE_INTERNAL_ADDR`), which must never be reachable from
//! outside the deployment. Its single purpose is to hand a worker the credential for a job
//! it is executing. Callers authenticate with a worker token, not a user API key.

use axum::{
    Extension, Json, Router,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::{ApiJson, request_context};
use crate::{
    error::ApiError,
    services::{
        credentials::{self, ResolveRequest, Resolved},
        discovery::{self, DiscoveryError, Found},
        interventions::{self, ResponseRequest, ResponseResolved},
        lifecycle, mapping_proposals, preflight,
        repairs::{self, Finish},
        worker_tokens::{self, WorkerIdentity},
    },
    state::AppState,
};

pub fn router(state: AppState) -> Router {
    // The AI repair service has its own token and reaches these routes only.
    let repair = Router::new()
        .route("/internal/v1/repairs/claim", post(claim_repair))
        .route("/internal/v1/repairs/{id}/result", post(finish_repair))
        .route("/internal/v1/repairs/{id}/found", post(site_found))
        .route("/internal/v1/repairs/{id}/draft", post(task_drafted))
        .route(
            "/internal/v1/repairs/{id}/trial-result",
            // The files of one run, as base64 (DAF Phase 15).
            post(trial_result).layer(axum::extract::DefaultBodyLimit::max(30 * 1024 * 1024)),
        )
        .route(
            "/internal/v1/repairs/{id}/files/{file}",
            axum::routing::get(example_file),
        )
        .route(
            "/internal/v1/repairs/{id}/withdrawn",
            axum::routing::get(task_withdrawn),
        )
        .route("/internal/v1/repairs/{id}/first-result", post(first_result))
        .route(
            "/internal/v1/repairs/{id}/finished-lookups",
            post(finished_lookups),
        )
        .route("/internal/v1/repairs/{id}/usage", post(repair_usage))
        .route("/internal/v1/repairs/{id}/query", post(repair_query))
        .route("/internal/v1/status-mappings/wanted", post(mappings_wanted))
        .route(
            "/internal/v1/status-mappings/proposals",
            post(mappings_proposed),
        )
        .route("/internal/v1/repairs/{id}/questions", post(ask_person))
        .route(
            "/internal/v1/repairs/{id}/questions/{question}/answer",
            post(question_answer),
        )
        .route("/internal/v1/repairs/{id}/login", post(repair_login))
        .route("/internal/v1/repairs/{id}/link", post(repair_link))
        .route(
            "/internal/v1/repairs/{id}/not-merged",
            post(repair_not_merged),
        )
        .route("/internal/v1/repairs/{id}/merged", post(repair_merged))
        .route(
            "/internal/v1/repairs/{id}/recording",
            post(repair_recording),
        )
        .route(
            "/internal/v1/repairs/{id}/synthesis",
            post(repair_synthesis),
        )
        .route(
            "/internal/v1/repairs/{id}/explorations",
            post(repair_exploration),
        )
        .route(
            "/internal/v1/repairs/{id}/explorations/{exploration}/actions",
            post(exploration_actions),
        )
        .route(
            "/internal/v1/repairs/awaiting-review",
            axum::routing::get(repairs_awaiting_review),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_repair_token,
        ));
    Router::new()
        .route("/internal/v1/credentials/resolve", post(resolve))
        .route("/internal/v1/credentials/refused", post(login_refused))
        .route("/internal/v1/transport/plan", post(transport_plan))
        .route("/internal/v1/preflight/open", post(preflight_open))
        .route("/internal/v1/preflight/done", post(preflight_done))
        .route("/internal/v1/preflight/look", post(preflight_look))
        .route("/internal/v1/runs/begin", post(begin_run))
        .route("/internal/v1/runs/files/read", post(read_run_file))
        .route(
            "/internal/v1/runs/files",
            post(take_run_file).layer(super::files::limit()),
        )
        .route(
            "/internal/v1/interventions/resolve",
            post(resolve_intervention),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_worker_token,
        ))
        .merge(repair)
        .fallback(|| async { ApiError::NotFound("resource") })
        .layer(middleware::from_fn_with_state(
            state.clone(),
            request_context,
        ))
        .with_state(state)
}

async fn require_worker_token(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .ok_or(ApiError::Unauthorized)?;
    let worker = worker_tokens::authenticate(&state.pool, presented)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    request.extensions_mut().insert(worker);
    Ok(next.run(request).await)
}

#[derive(Debug, Deserialize)]
struct ResolveBody {
    credential_ref: Uuid,
    job_id: Uuid,
    attempt: i32,
}

/// POST /internal/v1/credentials/resolve
///
/// Every refusal looks the same to the caller (403 `resolve_denied`); the actual reason is
/// in the audit log. The secret is returned with `Cache-Control: no-store` and is not logged
/// (the Engine never logs request or response bodies).
async fn resolve(
    State(state): State<AppState>,
    Extension(worker): Extension<WorkerIdentity>,
    ApiJson(body): ApiJson<ResolveBody>,
) -> Result<Response, ApiError> {
    let Some(store) = state.secrets.as_deref() else {
        return Err(ApiError::Unavailable("credential store"));
    };
    let request = ResolveRequest {
        credential_ref: body.credential_ref,
        job_id: body.job_id,
        attempt: body.attempt,
    };
    let resolved = credentials::resolve(&state.pool, store, &worker, request)
        .await
        .map_err(|e| ApiError::Internal(anyhow::Error::new(e)))?;
    match resolved {
        Resolved::Secret(secret, credential_id) => {
            let mut response = (
                StatusCode::OK,
                Json(json!({ "secret": secret, "credential_id": credential_id })),
            )
                .into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            Ok(response)
        }
        Resolved::Denied(_) => Err(ApiError::Forbidden {
            code: "resolve_denied",
            message: "the credential cannot be resolved for this job",
        }),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefusedBody {
    job_id: Uuid,
    attempt: i32,
}

/// POST /internal/v1/credentials/refused (DAF Phase 18): the site of a general task asked for
/// the sign-in again after the stored login was given. The login is not tried again.
async fn login_refused(
    State(state): State<AppState>,
    Extension(worker): Extension<WorkerIdentity>,
    ApiJson(body): ApiJson<RefusedBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let marked =
        credentials::refused_by_site(&state.pool, &worker, body.job_id, body.attempt).await?;
    Ok(Json(json!({ "marked": marked })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanBody {
    job_id: Uuid,
    attempt: i32,
    stage: String,
    step: String,
    /// DAF Phase 16: a digest of the adapter's files (an older worker sends none).
    #[serde(default)]
    code: Option<String>,
}

/// DAF Phase 7 (M15): the transport for one step of the worker's own running job.
async fn transport_plan(
    State(state): State<AppState>,
    Extension(worker): Extension<WorkerIdentity>,
    ApiJson(body): ApiJson<PlanBody>,
) -> Result<Response, ApiError> {
    let manifest =
        crate::task::courier::load().map_err(|_| ApiError::Unavailable("task manifest"))?;
    match crate::services::transport::plan(
        &state.pool,
        manifest,
        worker.adapter_id,
        crate::services::transport::Ask {
            job_id: body.job_id,
            attempt: body.attempt,
            stage: &body.stage,
            step: &body.step,
            code: body.code.as_deref(),
        },
    )
    .await?
    {
        Ok(plan) => Ok(Json(plan).into_response()),
        Err(crate::services::transport::PlanError::BadName) => Err(ApiError::validation(
            "stage",
            "stage and step are lowercase names, code is a digest",
        )),
        Err(crate::services::transport::PlanError::NotYours) => Err(ApiError::Forbidden {
            code: "not_this_workers_job",
            message: "the job is not this worker's running attempt",
        }),
    }
}

fn not_taken(error: preflight::PreflightError) -> ApiError {
    match error {
        preflight::PreflightError::Invalid(why) => ApiError::validation("body", why),
        preflight::PreflightError::Database(error) => error.into(),
    }
}

/// DAF Phase 17: which checks a worker is to run before it takes work.
async fn preflight_open(
    State(state): State<AppState>,
    Extension(worker): Extension<WorkerIdentity>,
    ApiJson(body): ApiJson<preflight::Opening>,
) -> Result<Json<preflight::Opened>, ApiError> {
    preflight::open(&state.pool, &worker, &body)
        .await
        .map(Json)
        .map_err(not_taken)
}

/// What ran, and whether that is enough to take work.
async fn preflight_done(
    State(state): State<AppState>,
    Extension(worker): Extension<WorkerIdentity>,
    ApiJson(body): ApiJson<preflight::Report>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let passed = preflight::done(&state.pool, &worker, &body)
        .await
        .map_err(not_taken)?;
    Ok(Json(json!({ "passed": passed })))
}

/// What the site's public start page said after a change.
async fn preflight_look(
    State(state): State<AppState>,
    Extension(worker): Extension<WorkerIdentity>,
    ApiJson(body): ApiJson<preflight::LookReport>,
) -> Result<Json<serde_json::Value>, ApiError> {
    preflight::look(&state.pool, &worker, &body)
        .await
        .map_err(not_taken)?;
    Ok(Json(json!({})))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BeginBody {
    job_id: Uuid,
    attempt: i32,
    execution_id: Uuid,
}

/// POST /internal/v1/runs/begin
///
/// DAF Phase 13: asked by a worker before it begins a run that cannot be taken back.
/// `{"begin": true}` for one execution of a run ever, `false` for every other one.
async fn begin_run(
    State(state): State<AppState>,
    Extension(worker): Extension<WorkerIdentity>,
    ApiJson(body): ApiJson<BeginBody>,
) -> Result<Response, ApiError> {
    let first = crate::services::tasks::begin(
        &state.pool,
        worker.adapter_id,
        body.job_id,
        body.attempt,
        body.execution_id,
    )
    .await?;
    match first {
        Some(begin) => Ok(Json(json!({ "begin": begin })).into_response()),
        None => Err(ApiError::Forbidden {
            code: "not_this_workers_job",
            message: "the job is not this worker's running attempt",
        }),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadFileBody {
    job_id: Uuid,
    attempt: i32,
    file: Uuid,
}

const NOT_YOURS: ApiError = ApiError::Forbidden {
    code: "not_this_workers_job",
    message: "the job is not this worker's running attempt, or it was not given this file",
};

/// POST /internal/v1/runs/files/read: a file the worker's running job was given (DAF Phase 15).
async fn read_run_file(
    State(state): State<AppState>,
    Extension(worker): Extension<WorkerIdentity>,
    ApiJson(body): ApiJson<ReadFileBody>,
) -> Result<Response, ApiError> {
    let file = crate::services::files::read_for_job(
        &state.pool,
        worker.adapter_id,
        body.job_id,
        body.attempt,
        body.file,
    )
    .await?
    .ok_or(NOT_YOURS)?;
    Ok(super::files::download(file))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TakeFileQuery {
    job_id: Uuid,
    attempt: i32,
    execution_id: Uuid,
    artifact: String,
    name: String,
    #[serde(default)]
    generated: bool,
}

/// POST /internal/v1/runs/files?job_id=…&artifact=…, the file as the body: a file the worker's
/// running job gives back. 422 says why it is not the one the task promises.
async fn take_run_file(
    State(state): State<AppState>,
    Extension(worker): Extension<WorkerIdentity>,
    super::ApiQuery(query): super::ApiQuery<TakeFileQuery>,
    file: super::files::FileBody,
) -> Result<StatusCode, ApiError> {
    let taken = crate::services::files::take_from_job(
        &state.pool,
        worker.adapter_id,
        &crate::services::files::Handed {
            job_id: query.job_id,
            attempt: query.attempt,
            execution_id: query.execution_id,
            artifact: &query.artifact,
            name: &query.name,
            generated: query.generated,
            data: &file.0,
        },
    )
    .await?
    .ok_or(NOT_YOURS)?;
    taken.map_err(|problem| ApiError::validation("file", problem))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct ResolveInterventionBody {
    intervention_id: Uuid,
    /// The session the worker is about to continue; must be the one this challenge was raised with.
    session_ref: Uuid,
    job_id: Uuid,
    attempt: i32,
    /// The execution asking (DAF M3): the journal records which one received the answer, so
    /// a failure of another copy of the resume does not end the lookup. Optional for workers
    /// from before it was sent.
    #[serde(default)]
    execution_id: Option<Uuid>,
}

/// POST /internal/v1/interventions/resolve
///
/// Hands the worker the user's answer for the job it is resuming. As with credentials, every
/// refusal is the same 403 and the reason is only in the audit log.
async fn resolve_intervention(
    State(state): State<AppState>,
    Extension(worker): Extension<WorkerIdentity>,
    ApiJson(body): ApiJson<ResolveInterventionBody>,
) -> Result<Response, ApiError> {
    let Some(store) = state.secrets.as_deref() else {
        return Err(ApiError::Unavailable("answer store"));
    };
    let request = ResponseRequest {
        intervention_id: body.intervention_id,
        session_ref: body.session_ref,
        job_id: body.job_id,
        attempt: body.attempt,
        execution_id: body.execution_id,
    };
    match interventions::resolve_response(&state.pool, store.master(), &worker, request).await? {
        ResponseResolved::Response(answer) => {
            // {"response": "..."} for a code or CAPTCHA, {"answer": {...}} for the values of
            // a login, relogin or session.
            let mut response = (StatusCode::OK, Json(answer.to_json())).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            Ok(response)
        }
        ResponseResolved::Denied(_) => Err(ApiError::Forbidden {
            code: "resolve_denied",
            message: "the answer cannot be resolved for this job",
        }),
    }
}

/// The repair service's token is a configured secret, compared without leaking by timing
/// where the two differ. With no token configured, nobody passes.
async fn require_repair_token(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    use sha2::{Digest, Sha256};
    use subtle::ConstantTimeEq;

    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .ok_or(ApiError::Unauthorized)?;
    let expected = state
        .config
        .engine_repair_token
        .as_deref()
        .map(str::trim)
        .filter(|token| token.len() >= 32)
        .ok_or(ApiError::Unauthorized)?;
    let same = Sha256::digest(presented.as_bytes())
        .as_slice()
        .ct_eq(Sha256::digest(expected.as_bytes()).as_slice());
    if !bool::from(same) {
        return Err(ApiError::Unauthorized);
    }
    Ok(next.run(request).await)
}

/// POST /internal/v1/repairs/claim
///
/// The next task with the answers the adapter could not read, or 204 when there is none or
/// only repairs wait and the day's repairs are used up (`AI_TASKS_PER_DAY`, bug fixes 8c).
async fn claim_repair(State(state): State<AppState>) -> Result<Response, ApiError> {
    Ok(
        match repairs::claim_within(&state.pool, state.config.ai_limits()).await? {
            Some(task) => {
                let mut response = Json(task).into_response();
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                response
            }
            None => StatusCode::NO_CONTENT.into_response(),
        },
    )
}

/// The claim a request acts for (`X-Claim-Token`). Bug fixes 2, item 9: a task handed out
/// again after its service went silent takes results and logins only from its current claim.
fn claim_token(headers: &axum::http::HeaderMap) -> Result<Uuid, ApiError> {
    headers
        .get("x-claim-token")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| Uuid::parse_str(v.trim()).ok())
        .ok_or(ApiError::Forbidden {
            code: "claim_token_required",
            message: "the X-Claim-Token header of the task's current claim is required",
        })
}

/// POST /internal/v1/repairs/{id}/login
/// The login for a running task's courier, for the agent's requests (Phase 12). 204 when
/// there is none or the claim is not the task's current one. Never cached.
async fn repair_login(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    let Some(store) = state.secrets.as_deref() else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    match credentials::login_for_repair(&state.pool, store, id, token).await {
        Ok(Some(login)) => {
            let mut response = Json(json!({ "login": login })).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            Ok(response)
        }
        Ok(None) => Ok(StatusCode::NO_CONTENT.into_response()),
        Err(credentials::CredentialError::Database(e)) => Err(e.into()),
        Err(error) => {
            tracing::error!(%error, repair_task_id = %id, "the login for a repair cannot be read");
            Ok(StatusCode::NO_CONTENT.into_response())
        }
    }
}

/// POST /internal/v1/repairs/{id}/link
/// The whole link behind a running task (Phase 6): an admin's tracking address with its
/// hidden query, or a requester's link (`credentials::link_for_repair`). 204 when there is none
/// or the claim is not the task's current one. A link is never a login: the login route leaves
/// it out. Never cached.
async fn repair_link(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    let Some(store) = state.secrets.as_deref() else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    match credentials::link_for_repair(&state.pool, store, id, token).await {
        Ok(Some(link)) => {
            let mut response = Json(json!({ "link": link })).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            Ok(response)
        }
        Ok(None) => Ok(StatusCode::NO_CONTENT.into_response()),
        Err(credentials::CredentialError::Database(e)) => Err(e.into()),
        Err(error) => {
            tracing::error!(%error, repair_task_id = %id, "the link for a repair cannot be read");
            Ok(StatusCode::NO_CONTENT.into_response())
        }
    }
}

/// POST /internal/v1/repairs/{id}/result
/// 404 when the task is not running or is held by another claim.
async fn finish_repair(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
    ApiJson(outcome): ApiJson<Finish>,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    if let Finish::Published { commit_sha, .. } = &outcome
        && !repairs::full_commit_id(commit_sha)
    {
        return Err(ApiError::validation(
            "commit_sha",
            "the full commit id: 40 lowercase hexadecimal characters",
        ));
    }
    if let Finish::Failed {
        no_online_tracking: Some(verdict),
        ..
    } = &outcome
        && !repairs::NO_TRACKING_KINDS.contains(&verdict.kind.as_str())
    {
        return Err(ApiError::validation(
            "no_online_tracking.kind",
            "no_own_site, no_tracking_on_site or agent",
        ));
    }
    if let Finish::Failed {
        proof,
        proof_numbers,
        ..
    } = &outcome
    {
        if proof
            .as_deref()
            .is_some_and(|word| !repairs::PROOF_WORDS.contains(&word))
        {
            return Err(ApiError::validation(
                "proof",
                "site_answers_anything, no_events or number_unknown",
            ));
        }
        if proof_numbers.len() > 10 || proof_numbers.iter().any(|n| n.chars().count() > 100) {
            return Err(ApiError::validation(
                "proof_numbers",
                "at most 10 numbers of at most 100 characters",
            ));
        }
    }
    if repairs::finish(&state.pool, id, token, &outcome).await? {
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Err(ApiError::NotFound("repair task"))
    }
}

/// POST /internal/v1/repairs/{id}/first-result
/// Phase 9 (0b): the events the trial of a new courier's build read for a requester's own
/// number, shown to the user at once. 204: stored; 404: no running new-courier task for this
/// claim, or no waiting shipment of its courier with this number; 422: a result the contract
/// refuses (a control character, more than 1000 events, a malformed time).
async fn first_result(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
    ApiJson(body): ApiJson<serde_json::Value>,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    match repairs::first_result(&state.pool, id, token, &body).await? {
        repairs::FirstResult::Stored { .. } => Ok(StatusCode::NO_CONTENT.into_response()),
        repairs::FirstResult::Unknown => Err(ApiError::NotFound("waiting shipment of the task")),
        repairs::FirstResult::Invalid(problem) => Err(ApiError::validation("result", problem)),
    }
}

/// POST /internal/v1/repairs/{id}/finished-lookups
/// DAF Phase 4 (M9): what a repair's candidate fix read for the courier's stopped lookups; the
/// agent finished them from their checkpoint (`handoffs::finish_lookups`). 200 with how many;
/// 404: no running repair for this claim, or no open handoff these results finish; 422: a
/// result the contract refuses.
async fn finished_lookups(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
    ApiJson(body): ApiJson<serde_json::Value>,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    match crate::services::handoffs::finish_lookups(&state.pool, id, token, &body).await? {
        crate::services::handoffs::Finished::Stored(finished) => {
            Ok(Json(serde_json::json!({ "finished": finished })).into_response())
        }
        crate::services::handoffs::Finished::Unknown => {
            Err(ApiError::NotFound("open handoff of the task"))
        }
        crate::services::handoffs::Finished::Invalid(problem) => {
            Err(ApiError::validation("results", problem))
        }
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryBody {
    preset: String,
    #[serde(default)]
    args: serde_json::Map<String, serde_json::Value>,
}

/// POST /internal/v1/repairs/{id}/query
/// DAF Phase 10 (03 §9.2, 13 §8): the agent's read-only `query` capability. A preset the task
/// manifest lists, with checked arguments, about the claim's own courier only; bounded JSON,
/// logged as `agent.query`. 404: no running repair for this claim, or a subject of another
/// courier; 422: a preset or argument the contract refuses.
async fn repair_query(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
    ApiJson(body): ApiJson<QueryBody>,
) -> Result<Response, ApiError> {
    use crate::observe::query::{self, Preset, QueryError};
    let token = claim_token(&headers)?;
    let adapter: Option<String> = sqlx::query_scalar(
        "SELECT adapter_key FROM repair_tasks
          WHERE id = $1 AND kind = 'repair' AND status = 'running' AND claim_token = $2",
    )
    .bind(id)
    .bind(token)
    .fetch_optional(&state.pool)
    .await?;
    let Some(adapter) = adapter else {
        return Err(ApiError::NotFound("running repair"));
    };
    let listed = crate::task::courier::load()
        .map(|m| {
            m.telemetry
                .as_ref()
                .is_some_and(|t| t.query_presets.iter().any(|p| p == &body.preset))
        })
        .unwrap_or(false);
    if !listed {
        return Err(ApiError::validation("preset", "not a preset of this task"));
    }
    let text = |k: &str| {
        body.args
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let number = |k: &str, default: u32| {
        body.args
            .get(k)
            .and_then(|v| v.as_u64())
            .map_or(default, |n| n.min(10_000) as u32)
    };
    let run = |k: &str| -> Result<Uuid, ApiError> {
        text(k)
            .and_then(|v| Uuid::parse_str(&v).ok())
            .ok_or_else(|| ApiError::validation(k, "a run id"))
    };
    let needed = |k: &str| text(k).ok_or_else(|| ApiError::validation(k, "required"));
    let preset = match body.preset.as_str() {
        "run" => Preset::Run { run: run("run")? },
        "similar" => Preset::Similar {
            fingerprint: text("fingerprint"),
            code: text("code"),
            stage: text("stage"),
            days: number("days", 60),
        },
        "last-good" => Preset::LastGood {
            stage: needed("stage")?,
        },
        "baseline" => Preset::Baseline {
            stage: needed("stage")?,
            last: number("last", 30),
        },
        "diff" => Preset::Diff {
            run: run("run")?,
            against: run("against")?,
        },
        "env-diff" => Preset::EnvDiff {
            run: run("run")?,
            against: run("against")?,
        },
        "brief" => Preset::Brief {
            handoff: needed("handoff")?,
        },
        "net" => Preset::Net {
            run: run("run")?,
            step: needed("step")?,
        },
        "endpoint" => Preset::Endpoint {
            id: needed("id")?,
            history: number("history", 30),
        },
        "path" => Preset::Path { id: needed("id")? },
        "repairs" => Preset::Repairs {
            stage: needed("stage")?,
        },
        _ => return Err(ApiError::validation("preset", "not a preset of this task")),
    };
    preset
        .check()
        .map_err(|e| ApiError::validation("args", e.to_string()))?;
    // The subject must be the claim's own courier's.
    let runs: Vec<Uuid> = match &preset {
        Preset::Run { run } | Preset::Net { run, .. } => vec![*run],
        Preset::Diff { run, against } | Preset::EnvDiff { run, against } => vec![*run, *against],
        Preset::Brief { handoff } => handoff
            .split(':')
            .next()
            .and_then(|r| Uuid::parse_str(r).ok())
            .into_iter()
            .collect(),
        _ => vec![],
    };
    let foreign: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM unnest($1::uuid[]) r(id)
                         WHERE NOT EXISTS (SELECT 1 FROM tracking_jobs j
                                             JOIN adapters a ON a.id = j.adapter_id
                                            WHERE j.id = r.id AND a.key = $2))
             OR ($3::text IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM daf_endpoints
                                  WHERE endpoint_id = $3 AND task_key = $2))
             OR ($4::text IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM daf_path_inventory
                                  WHERE path_id = $4 AND task_key = $2))",
    )
    .bind(&runs)
    .bind(&adapter)
    .bind(match &preset {
        Preset::Endpoint { id, .. } => Some(id.clone()),
        _ => None,
    })
    .bind(match &preset {
        Preset::Path { id } => Some(id.clone()),
        _ => None,
    })
    .fetch_one(&state.pool)
    .await?;
    if foreign {
        return Err(ApiError::NotFound("subject of this courier"));
    }
    let answer = match query::run_for(&state.pool, &preset, Some(&adapter)).await {
        Ok(answer) => answer,
        Err(QueryError::BadArgument(problem)) => {
            return Err(ApiError::validation("args", problem));
        }
        Err(QueryError::Database(e)) => return Err(e.into()),
        Err(QueryError::Log(e)) => return Err(ApiError::Internal(anyhow::Error::new(e))),
    };
    Ok(Json(answer).into_response())
}

// ------------------------------------------------------------------ DAF Phase 6 (M13)

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Criterion {
    name: String,
    pass: bool,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RecordingBody {
    rec_id: String,
    purpose: String,
    outcome: String,
    criteria: Vec<Criterion>,
    #[serde(default)]
    counts: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    exploration_id: Option<Uuid>,
    #[serde(default)]
    path_id: Option<String>,
}

/// POST /internal/v1/repairs/{id}/recording
/// The G1 summary of a recorded run of the claim's task (never a value). 204 when the claim is
/// not current or the courier has no lifecycle.
async fn repair_recording(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
    ApiJson(body): ApiJson<RecordingBody>,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    if body.criteria.len() > 20 {
        return Err(ApiError::validation("criteria", "the eight G1 criteria"));
    }
    let summary = lifecycle::RecordingSummary {
        rec_id: body.rec_id,
        purpose: body.purpose,
        outcome: body.outcome,
        criteria: body
            .criteria
            .into_iter()
            .map(|c| (c.name, c.pass))
            .collect(),
        counts: body.counts,
        exploration_id: body.exploration_id,
        path_id: body.path_id,
    };
    Ok(
        match lifecycle::record_recording(&state.pool, id, token, summary).await? {
            Ok(Some(recorded)) => Json(json!(recorded)).into_response(),
            Ok(None) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => super::lifecycle::refused(error),
        },
    )
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SynthesisBody {
    rec_id: String,
    steps_total: i32,
    steps_mapped: i32,
    actions_total: i32,
    actions_mapped: i32,
    #[serde(default)]
    suspected: Vec<String>,
}

/// POST /internal/v1/repairs/{id}/synthesis
/// The counts of the script-writer's coverage map for a recording of this claim (DAF Phase 12).
/// 204 when the claim is not current or the courier has no lifecycle.
async fn repair_synthesis(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
    ApiJson(body): ApiJson<SynthesisBody>,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    let summary = lifecycle::SynthesisSummary {
        rec_id: body.rec_id,
        steps_total: body.steps_total,
        steps_mapped: body.steps_mapped,
        actions_total: body.actions_total,
        actions_mapped: body.actions_mapped,
        suspected: body.suspected,
    };
    Ok(
        match lifecycle::record_synthesis(&state.pool, id, token, summary).await? {
            Ok(Some(passed)) => Json(json!({"passed": passed})).into_response(),
            Ok(None) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => super::lifecycle::refused(error),
        },
    )
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ExplorationItemBody {
    path_id: String,
    question: String,
    why: String,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ExplorationBody {
    items: Vec<ExplorationItemBody>,
    max_actions: i32,
    #[serde(default)]
    ttl_hours: Option<i64>,
}

/// POST /internal/v1/repairs/{id}/explorations
/// G2: the agent asks the owner to explore more paths (one request, approve/refuse per item).
async fn repair_exploration(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
    ApiJson(body): ApiJson<ExplorationBody>,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    if body.items.len() > 10 {
        return Err(ApiError::validation("items", "1 to 10"));
    }
    let items = body
        .items
        .into_iter()
        .map(|i| lifecycle::ExplorationItem {
            path_id: i.path_id,
            question: i.question,
            why: i.why,
        })
        .collect();
    let ttl = body.ttl_hours.unwrap_or(72);
    Ok(
        match lifecycle::request_exploration(&state.pool, id, token, items, body.max_actions, ttl)
            .await?
        {
            Ok(Some(exploration)) => (
                StatusCode::CREATED,
                Json(json!({"exploration": exploration, "state": "requested"})),
            )
                .into_response(),
            Ok(None) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => super::lifecycle::refused(error),
        },
    )
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionsBody {
    actions: i32,
}

/// POST /internal/v1/repairs/{id}/explorations/{exploration}/actions
/// The agent spends part of an approved exploration's budget, before it acts.
async fn exploration_actions(
    State(state): State<AppState>,
    super::ApiPath((id, exploration)): super::ApiPath<(Uuid, Uuid)>,
    headers: axum::http::HeaderMap,
    ApiJson(body): ApiJson<ActionsBody>,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    Ok(
        match lifecycle::use_exploration(&state.pool, id, token, exploration, body.actions).await? {
            Ok(Some(left)) => Json(json!({"left": left})).into_response(),
            Ok(None) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => super::lifecycle::refused(error),
        },
    )
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Usage {
    input_tokens: i64,
    output_tokens: i64,
    /// The model that answered (kept when it is a plain name).
    #[serde(default)]
    model: Option<String>,
    /// Of the input tokens, those read from and written to the model's cache, when its host
    /// says.
    #[serde(default)]
    cache_read_tokens: Option<i64>,
    #[serde(default)]
    cache_write_tokens: Option<i64>,
}

/// POST /internal/v1/repairs/{id}/usage
/// The tokens a running task used (Review_1 part 3b), for the day's caps. 204: recorded; 404:
/// no running task under this claim; 422: a count below zero or over 100 million, or cache
/// tokens that are more than the input tokens.
async fn repair_usage(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
    ApiJson(usage): ApiJson<Usage>,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    for (field, value) in [
        ("input_tokens", usage.input_tokens),
        ("output_tokens", usage.output_tokens),
    ] {
        if !(0..=crate::services::spend::MAX_REPORTED_TOKENS).contains(&value) {
            return Err(ApiError::validation(field, "0 to 100000000"));
        }
    }
    let cache = usage
        .cache_read_tokens
        .unwrap_or(0)
        .checked_add(usage.cache_write_tokens.unwrap_or(0));
    for (field, value) in [
        ("cache_read_tokens", usage.cache_read_tokens),
        ("cache_write_tokens", usage.cache_write_tokens),
    ] {
        if value.is_some_and(|v| v < 0) || !cache.is_some_and(|c| c <= usage.input_tokens) {
            return Err(ApiError::validation(field, "0 to input_tokens, together"));
        }
    }
    if crate::services::spend::record_usage(
        &state.pool,
        id,
        token,
        usage.input_tokens,
        usage.output_tokens,
        crate::services::spend::UsageDetail {
            model: usage.model.as_deref(),
            cache_read: usage.cache_read_tokens,
            cache_write: usage.cache_write_tokens,
        },
    )
    .await?
    {
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Err(ApiError::NotFound("repair task"))
    }
}

/// POST /internal/v1/status-mappings/wanted
/// Unmapped wordings for the AI to propose statuses for (Review_1 part 3c), with the most
/// tokens it may use. 204: none, or the platform's tokens for the day are used up.
async fn mappings_wanted(State(state): State<AppState>) -> Result<Response, ApiError> {
    match mapping_proposals::wanted(&state.pool, state.config.ai_limits()).await? {
        Some(batch) => Ok(Json(batch).into_response()),
        None => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposalBody {
    provider_code: String,
    raw_status: String,
    /// None: the AI could not tell.
    normalized_status: Option<crate::domain::ShipmentStatus>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposalsBody {
    #[serde(default)]
    model: Option<String>,
    input_tokens: i64,
    output_tokens: i64,
    proposals: Vec<ProposalBody>,
}

/// POST /internal/v1/status-mappings/proposals
/// What the AI thinks the wordings of a batch mean, and the tokens that used. Only unmapped
/// wordings nobody has decided on are taken; nothing is mapped until an admin accepts.
async fn mappings_proposed(
    State(state): State<AppState>,
    ApiJson(body): ApiJson<ProposalsBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    for (field, value) in [
        ("input_tokens", body.input_tokens),
        ("output_tokens", body.output_tokens),
    ] {
        if !(0..=crate::services::spend::MAX_REPORTED_TOKENS).contains(&value) {
            return Err(ApiError::validation(field, "0 to 100000000"));
        }
    }
    if body.proposals.len() as i64 > mapping_proposals::BATCH {
        return Err(ApiError::validation(
            "proposals",
            "at most one batch (20 wordings)",
        ));
    }
    let too_long = |text: &str, max: usize| text.contains('\0') || text.chars().count() > max;
    if body.model.as_deref().is_some_and(|m| too_long(m, 200)) {
        return Err(ApiError::validation(
            "model",
            "at most 200 characters, without NUL",
        ));
    }
    let mut proposals = Vec::with_capacity(body.proposals.len());
    for p in body.proposals {
        if too_long(&p.provider_code, 100)
            || p.raw_status.is_empty()
            || too_long(&p.raw_status, 200)
            || p.reason.as_deref().is_some_and(|r| too_long(r, 2000))
        {
            return Err(ApiError::validation(
                "proposals",
                "a courier code, a wording of 1 to 200 characters and a reason of at most 2000, without NUL",
            ));
        }
        proposals.push(mapping_proposals::Proposal {
            provider_code: p.provider_code,
            raw_status: p.raw_status,
            normalized_status: p.normalized_status,
            reason: p.reason,
        });
    }
    let done = mapping_proposals::propose(
        &state.pool,
        body.model.as_deref(),
        body.input_tokens,
        body.output_tokens,
        &proposals,
    )
    .await?;
    Ok(Json(json!({
        "proposed": done.proposed, "unsure": done.unsure, "ignored": done.ignored,
    })))
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftBody {
    #[serde(default)]
    not_possible: Option<String>,
    #[serde(default)]
    spec: Option<serde_json::Value>,
    #[serde(default)]
    task_json: Option<String>,
    #[serde(default)]
    service_json: Option<String>,
}

/// POST /internal/v1/repairs/{id}/draft
/// The draft of a task a person asked for (DAF Phase 14): its spec and files, or why it is not
/// possible. 204: taken; 404: no such running draft for this claim; 409 `code_taken`; 422: the
/// Engine would refuse the task, with the reason.
async fn task_drafted(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
    ApiJson(body): ApiJson<DraftBody>,
) -> Result<Response, ApiError> {
    use crate::services::task_requests::{Draft, DraftTaken, drafted};
    let token = claim_token(&headers)?;
    let draft = match &body {
        DraftBody {
            not_possible: Some(reason),
            spec: None,
            task_json: None,
            service_json: None,
        } => Draft::NotPossible { reason },
        DraftBody {
            not_possible: None,
            spec: Some(spec),
            task_json: Some(task_json),
            service_json: Some(service_json),
        } => Draft::Task {
            spec,
            task_json,
            service_json,
        },
        _ => {
            return Err(ApiError::validation(
                "draft",
                "either not_possible, or spec, task_json and service_json",
            ));
        }
    };
    match drafted(&state.pool, id, token, &draft).await? {
        DraftTaken::Taken => Ok(StatusCode::NO_CONTENT.into_response()),
        DraftTaken::NoTask => Err(ApiError::NotFound("repair task")),
        DraftTaken::CodeTaken => Err(ApiError::Conflict {
            code: "code_taken",
            message: "another task or courier has this name",
        }),
        DraftTaken::Refused(reason) => Err(ApiError::validation("draft", reason)),
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TrialResultBody {
    request: String,
    result: serde_json::Value,
    /// The files it gave (DAF Phase 15).
    #[serde(default)]
    files: Vec<TrialFileBody>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrialFileBody {
    artifact: String,
    name: String,
    #[serde(default)]
    generated: bool,
    /// base64
    data: String,
}

/// GET /internal/v1/repairs/{id}/files/{file}: a file among the examples a task is tried with
/// (DAF Phase 15).
async fn example_file(
    State(state): State<AppState>,
    super::ApiPath((id, file)): super::ApiPath<(Uuid, Uuid)>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    let found = crate::services::task_requests::example_file(&state.pool, id, token, file).await?;
    Ok(super::files::download(
        found.ok_or(ApiError::NotFound("file"))?,
    ))
}

/// POST /internal/v1/repairs/{id}/trial-result
/// What a task's adapter gave in its trial for the example of `request` (DAF Phase 14):
/// `{"problems": [...]}`, none when it has the shape the task promises.
async fn trial_result(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
    ApiJson(body): ApiJson<TrialResultBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    use base64::Engine as _;
    let token = claim_token(&headers)?;
    let files = body
        .files
        .into_iter()
        .take(crate::task::files::MAX_FILES + 1)
        .map(|f| {
            Ok(crate::services::task_requests::TrialFile {
                artifact: f.artifact,
                name: f.name,
                generated: f.generated,
                data: base64::engine::general_purpose::STANDARD
                    .decode(&f.data)
                    .map_err(|_| ApiError::validation("files", "not base64"))?,
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    let problems = crate::services::task_requests::trial_result(
        &state.pool,
        id,
        token,
        &body.request,
        &body.result,
        &files,
    )
    .await?
    .ok_or(ApiError::NotFound("repair task"))?;
    Ok(Json(json!({
        "problems": problems.iter().map(ToString::to_string).collect::<Vec<_>>(),
    })))
}

/// GET /internal/v1/repairs/{id}/withdrawn
/// Whether the person withdrew the request this task works on (DAF Phase 14): the AI service
/// asks while it works, and stops.
async fn task_withdrawn(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let withdrawn = crate::services::task_requests::withdrawn(&state.pool, id).await?;
    Ok(Json(json!({ "withdrawn": withdrawn })))
}

/// One site found: the candidates of Phase 9 (best first), or the single site of a service
/// from before it.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SiteFound {
    #[serde(default)]
    candidates: Option<Vec<Candidate>>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    evidence: Option<serde_json::Value>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    url: String,
    evidence: serde_json::Value,
}

/// POST /internal/v1/repairs/{id}/found
/// The sites a discovery task found for its courier (Phase 9): `{"candidates": [{"url",
/// "evidence"}, ...]}`, best first, at most five; or one `{"url", "evidence"}`. 204: recorded
/// (the first candidate that passed the checks is the courier's site and is built, or none
/// passed and the courier tries again later, or it no longer searches); 404: no such running
/// discovery task for this claim; 422: a malformed report (the service then reports the task
/// failed).
async fn site_found(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
    ApiJson(body): ApiJson<SiteFound>,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    let (candidates, single) = match body {
        SiteFound {
            candidates: Some(list),
            url: None,
            evidence: None,
        } => (
            list.into_iter()
                .map(|c| (c.url, c.evidence))
                .collect::<Vec<_>>(),
            false,
        ),
        SiteFound {
            candidates: None,
            url: Some(url),
            evidence: Some(evidence),
        } => (vec![(url, evidence)], true),
        _ => {
            return Err(ApiError::validation(
                "candidates",
                "either candidates, or one url with its evidence",
            ));
        }
    };
    match discovery::found(&state.pool, id, token, &candidates, single).await {
        Ok(Found::Chosen | Found::NoneUsable | Found::NoLongerSearching) => {
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        Err(DiscoveryError::NoTask) => Err(ApiError::NotFound("repair task")),
        Err(DiscoveryError::Invalid(problem)) => {
            let field = problem.split(':').next().unwrap_or("body");
            Err(ApiError::validation(field, problem))
        }
        Err(DiscoveryError::NotWaiting | DiscoveryError::NothingToConfirm) => {
            Err(ApiError::NotFound("repair task"))
        }
        Err(DiscoveryError::NoCredentialStore) => Err(ApiError::Unavailable("credential store")),
        Err(DiscoveryError::Database(error)) => Err(error.into()),
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionImage {
    content_type: String,
    data: String,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AskBody {
    kind: String,
    prompt: String,
    #[serde(default)]
    fields: Option<serde_json::Value>,
    #[serde(default)]
    response_format: Option<serde_json::Value>,
    #[serde(default)]
    image: Option<QuestionImage>,
}

/// POST /internal/v1/repairs/{id}/questions
/// The AI build asks a person for a code, a CAPTCHA answer or a login (Review_1 part 2). 201
/// with the question's id and when it expires (15 minutes); 404: no running build or repair
/// under this claim; 409 `too_many_questions`: three asked in this claim; 422: an invalid
/// question.
async fn ask_person(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    headers: axum::http::HeaderMap,
    ApiJson(body): ApiJson<AskBody>,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    let question = interventions::check_question(
        &body.kind,
        &body.prompt,
        body.fields.as_ref(),
        body.response_format.as_ref(),
        body.image
            .as_ref()
            .map(|i| (i.content_type.as_str(), i.data.as_str())),
    )
    .map_err(|problem| ApiError::validation("question", problem))?;
    match interventions::ask(&state.pool, id, token, &question).await? {
        interventions::Asked::Asked { id, expires_at } => Ok((
            StatusCode::CREATED,
            Json(json!({ "id": id, "expires_at": expires_at })),
        )
            .into_response()),
        interventions::Asked::NotRunning => Err(ApiError::NotFound("repair task")),
        interventions::Asked::TooMany => Err(ApiError::Conflict {
            code: "too_many_questions",
            message: "this task has asked as many questions as one claim may",
        }),
    }
}

/// POST /internal/v1/repairs/{id}/questions/{question}/answer
/// Where the question stands, with the answer once it is there: `{"status": "answered",
/// "response": ...}` or `{"status": "answered", "answer": {...}}`, handed out once. Otherwise
/// `pending`, `expired` or `closed`. 404: the task no longer runs under this claim, or the
/// question is not this claim's.
async fn question_answer(
    State(state): State<AppState>,
    super::ApiPath((id, question)): super::ApiPath<(Uuid, Uuid)>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let token = claim_token(&headers)?;
    let Some(store) = state.secrets.as_deref() else {
        return Err(ApiError::Unavailable("answer store"));
    };
    let body = match interventions::build_answer(&state.pool, store.master(), id, token, question)
        .await?
    {
        interventions::BuildAnswer::NotRunning | interventions::BuildAnswer::Unknown => {
            return Err(ApiError::NotFound("question"));
        }
        interventions::BuildAnswer::Pending => json!({ "status": "pending" }),
        interventions::BuildAnswer::Expired => json!({ "status": "expired" }),
        interventions::BuildAnswer::Closed => json!({ "status": "closed" }),
        interventions::BuildAnswer::Answered(answer) => {
            let mut body = answer.to_json();
            body["status"] = json!("answered");
            body
        }
    };
    let mut response = (StatusCode::OK, Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NotMerged {
    reason: String,
    /// The commit the closed pull request proposed (bug fixes 3b).
    commit_sha: String,
    /// No pull request was ever found for it (bug fixes 6c), rather than one closed.
    #[serde(default)]
    unlinked: bool,
    /// Phase 9 (0b): what the repository's owner or a writer said on the closed pull request.
    /// Quoted as data in the one rebuild of a new courier; cut to 4000 characters.
    #[serde(default)]
    review_notes: String,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Merged {
    /// The commit the merged pull request proposed (bug fixes 3b).
    commit_sha: String,
}

fn reported(outcome: repairs::Reported, missing: &'static str) -> Result<Response, ApiError> {
    match outcome {
        repairs::Reported::Recorded => Ok(StatusCode::NO_CONTENT.into_response()),
        repairs::Reported::Unknown => Err(ApiError::NotFound(missing)),
        repairs::Reported::WrongCommit => Err(ApiError::Conflict {
            code: "commit_mismatch",
            message: "the pull request did not propose this task's published commit",
        }),
    }
}

/// GET /internal/v1/repairs/awaiting-review
/// The published tasks whose pull request is not merged yet, each with its commit (bug fixes
/// 3b): the repair service asks GitHub about exactly these.
async fn repairs_awaiting_review(State(state): State<AppState>) -> Result<Response, ApiError> {
    let items: Vec<_> = repairs::awaiting_review(&state.pool)
        .await?
        .into_iter()
        .map(
            |(id, adapter_key, commit_sha, published_at, kind, withdrawn)| {
                json!({ "id": id, "adapter_key": adapter_key, "commit_sha": commit_sha,
                    "published_at": published_at, "kind": kind, "withdrawn": withdrawn })
            },
        )
        .collect();
    Ok(Json(json!({ "items": items })).into_response())
}

/// POST /internal/v1/repairs/{id}/not-merged
/// The AI's pull request for a published task was closed without merging (S4). 404 when there
/// is no such published task, so telling it again is harmless.
async fn repair_not_merged(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    ApiJson(body): ApiJson<NotMerged>,
) -> Result<Response, ApiError> {
    if body.review_notes.chars().count() > 8000 {
        return Err(ApiError::validation(
            "review_notes",
            "at most 8000 characters",
        ));
    }
    let outcome = if body.unlinked {
        repairs::never_linked(&state.pool, id, &body.commit_sha, &body.reason).await?
    } else {
        repairs::not_merged_with_review(
            &state.pool,
            id,
            &body.commit_sha,
            &body.reason,
            Some(&body.review_notes),
        )
        .await?
    };
    reported(outcome, "published repair task")
}

/// POST /internal/v1/repairs/{id}/merged
/// The AI's pull request for a published task was merged (bug fixes 2, items 3 and 4). 404
/// when there is no such published task or it was reported already, so telling it again is
/// harmless.
async fn repair_merged(
    State(state): State<AppState>,
    super::ApiPath(id): super::ApiPath<Uuid>,
    ApiJson(body): ApiJson<Merged>,
) -> Result<Response, ApiError> {
    let outcome = repairs::merged(&state.pool, id, &body.commit_sha).await?;
    reported(outcome, "unmerged published repair task")
}
