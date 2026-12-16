//! HTTP server lifecycle and router construction.

use std::sync::Arc;

use anyhow::Result;
use axum::{Router, response::Redirect, routing};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tower_http::trace::{DefaultMakeSpan, DefaultOnResponse, TraceLayer};
use tracing::Level;
use utoipa_axum::router::OpenApiRouter;
use utoipa_swagger_ui::SwaggerUi;

use super::{commands::SchedulerCommand, v0};
use crate::api_client::types::MinerTelemetry;
use crate::config::Configuration;
use crate::systree::Tree;
use crate::tracing::prelude::*;

/// API server configuration.
#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Address and port to bind the API server to.
    pub bind_addr: String,
}

/// Shared application state available to all handlers.
#[derive(Clone)]
pub(crate) struct SharedState {
    pub miner_telemetry_rx: watch::Receiver<MinerTelemetry>,
    pub scheduler_cmd_tx: mpsc::Sender<SchedulerCommand>,
    pub systree: Arc<Tree>,
    pub configuration: Arc<Configuration>,
}

impl SharedState {
    /// Returns the current miner telemetry.
    pub fn miner_telemetry(&self) -> MinerTelemetry {
        self.miner_telemetry_rx.borrow().clone()
    }
}

/// Start the API server.
///
/// This function starts the HTTP API server and runs until the provided
/// cancellation token is triggered. It binds to localhost only by default for
/// security.
pub async fn serve(
    config: ApiConfig,
    shutdown: CancellationToken,
    miner_telemetry_rx: watch::Receiver<MinerTelemetry>,
    scheduler_cmd_tx: mpsc::Sender<SchedulerCommand>,
    systree: Arc<Tree>,
    configuration: Arc<Configuration>,
) -> Result<()> {
    let app = build_router(miner_telemetry_rx, scheduler_cmd_tx, systree, configuration);

    let listener = TcpListener::bind(&config.bind_addr).await?;
    let actual_addr = listener.local_addr()?;

    info!(url = %format!("http://{}", actual_addr), "API server listening.");

    // Warn if binding to non-localhost addresses
    if !actual_addr.ip().is_loopback() {
        warn!(
            "API server is bound to a non-localhost address ({}). \
             This exposes the API to the network without authentication.",
            actual_addr.ip()
        );
    }

    // Run server with graceful shutdown
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.cancelled().await;
        })
        .await?;

    Ok(())
}

/// Build the application router with all API routes.
pub(crate) fn build_router(
    miner_telemetry_rx: watch::Receiver<MinerTelemetry>,
    scheduler_cmd_tx: mpsc::Sender<SchedulerCommand>,
    systree: Arc<Tree>,
    configuration: Arc<Configuration>,
) -> Router {
    let state = SharedState {
        miner_telemetry_rx,
        scheduler_cmd_tx,
        systree,
        configuration,
    };

    let (router, api) = OpenApiRouter::new()
        .nest("/api/v0", v0::routes())
        .with_state(state)
        .split_for_parts();

    router
        .route("/", routing::get(Redirect::permanent("/swagger-ui")))
        .route("/api", routing::get(Redirect::permanent("/swagger-ui")))
        .merge(SwaggerUi::new("/swagger-ui").url("/api/v0/openapi.json", api))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(DefaultMakeSpan::new().level(Level::TRACE))
                .on_response(DefaultOnResponse::new().level(Level::TRACE)),
        )
}
