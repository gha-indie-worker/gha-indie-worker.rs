use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::Arc,
};

use tokio::{
    fs,
    sync::{RwLock, Semaphore},
};

mod config;
mod db;
mod db_capabilities;
mod ecr;
mod entity;
mod events;
mod exec;
mod fiducia;
mod gh_secrets;
// Pure classifier lands before the durable queue observer wiring. Keep it
// compiled/tested now without pretending the observer integration exists.
#[allow(dead_code)]
mod hosted_ci;
mod http;
mod jobs;
mod lambda_exec;
mod log_sidecar;
mod log_sidecar_security;
mod nats_submit;
mod profiles;
mod state;
mod types;
mod util;
mod validation;
mod webhooks;

use config::{config_from_env, env_u64, env_usize, env_value, first_env, Config};
use exec::append_log;
use http::build_router;
use jobs::enqueue_build;
use nats_submit::submit_from_nats;
use state::{AppState, Counters, DEFAULT_PORT, SERVICE_NAME};
use types::{BuildJobRecord, BuildRequest, BuildStatus, DeployRequest, NatsSubmitError};
use util::now_ms;

#[tokio::main]
async fn main() {
    let _otel = dd_telemetry::init("dd-build-server");

    let config = Arc::new(config_from_env());
    let host = env_value("HOST", "0.0.0.0");
    let port = env_u64("PORT", DEFAULT_PORT as u64) as u16;
    let max_concurrent = env_usize("BUILD_SERVER_MAX_CONCURRENT_BUILDS", 1);

    if let Err(error) = fs::create_dir_all(&config.work_root).await {
        panic!("failed to create build server work root: {error}");
    }

    // The receiver is optional and failure-isolated. Invalid configuration or
    // spawn failure disables only the sidecar copy; normal worker stdio and
    // bounded file logging remain available. Explicit environment inheritance
    // is additionally fail-closed against worker credentials, protocol
    // overrides, and process/runtime injection controls.
    if log_sidecar_security::receiver_environment_is_safe() {
        log_sidecar::init();
    } else {
        tracing::warn!(
            "build log receiver disabled: environment allowlist contains a reserved or unsafe variable"
        );
    }

    // Optional Postgres persistence (own database dd_build_server on RDS). A
    // configured database requires an explicit normal-runtime capability; the
    // process never infers write authority from the presence of a DSN.
    let db = match config.database_url.as_deref() {
        Some(url) => {
            let profile_name = first_env(&["BUILD_SERVER_DATABASE_PROFILE"]).unwrap_or_else(|| {
                panic!(
                    "BUILD_SERVER_DATABASE_URL was set but BUILD_SERVER_DATABASE_PROFILE is missing; expected api_rw or worker_rw"
                )
            });
            let profile = db::DatabaseCapabilityProfile::require_writer(&profile_name)
                .unwrap_or_else(|error| match error {
                    db::DatabaseProfileError::Unknown => panic!(
                        "BUILD_SERVER_DATABASE_PROFILE is invalid; expected one of web_ro, api_rw, worker_ro, worker_rw, migrator"
                    ),
                    db::DatabaseProfileError::ReadOnlyOrMigrator => panic!(
                        "BUILD_SERVER_DATABASE_PROFILE does not permit this writable build-server database pool; use api_rw or worker_rw"
                    ),
                });
            match db::connect(url, profile).await {
                Ok(connection) => {
                    db::fail_interrupted_jobs(&connection).await;
                    Some(connection)
                }
                Err(db::DatabaseConnectError::Profile(_)) => {
                    panic!(
                        "BUILD_SERVER_DATABASE_PROFILE does not permit this writable build-server database pool; use api_rw or worker_rw"
                    );
                }
                Err(error) => {
                    // Never interpolate the error (`{error}` / `{error:?}`):
                    // parser/driver errors can inline the full connection string,
                    // including the password, which would land the DSN in pod logs.
                    // Discard it and emit only a fixed message.
                    let _ = error;
                    panic!(
                        "BUILD_SERVER_DATABASE_URL was set but connect failed (message suppressed to avoid leaking the DSN)"
                    );
                }
            }
        }
        None => {
            tracing::info!(
                "no BUILD_SERVER_DATABASE_URL configured; running with in-memory jobs only"
            );
            None
        }
    };

    // Optional NATS (on by default; failure is non-fatal — the server still
    // serves HTTP, it just won't publish/consume events).
    let nats = if config.nats_enabled {
        match events::connect(&config.nats_url).await {
            Ok(client) => Some(client),
            Err(error) => {
                tracing::warn!("NATS disabled: {error}");
                None
            }
        }
    } else {
        None
    };

    let holder = format!("dd-build-server/{}", uuid::Uuid::new_v4());

    let state = AppState {
        config: config.clone(),
        http: reqwest::Client::new(),
        jobs: Arc::new(RwLock::new(HashMap::new())),
        semaphore: Arc::new(Semaphore::new(max_concurrent)),
        counters: Arc::new(Counters::default()),
        db,
        nats,
        holder,
        recent_request_ids: Arc::new(RwLock::new(HashSet::new())),
    };

    // Durable JetStream build-request intake (opt-in).
    if config.nats_intake_enabled && state.nats.is_some() {
        tokio::spawn(events::run_request_intake(state.clone()));
    }
    // Periodic GitHub Actions secret sync (opt-in; 0 interval = manual only).
    if config.gh_sync_enabled && !config.gh_sync_interval.is_zero() {
        tokio::spawn(gh_secrets::run_periodic_sync(state.clone()));
    }

    // The production route table lives with the handlers it composes
    // (`http::build_router`), so the e2e suite drives the exact same router
    // in-process via `tower::ServiceExt::oneshot`.
    let app = build_router(state);

    tokio::spawn(dd_runtime_config_client::register_with_control_plane());

    let address: SocketAddr = format!("{host}:{port}")
        .parse()
        .expect("failed to parse bind address");
    tracing::info!("{SERVICE_NAME} listening on http://{address}");

    let listener = tokio::net::TcpListener::bind(address)
        .await
        .expect("failed to bind tcp listener");
    let serve_result = axum::serve(listener, app.layer(dd_telemetry::http_trace_layer()))
        .with_graceful_shutdown(shutdown_signal())
        .await;

    // A single hard deadline covers drain + EOF + receiver exit + forced
    // termination. Sidecar cleanup never extends worker shutdown by >8s.
    log_sidecar::shutdown().await;
    serve_result.expect("axum server crashed");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
