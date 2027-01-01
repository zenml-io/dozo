//! JSON and ATIF uploads share the same admission limit and decompression ceiling.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::sync::OwnedSemaphorePermit;

use super::{MAX_HTTP_BODY_BYTES, ServerState, map_ingest_err};
use crate::wire::{decode_json_batch, decompress_http_body};
use crate::{CommitReceipt, Result};

async fn decode<T: Send + 'static>(
    state: &ServerState,
    headers: &HeaderMap,
    body: Bytes,
    parse: impl FnOnce(Vec<u8>) -> Result<T> + Send + 'static,
) -> std::result::Result<(T, OwnedSemaphorePermit), Response> {
    let permit = state
        .ingest_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| {
            (StatusCode::SERVICE_UNAVAILABLE, "ingest semaphore closed").into_response()
        })?;
    let encoding = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let data = tokio::task::spawn_blocking(move || {
        parse(decompress_http_body(
            &body,
            encoding.as_deref(),
            MAX_HTTP_BODY_BYTES,
        )?)
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("decode join: {e}"),
        )
            .into_response()
    })?
    .map_err(map_ingest_err)?;
    Ok((data, permit))
}

pub(super) async fn json(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<Json<CommitReceipt>, Response> {
    let (batch, permit) = decode(&state, &headers, body, |bytes| decode_json_batch(&bytes)).await?;
    state
        .engine
        .ingest_with_permit(batch, Some(permit))
        .await
        .map(Json)
        .map_err(map_ingest_err)
}

pub(super) async fn atif(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<Json<crate::atif_ingest::AtifReceipt>, Response> {
    let (doc, permit) = decode(&state, &headers, body, crate::atif_ingest::parse).await?;
    state
        .engine
        .publish_atif(doc, Some(permit))
        .await
        .map(Json)
        .map_err(map_ingest_err)
}
