//! `/v1/files`: the files a person gives a run and gets back from one (DAF Phase 15). A file
//! is its person's alone. It is always handed out as a download, never shown by a browser.

use axum::{
    Extension, Json,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, FromRequest, Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use std::{
    collections::BTreeSet,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{Semaphore, SemaphorePermit};
use uuid::Uuid;

use super::{ApiPath, ApiQuery};
use crate::{
    error::ApiError,
    services::{
        api_keys::Caller,
        files::{self, FileError, Own, Stored},
        mail::disposition,
    },
    state::AppState,
    task::files::MAX_FILE_BYTES,
};

impl From<FileError> for ApiError {
    fn from(error: FileError) -> Self {
        let message = error.to_string();
        match error {
            FileError::Invalid(_) => ApiError::validation("file", message),
            FileError::TooMuch => ApiError::ConflictWith {
                code: "too_many_files",
                message,
                details: Value::Null,
            },
            FileError::InUse => ApiError::ConflictWith {
                code: "file_in_use",
                message,
                details: Value::Null,
            },
            FileError::NotFound => ApiError::NotFound("file"),
            FileError::Deleted => ApiError::Gone {
                code: "file_deleted",
                message: "this file was deleted when its time to be kept ended",
            },
            FileError::Database(error) => error.into(),
        }
    }
}

/// The body limit of the routes that take a file; the extractor says it in plain words.
pub fn limit() -> DefaultBodyLimit {
    DefaultBodyLimit::max(MAX_FILE_BYTES)
}

/// Files held in memory at a time, so that many at once cannot use it all: the people's, and
/// the workers', who never wait for people. Others wait their turn.
static PEOPLES: Semaphore = Semaphore::const_new(4);
static WORKERS: Semaphore = Semaphore::const_new(3);
/// How long one file may take to arrive: a slow sender does not keep its place for long.
const ARRIVES: Duration = Duration::from_secs(100);

/// The people whose file is just arriving: one at a time each, so that nobody takes all places.
static SENDING: Mutex<BTreeSet<Uuid>> = Mutex::new(BTreeSet::new());

struct Turn(Uuid);

impl Turn {
    fn take(user: Uuid) -> Option<Turn> {
        let mut sending = SENDING.lock().unwrap_or_else(PoisonError::into_inner);
        // Made only when it is theirs: a `Turn` that is dropped here would wait for this lock.
        sending.insert(user).then(|| Turn(user))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut sending = SENDING.lock().unwrap_or_else(PoisonError::into_inner);
        sending.remove(&self.0);
    }
}

/// A file as the request's whole body, with its place in memory until it is dealt with.
pub struct FileBody(
    pub Bytes,
    /// Held, never read: they are given back when the file is dealt with.
    #[allow(dead_code)]
    (SemaphorePermit<'static>, Option<Turn>),
);

impl<S: Send + Sync> FromRequest<S> for FileBody {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let person = request.extensions().get::<Caller>().map(|c| c.user_id);
        let (places, turn) = match person {
            None => (&WORKERS, None),
            Some(person) => {
                let turn = Turn::take(person).ok_or(ApiError::Conflict {
                    code: "upload_under_way",
                    message: "another file of yours is just being sent; send one after the other",
                })?;
                (&PEOPLES, Some(turn))
            }
        };
        let place = places
            .acquire()
            .await
            .map_err(|_| ApiError::validation("file", "the system is stopping; send it again"))?;
        tokio::time::timeout(ARRIVES, Bytes::from_request(request, state))
            .await
            .map_err(|_| ApiError::validation("file", "the file took too long to arrive"))?
            .map(|data| FileBody(data, (place, turn)))
            .map_err(|rejection| {
                ApiError::validation(
                    "file",
                    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                        "the file is larger than 10 MB"
                    } else {
                        "the file did not arrive whole; send it again"
                    },
                )
            })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadQuery {
    name: String,
}

/// POST /v1/files?name=report.csv, the file as the body: kept for the runs it is given to.
pub async fn upload(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiQuery(query): ApiQuery<UploadQuery>,
    file: FileBody,
) -> Result<Response, ApiError> {
    let kept = files::upload(&state.pool, caller.user_id, &query.name, &file.0).await?;
    Ok((StatusCode::CREATED, Json(kept)).into_response())
}

fn parse_id(id: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(id).map_err(|_| ApiError::NotFound("file"))
}

/// Read from the database in parts of this size: many slow readers take no memory.
const PART: i32 = 256 * 1024;

/// A file of a person's, sent as it is read.
fn streamed(pool: sqlx::PgPool, file: Own) -> Response {
    let (id, size) = (file.id, file.size);
    let parts = futures_util::stream::try_unfold(0, move |at| {
        let pool = pool.clone();
        async move {
            if at >= size {
                return Ok::<_, std::io::Error>(None);
            }
            let part = files::part(&pool, id, at, PART)
                .await
                .map_err(std::io::Error::other)?
                .filter(|part| !part.is_empty())
                .ok_or_else(|| std::io::Error::other("the file was deleted"))?;
            Ok(Some((Bytes::from(part), at + PART)))
        }
    });
    let mut response = as_download(&file.name, Body::from_stream(parts).into_response());
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    response
}

/// A file as a download: no browser shows or runs what a website or a person put in it.
pub fn download(file: Stored) -> Response {
    as_download(&file.name, file.content.unwrap_or_default().into_response())
}

fn as_download(name: &str, mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition(name)).unwrap_or(HeaderValue::from_static("attachment")),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// GET /v1/files/{id}: the caller's own file.
pub async fn get_one(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<String>,
) -> Result<Response, ApiError> {
    let file = files::own(&state.pool, caller.user_id, parse_id(&id)?).await?;
    Ok(streamed(state.pool, file))
}

/// DELETE /v1/files/{id}: an uploaded file goes at once.
pub async fn remove(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<String>,
) -> Result<StatusCode, ApiError> {
    files::remove(&state.pool, caller.user_id, parse_id(&id)?).await?;
    Ok(StatusCode::NO_CONTENT)
}
