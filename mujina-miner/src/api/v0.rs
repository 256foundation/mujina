//! API v0 endpoints.
//!
//! Version 0 signals an unstable API -- breaking changes are expected
//! until the miner reaches 1.0.

use std::time::Duration;

use axum::{
    Json,
    extract::{Path, State},
    routing,
};
use tokio::sync::oneshot;
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};

use super::commands::SchedulerCommand;
use super::error::{ApiError, ErrorBody};
use super::server::SharedState;
use super::systree;
use crate::api_client::types::{MinerPatchRequest, MinerTelemetry, SourceTelemetry};

/// OpenAPI entries for the generic systree routes.
///
/// Axum routes the systree via a catch-all `/{*path}` pattern while
/// OpenAPI represents the same parameter as `/{path}`, so the schema
/// is declared here and merged into the router.
#[derive(OpenApi)]
#[openapi(
    paths(
        systree::read_root,
        systree::amend_root,
        systree::read,
        systree::replace,
        systree::amend,
        systree::forget,
    ),
    components(schemas(ErrorBody))
)]
struct SystreeApiDoc;

/// Build the v0 API routes with OpenAPI metadata.
pub fn routes() -> OpenApiRouter<SharedState> {
    OpenApiRouter::with_openapi(SystreeApiDoc::openapi())
        .routes(routes!(health))
        .routes(routes!(get_miner, patch_miner))
        .routes(routes!(get_sources))
        .routes(routes!(get_source))
        .route(
            "/",
            routing::get(systree::read_root).patch(systree::amend_root),
        )
        .route(
            TREE,
            routing::get(systree::read)
                .put(systree::replace)
                .patch(systree::amend)
                .delete(systree::forget),
        )
}

/// All paths in the systree, below the more specific routes above.
///
/// MIP-0001 UR4 makes the URL the JSON Pointer into the tree. The
/// miner and source documents are matched first, so they shadow the
/// tree at their own paths until the tree stores what they report.
const TREE: &str = "/{*path}";

/// Health check endpoint.
#[utoipa::path(
    get,
    path = "/health",
    tag = "health",
    responses(
        (status = OK, description = "Server is running", body = String),
    ),
)]
async fn health() -> &'static str {
    "OK"
}

/// Return the current miner state snapshot.
#[utoipa::path(
    get,
    path = "/miner",
    tag = "miner",
    responses(
        (status = OK, description = "Current miner telemetry", body = MinerTelemetry),
    ),
)]
async fn get_miner(State(state): State<SharedState>) -> Json<MinerTelemetry> {
    Json(state.miner_telemetry())
}

/// Apply partial updates to the miner configuration.
#[utoipa::path(
    patch,
    path = "/miner",
    tag = "miner",
    request_body = MinerPatchRequest,
    responses(
        (status = OK, description = "Updated miner telemetry", body = MinerTelemetry),
        (status = INTERNAL_SERVER_ERROR, description = "Command channel error", body = ErrorBody),
    ),
)]
async fn patch_miner(
    State(state): State<SharedState>,
    Json(req): Json<MinerPatchRequest>,
) -> Result<Json<MinerTelemetry>, ApiError> {
    if let Some(paused) = req.paused {
        let (tx, rx) = oneshot::channel();
        let cmd = if paused {
            SchedulerCommand::PauseMining { reply: tx }
        } else {
            SchedulerCommand::ResumeMining { reply: tx }
        };
        state
            .scheduler_cmd_tx
            .send(cmd)
            .await
            .map_err(|_| ApiError::internal("scheduler command channel closed"))?;
        // Result layers: timeout / channel-closed / command-error.
        let Ok(Ok(Ok(()))) = tokio::time::timeout(Duration::from_secs(5), rx).await else {
            return Err(ApiError::internal("scheduler command failed"));
        };
    }

    Ok(Json(state.miner_telemetry()))
}

/// Return all registered job sources.
#[utoipa::path(
    get,
    path = "/sources",
    tag = "sources",
    responses(
        (status = OK, description = "List of job sources", body = Vec<SourceTelemetry>),
    ),
)]
async fn get_sources(State(state): State<SharedState>) -> Json<Vec<SourceTelemetry>> {
    Json(state.miner_telemetry_rx.borrow().sources.clone())
}

/// Return a single source by name, or 404 if not found.
#[utoipa::path(
    get,
    path = "/sources/{name}",
    tag = "sources",
    params(
        ("name" = String, Path, description = "Source name"),
    ),
    responses(
        (status = OK, description = "Source details", body = SourceTelemetry),
        (status = NOT_FOUND, description = "Source not found", body = ErrorBody),
    ),
)]
async fn get_source(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<SourceTelemetry>, ApiError> {
    state
        .miner_telemetry_rx
        .borrow()
        .sources
        .iter()
        .find(|s| s.name == name)
        .cloned()
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("no source named {name}")))
}
