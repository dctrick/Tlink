mod error;
mod rest;
mod session;
mod stats;
mod ws;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, patch, post};
use parking_lot::Mutex;
use tlink_player::PlayerContext;
use tlink_plugins::PluginHost;
use tlink_protocol::{Git, OutgoingMessage, PluginEntry};
use tlink_sources::Sources;
use tracing::info;

pub use error::{ApiError, ApiResult};
pub use session::Session;

#[derive(Debug, Clone)]
pub struct TlsConfig {
    pub cert_path: String,
    pub key_path:  String,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub address:                SocketAddr,
    pub password:               String,
    pub player_update_interval: u64,
    pub enabled_filters:        HashSet<String>,
    pub plugins:                Vec<PluginEntry>,
    pub metrics_path:           Option<String>,
    pub lyrics:                 bool,
    pub sponsorblock:           bool,
    pub lavasearch:             bool,
    pub log_requests:           bool,
    pub tls:                    Option<TlsConfig>,
    pub build_time:             i64,
    pub git:                    Git,
}

pub struct StateInner {
    pub config:         ServerConfig,
    pub sessions:       Mutex<HashMap<String, Arc<Session>>>,
    pub sources:        Arc<Sources>,
    pub players:        Arc<PlayerContext>,
    pub plugins:        Option<Arc<PluginHost>>,
    pub started:        Instant,
    pub stats:          stats::StatsCollector,
    pub connection_ids: AtomicU64,
    pub draining:       AtomicBool,
}

pub type AppState = Arc<StateInner>;

pub fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("system clock is before the unix epoch").as_millis() as u64
}

pub fn build_state(config: ServerConfig, sources: Arc<Sources>, players: Arc<PlayerContext>) -> AppState {
    build_state_with_plugins(config, sources, players, None)
}

pub fn build_state_with_plugins(config: ServerConfig, sources: Arc<Sources>, players: Arc<PlayerContext>, plugins: Option<Arc<PluginHost>>) -> AppState {
    Arc::new(StateInner {
        config,
        sessions:       Mutex::new(HashMap::new()),
        sources,
        stats:          stats::StatsCollector::new(),
        players,
        plugins,
        started:        Instant::now(),
        connection_ids: AtomicU64::new(1),
        draining:       AtomicBool::new(false),
    })
}

pub fn router(state: AppState) -> Router {
    let session_routes = Router::new()
        .route("/", patch(rest::update_session))
        .route("/players", get(rest::list_players))
        .route("/players/import", post(rest::import_player))
        .route("/players/{guild_id}", get(rest::get_player).patch(rest::update_player).delete(rest::delete_player))
        .route("/players/{guild_id}/export", get(rest::export_player))
        .route("/players/{guild_id}/track/lyrics", get(rest::player_lyrics))
        .route("/players/{guild_id}/sponsorblock/categories", get(rest::get_categories).put(rest::put_categories).delete(rest::delete_categories))
        .route("/players/{guild_id}/mixer", post(rest::add_layer))
        .route("/players/{guild_id}/mixer/{layer_id}", delete(rest::remove_layer))
        .route("/players/{guild_id}/receive", get(ws::receive));

    let mut v4 = Router::new()
        .route("/websocket", get(ws::websocket))
        .route("/info", get(rest::info))
        .route("/stats", get(rest::stats))
        .route("/loadtracks", get(rest::load_tracks))
        .route("/loadsearch", get(rest::load_search))
        .route("/decodetrack", get(rest::decode_track))
        .route("/decodetracks", post(rest::decode_tracks))
        .route("/lyrics", get(rest::lyrics))
        .route("/routeplanner/status", get(rest::route_planner_status))
        .route("/routeplanner/free/address", post(rest::free_address))
        .route("/routeplanner/free/all", post(rest::free_all))
        .route("/tlink/drain", post(rest::drain))
        .route("/plugins/{name}", any(rest::plugin_root))
        .route("/plugins/{name}/{*path}", any(rest::plugin_route))
        .nest("/sessions/{session_id}", session_routes);

    if let Some(path) = &state.config.metrics_path {
        v4 = v4.route_service(path, get(stats::metrics).with_state(Arc::clone(&state)));
    }

    let protected = Router::new()
        .route("/version", get(rest::version))
        .nest("/v4", v4)
        .layer(middleware::from_fn(error_context))
        .layer(middleware::from_fn_with_state(Arc::clone(&state), authorize))
        .with_state(Arc::clone(&state));

    let mut app = Router::new()
        .route("/health", get(rest::health))
        .with_state(Arc::clone(&state))
        .merge(protected);

    if state.config.log_requests {
        app = app.layer(tower_http::trace::TraceLayer::new_for_http());
    }

    app
}

async fn authorize(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let provided = request.headers().get(header::AUTHORIZATION).and_then(|value| value.to_str().ok());

    if provided != Some(state.config.password.as_str()) {
        let path = request.uri().path().to_owned();
        tracing::warn!(path, "rejected request with a missing or wrong Authorization header");
        return ApiError::new(StatusCode::UNAUTHORIZED, "Unauthorized").at(&path, false).into_response();
    }

    next.run(request).await
}

async fn error_context(request: Request, next: Next) -> Response {
    let path  = request.uri().path().to_owned();
    let trace = request.uri().query().is_some_and(|query| query.split('&').any(|pair| pair == "trace=true"));
    let response = next.run(request).await;

    if response.status().is_success() || response.headers().get(header::CONTENT_TYPE) != Some(&HeaderValue::from_static("application/json")) {
        return response;
    }

    let (mut parts, body) = response.into_parts();

    let bytes = match to_bytes(body, 64 * 1024).await {
        Ok(bytes) => bytes,
        Err(error) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("failed to read error body: {error}")).into_response(),
    };

    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };

    if value.get("path").and_then(serde_json::Value::as_str) == Some("") {
        value["path"] = path.into();

        if !trace && let Some(object) = value.as_object_mut() {
            object.remove("trace");
        }
    }

    let body = serde_json::to_vec(&value).expect("json value serializes");
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(body))
}

pub fn spawn_background(state: AppState) {
    let updates = Arc::clone(&state);

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(updates.config.player_update_interval.max(1)));

        loop {
            interval.tick().await;
            let sessions: Vec<Arc<Session>> = updates.sessions.lock().values().cloned().collect();

            for session in sessions.iter().filter(|session| session.is_connected()) {
                for player in session.players() {
                    let snapshot = player.snapshot();

                    session.send_message(&OutgoingMessage::PlayerUpdate { guild_id: player.guild_id.to_string(), state: snapshot.state });
                }
            }
        }
    });

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));

        loop {
            interval.tick().await;
            let stats    = state.stats.collect(&state, true);
            let message  = OutgoingMessage::Stats(Box::new(stats));
            let sessions: Vec<Arc<Session>> = state.sessions.lock().values().cloned().collect();

            for session in sessions.iter().filter(|session| session.is_connected()) {
                session.send_message(&message);
            }
        }
    });
}

pub async fn serve(state: AppState) -> std::io::Result<()> {
    let address = state.config.address;
    spawn_background(Arc::clone(&state));

    if let Some(tls) = &state.config.tls {
        let rustls = axum_server::tls_rustls::RustlsConfig::from_pem_file(&tls.cert_path, &tls.key_path).await?;
        let handle = axum_server::Handle::new();
        let stopper = handle.clone();

        tokio::spawn(async move {
            shutdown_signal().await;
            stopper.graceful_shutdown(Some(Duration::from_secs(10)));
        });

        info!(%address, "tlink is listening with tls");

        axum_server::bind_rustls(address, rustls)
            .handle(handle)
            .serve(router(Arc::clone(&state)).into_make_service_with_connect_info::<SocketAddr>())
            .await?;
    } else {
        let listener = tokio::net::TcpListener::bind(address).await?;
        info!(%address, "tlink is listening");

        axum::serve(listener, router(Arc::clone(&state)).into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(shutdown_signal())
            .await?;
    }

    let sessions: Vec<Arc<Session>> = state.sessions.lock().drain().map(|(_, session)| session).collect();

    for session in sessions {
        session.destroy();
    }

    Ok(())
}

async fn shutdown_signal() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::error!(%error, "failed to listen for shutdown signal");
        std::future::pending::<()>().await;
    }

    info!("shutting down");
}
