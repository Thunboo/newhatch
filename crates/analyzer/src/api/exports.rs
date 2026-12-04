use std::{io, sync::Arc};

use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get},
    Json, Router,
};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use super::{blocking, ApiError, ApiState};
use crate::exports::{Export, ExportError};

pub(super) fn routes() -> Router<Arc<ApiState>> {
    Router::new()
        .route("/api/exports", get(list).post(create))
        .route("/api/exports/{id}", delete(remove))
        .route("/api/exports/{id}/download", get(download))
}

#[derive(Deserialize)]
struct Create {
    source_id: i64,
    // null selects the full retained period; an omitted value uses five minutes.
    #[serde(default = "default_minutes")]
    minutes: Option<u64>,
}

fn default_minutes() -> Option<u64> {
    Some(5)
}

async fn create(
    State(state): State<Arc<ApiState>>,
    Json(input): Json<Create>,
) -> Result<(StatusCode, Json<Export>), ApiError> {
    if input.minutes == Some(0) {
        return Err(ApiError::bad_request("minutes must be positive"));
    }
    let end = (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1000) as i64;
    let start = input.minutes.map(|n| {
        let span = i64::try_from(n.saturating_mul(60_000_000)).unwrap_or(i64::MAX);
        end.saturating_sub(span)
    });
    let job = blocking(move || state.exports.create(input.source_id, start, end)).await?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

#[derive(Deserialize)]
struct PageQuery {
    before: Option<i64>,
}

#[derive(Serialize)]
struct ExportPage {
    items: Vec<Export>,
    next: Option<i64>,
}

async fn list(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<PageQuery>,
) -> Result<Json<ExportPage>, ApiError> {
    let mut items = blocking(move || state.exports.list(query.before)).await?;
    let next = if items.len() > 50 {
        items.truncate(50);
        items.last().map(|job| job.id)
    } else {
        None
    };
    Ok(Json(ExportPage { items, next }))
}

async fn remove(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    blocking(move || state.exports.delete(id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn download(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let (file, size) = blocking(move || {
        let file = state.exports.download(id)?;
        let size = file.metadata()?.len();
        Ok((tokio::fs::File::from_std(file), size))
    })
    .await?;
    let stream = stream::try_unfold(file, |mut file| async move {
        let mut buf = vec![0u8; 64 * 1024];
        let count = file.read(&mut buf).await?;
        buf.truncate(count);
        Ok::<_, io::Error>((count != 0).then(|| (Bytes::from(buf), file)))
    });
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "application/x-ndjson; charset=utf-8".into(),
            ),
            (header::CONTENT_LENGTH, size.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"traffic-{id}.jsonl\""),
            ),
            (
                header::HeaderName::from_static("x-accel-buffering"),
                "no".into(),
            ),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

pub(super) fn export_error(error: &ExportError) -> ApiError {
    let status = match error {
        ExportError::Missing => StatusCode::NOT_FOUND,
        ExportError::Active | ExportError::Unavailable => StatusCode::CONFLICT,
    };
    ApiError {
        status,
        message: error.to_string(),
    }
}
