use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tlink_player::{Player, TrackJob};
use tlink_plugin_sdk::HttpRequest as PluginHttpRequest;
use tlink_protocol::{
    DecodedTrack, Filters, Info, JsonObject, LoadResult, Player as PlayerModel, SessionInfo, Track, UpdatePlayer, UpdatePlayerTrack, UpdateSession, Version,
    VoiceState, decode_track as decode_encoded,
};
use tlink_sources::{SearchTypes, lyrics, sponsorblock};

use crate::{ApiError, ApiResult, AppState, Session};

pub const LAVALINK_VERSION: &str = "4.2.2";

fn semver() -> String {
    format!("{LAVALINK_VERSION}+tlink.{}", env!("CARGO_PKG_VERSION"))
}

pub async fn version() -> String {
    semver()
}

pub async fn info(State(state): State<AppState>) -> Json<Info> {
    Json(Info {
        version: Version {
            semver:      semver(),
            major:       4,
            minor:       2,
            patch:       2,
            pre_release: None,
            build:       Some(format!("tlink.{}", env!("CARGO_PKG_VERSION"))),
        },
        build_time:      state.config.build_time,
        git:             state.config.git.clone(),
        jvm:             "none (tlink, rust)".into(),
        lavaplayer:      format!("tlink-audio {}", env!("CARGO_PKG_VERSION")),
        source_managers: state.sources.names(),
        filters:         tlink_audio_filter_names(&state),
        plugins:         state.config.plugins.clone(),
    })
}

fn tlink_audio_filter_names(state: &AppState) -> Vec<String> {
    let mut names: Vec<String> = state.config.enabled_filters.iter().cloned().collect();
    names.sort();
    names
}

pub async fn stats(State(state): State<AppState>) -> Json<tlink_protocol::Stats> {
    Json(state.stats.collect(&state, false))
}

#[derive(Deserialize)]
pub struct IdentifierQuery {
    identifier: String,
}

pub async fn load_tracks(State(state): State<AppState>, Query(query): Query<IdentifierQuery>) -> Json<LoadResult> {
    Json(state.sources.load(&query.identifier).await)
}

#[derive(Deserialize)]
pub struct SearchQuery {
    query: String,
    types: Option<String>,
}

pub async fn load_search(State(state): State<AppState>, Query(query): Query<SearchQuery>) -> ApiResult<Response> {
    if !state.config.lavasearch {
        return Err(ApiError::not_found("lavasearch is disabled"));
    }

    let types  = SearchTypes::parse(query.types.as_deref());
    let result = state
        .sources
        .search(&query.query, types)
        .await
        .map_err(|error| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;

    let Some(result) = result.filter(|result| !result.is_empty()) else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };

    Ok(Json(result).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecodeQuery {
    encoded_track: Option<String>,
    track:         Option<String>,
}

fn decode(state: &AppState, encoded: &str, user_data: JsonObject) -> ApiResult<(Track, DecodedTrack)> {
    let decoded = decode_encoded(encoded).map_err(|error| ApiError::bad_request(format!("invalid encoded track: {error}")))?;
    let track   = state.sources.track_from_decoded(encoded.to_owned(), &decoded, user_data);
    Ok((track, decoded))
}

pub async fn decode_track(State(state): State<AppState>, Query(query): Query<DecodeQuery>) -> ApiResult<Json<Track>> {
    let encoded = query.encoded_track.or(query.track).ok_or_else(|| ApiError::bad_request("missing encodedTrack query parameter"))?;
    Ok(Json(decode(&state, &encoded, JsonObject::new())?.0))
}

pub async fn decode_tracks(State(state): State<AppState>, Json(encoded): Json<Vec<String>>) -> ApiResult<Json<Vec<Track>>> {
    encoded.iter().map(|track| decode(&state, track, JsonObject::new()).map(|(track, _)| track)).collect::<ApiResult<Vec<_>>>().map(Json)
}

fn session(state: &AppState, session_id: &str) -> ApiResult<Arc<Session>> {
    state.sessions.lock().get(session_id).cloned().ok_or_else(|| ApiError::not_found(format!("Session not found: {session_id}")))
}

fn guild(raw: &str) -> ApiResult<u64> {
    raw.parse().map_err(|_| ApiError::bad_request(format!("invalid guild id {raw}")))
}

fn player_model(player: &Player) -> PlayerModel {
    let snapshot = player.snapshot();

    PlayerModel {
        guild_id: player.guild_id.to_string(),
        track:    snapshot.track,
        volume:   snapshot.volume,
        paused:   snapshot.paused,
        state:    snapshot.state,
        voice:    snapshot.voice,
        filters:  snapshot.filters,
    }
}

pub async fn update_session(State(state): State<AppState>, Path(session_id): Path<String>, Json(update): Json<UpdateSession>) -> ApiResult<Json<SessionInfo>> {
    let session              = session(&state, &session_id)?;
    let (resuming, timeout)  = session.resuming();
    let resuming             = update.resuming.unwrap_or(resuming);
    let timeout              = update.timeout.unwrap_or(timeout);
    session.set_resuming(resuming, timeout);
    Ok(Json(SessionInfo { resuming, timeout }))
}

pub async fn list_players(State(state): State<AppState>, Path(session_id): Path<String>) -> ApiResult<Json<Vec<PlayerModel>>> {
    let session = session(&state, &session_id)?;
    Ok(Json(session.players().iter().map(|player| player_model(player)).collect()))
}

pub async fn get_player(State(state): State<AppState>, Path((session_id, guild_id)): Path<(String, String)>) -> ApiResult<Json<PlayerModel>> {
    let session = session(&state, &session_id)?;
    let player  = session.player(guild(&guild_id)?).ok_or_else(|| ApiError::not_found("Player not found"))?;
    Ok(Json(player_model(&player)))
}

pub async fn delete_player(State(state): State<AppState>, Path((session_id, guild_id)): Path<(String, String)>) -> ApiResult<StatusCode> {
    let session = session(&state, &session_id)?;
    session.remove_player(guild(&guild_id)?);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateQuery {
    #[serde(default)]
    no_replace: bool,
}

async fn resolve(state: &AppState, update: &UpdatePlayerTrack) -> ApiResult<Option<(Track, DecodedTrack)>> {
    let user_data = update.user_data.clone().unwrap_or_default();

    if let Some(encoded) = &update.encoded {
        return match encoded {
            Some(encoded) => decode(state, encoded, user_data).map(Some),
            None => Ok(None),
        };
    }

    let identifier = update.identifier.as_deref().ok_or_else(|| ApiError::bad_request("track needs either encoded or identifier"))?;

    match state.sources.load(identifier).await {
        LoadResult::Track(track) => {
            let encoded = track.encoded.clone();
            let (mut resolved, decoded) = decode(state, &encoded, user_data)?;
            resolved.plugin_info = track.plugin_info;
            Ok(Some((resolved, decoded)))
        }
        LoadResult::Error(exception) => Err(ApiError::bad_request(format!("Failed to load track: {}", exception.message.unwrap_or_default()))),
        _ => Err(ApiError::bad_request("The provided identifier did not resolve to a single track")),
    }
}

fn validate_filters(state: &AppState, filters: &Filters) -> ApiResult<()> {
    let used = [
        ("volume", filters.volume.is_some()),
        ("equalizer", filters.equalizer.is_some()),
        ("karaoke", filters.karaoke.is_some()),
        ("timescale", filters.timescale.is_some()),
        ("tremolo", filters.tremolo.is_some()),
        ("vibrato", filters.vibrato.is_some()),
        ("distortion", filters.distortion.is_some()),
        ("rotation", filters.rotation.is_some()),
        ("channelMix", filters.channel_mix.is_some()),
        ("lowPass", filters.low_pass.is_some()),
    ];

    let mut disabled: Vec<&str> = used
        .iter()
        .filter(|(name, used)| *used && !state.config.enabled_filters.contains(*name))
        .map(|(name, _)| *name)
        .collect();

    for name in filters.plugin_filters.keys() {
        if matches!(name.as_str(), "echo" | "high-pass" | "low-pass" | "normalization") && !state.config.enabled_filters.contains(name.as_str()) {
            disabled.push(name.as_str());
        }
    }

    if !disabled.is_empty() {
        return Err(ApiError::bad_request(format!("Following filters are disabled in the config: {}", disabled.join(", "))));
    }

    Ok(())
}

pub async fn update_player(
    State(state): State<AppState>,
    Path((session_id, guild_id)): Path<(String, String)>,
    Query(query): Query<UpdateQuery>,
    Json(update): Json<UpdatePlayer>,
) -> ApiResult<Json<PlayerModel>> {
    let session  = session(&state, &session_id)?;
    let guild_id = guild(&guild_id)?;

    if update.volume.is_some_and(|volume| volume > 1_000) {
        return Err(ApiError::bad_request("volume must be between 0 and 1000"));
    }

    if let Some(filters) = &update.filters {
        validate_filters(&state, filters)?;
    }

    let track_update = match (&update.track, &update.encoded_track, &update.identifier) {
        (Some(track), _, _) => Some(track.clone()),
        (None, Some(encoded), _) => Some(UpdatePlayerTrack { encoded: Some(encoded.clone()), identifier: None, user_data: None }),
        (None, None, Some(identifier)) => Some(UpdatePlayerTrack { encoded: None, identifier: Some(identifier.clone()), user_data: None }),
        (None, None, None) => None,
    };

    let wants_track = track_update.as_ref().is_some_and(|track| track.encoded.is_some() || track.identifier.is_some());
    let resolved    = match &track_update {
        Some(track) if wants_track => Some(resolve(&state, track).await?),
        _ => None,
    };

    let player = session.player_or_create(guild_id, &state);

    if let Some(voice) = update.voice.clone() {
        player.connect(voice).map_err(ApiError::bad_request)?;
    }

    if let Some(filters) = update.filters.clone() {
        player.set_filters(filters);
    }

    if let Some(volume) = update.volume {
        player.set_volume(volume);
    }

    if let Some(paused) = update.paused {
        player.set_paused(paused);
    }

    let end_time = update.end_time.flatten();

    match resolved {
        Some(Some((track, decoded))) => {
            if !(query.no_replace && player.current_track().is_some()) {
                player.play(TrackJob { track, decoded, start_ms: update.position.unwrap_or(0), end_ms: end_time });
            }
        }
        Some(None) => player.stop(tlink_protocol::TrackEndReason::Stopped),
        None => {
            if let Some(user_data) = track_update.and_then(|track| track.user_data) {
                player.set_user_data(user_data);
            }

            if let Some(position) = update.position {
                player.seek(position);
            }

            if update.end_time.is_some() {
                player.set_end_time(end_time);
            }
        }
    }

    if let Some(next) = &update.tlink.next_track {
        let crossfade = update.tlink.crossfade_ms.unwrap_or(0);

        let job = match next {
            Some(next) => resolve(&state, next).await?.map(|(track, decoded)| TrackJob { track, decoded, start_ms: 0, end_ms: None }),
            None => None,
        };

        if !player.set_next(job, crossfade) {
            return Err(ApiError::bad_request("nextTrack needs a playing track"));
        }
    }

    Ok(Json(player_model(&player)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricsQuery {
    track:              String,
    #[serde(default)]
    skip_track_source:  bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SkipTrackSourceQuery {
    #[serde(default)]
    skip_track_source: bool,
}

pub async fn lyrics(State(state): State<AppState>, Query(query): Query<LyricsQuery>) -> ApiResult<Response> {
    let (_, decoded) = decode(&state, &query.track, JsonObject::new())?;
    lyrics_response(&state, &decoded, query.skip_track_source).await
}

pub async fn player_lyrics(
    State(state): State<AppState>,
    Path((session_id, guild_id)): Path<(String, String)>,
    Query(query): Query<SkipTrackSourceQuery>,
) -> ApiResult<Response> {
    let session = session(&state, &session_id)?;
    let player  = session.player(guild(&guild_id)?).ok_or_else(|| ApiError::not_found("Player not found"))?;
    let track   = player.current_track().ok_or_else(|| ApiError::not_found("Player is not playing a track"))?;
    let (_, decoded) = decode(&state, &track.encoded, JsonObject::new())?;
    lyrics_response(&state, &decoded, query.skip_track_source).await
}

async fn lyrics_response(state: &AppState, decoded: &DecodedTrack, skip_track_source: bool) -> ApiResult<Response> {
    if !state.config.lyrics {
        return Err(ApiError::not_found("lyrics are disabled"));
    }

    match lyrics::find(&state.sources, &decoded.info, skip_track_source).await {
        Ok(Some(found)) => Ok(Json(found).into_response()),
        Ok(None) => Err(ApiError::not_found("Lyrics not found")),
        Err(error) => Err(ApiError::new(StatusCode::BAD_GATEWAY, format!("lyrics lookup failed: {error}"))),
    }
}

fn player_of(state: &AppState, session_id: &str, guild_id: &str) -> ApiResult<Arc<Player>> {
    let session = session(state, session_id)?;
    session.player(guild(guild_id)?).ok_or_else(|| ApiError::not_found("Player not found"))
}

pub async fn get_categories(State(state): State<AppState>, Path((session_id, guild_id)): Path<(String, String)>) -> ApiResult<Json<Vec<String>>> {
    Ok(Json(player_of(&state, &session_id, &guild_id)?.sponsorblock_categories()))
}

pub async fn put_categories(State(state): State<AppState>, Path((session_id, guild_id)): Path<(String, String)>, Json(categories): Json<Vec<String>>) -> ApiResult<StatusCode> {
    if !state.config.sponsorblock {
        return Err(ApiError::not_found("sponsorblock is disabled"));
    }

    if let Some(unknown) = categories.iter().find(|category| !sponsorblock::CATEGORIES.contains(&category.as_str())) {
        return Err(ApiError::bad_request(format!("unknown sponsorblock category {unknown}")));
    }

    player_of(&state, &session_id, &guild_id)?.set_sponsorblock_categories(categories);
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete_categories(State(state): State<AppState>, Path((session_id, guild_id)): Path<(String, String)>) -> ApiResult<StatusCode> {
    player_of(&state, &session_id, &guild_id)?.set_sponsorblock_categories(Vec::new());
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct LayerRequest {
    id:     Option<String>,
    track:  UpdatePlayerTrack,
    #[serde(default = "full_volume")]
    volume: f32,
}

fn full_volume() -> f32 {
    1.0
}

pub async fn add_layer(State(state): State<AppState>, Path((session_id, guild_id)): Path<(String, String)>, Json(request): Json<LayerRequest>) -> ApiResult<Json<Value>> {
    let player              = player_of(&state, &session_id, &guild_id)?;
    let (track, decoded)    = resolve(&state, &request.track).await?.ok_or_else(|| ApiError::bad_request("layer needs a track"))?;
    let id                  = request.id.unwrap_or_else(|| format!("layer-{}", state.connection_ids.fetch_add(1, Ordering::Relaxed)));
    player.add_layer(id.clone(), TrackJob { track, decoded, start_ms: 0, end_ms: None }, request.volume.clamp(0.0, 5.0));
    Ok(Json(json!({ "id": id })))
}

pub async fn remove_layer(State(state): State<AppState>, Path((session_id, guild_id, layer_id)): Path<(String, String, String)>) -> ApiResult<StatusCode> {
    let player = player_of(&state, &session_id, &guild_id)?;

    if !player.remove_layer(layer_id) {
        return Err(ApiError::not_found("no mixer is running on this player"));
    }

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerExport {
    guild_id:  String,
    track:     Option<ExportedTrack>,
    position:  u64,
    paused:    bool,
    volume:    u16,
    filters:   Filters,
    voice:     VoiceState,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedTrack {
    encoded:   String,
    user_data: JsonObject,
}

pub async fn export_player(State(state): State<AppState>, Path((session_id, guild_id)): Path<(String, String)>) -> ApiResult<Json<PlayerExport>> {
    let player   = player_of(&state, &session_id, &guild_id)?;
    let snapshot = player.snapshot();

    Ok(Json(PlayerExport {
        guild_id: player.guild_id.to_string(),
        track:    snapshot.track.map(|track| ExportedTrack { encoded: track.encoded, user_data: track.user_data }),
        position: snapshot.state.position,
        paused:   snapshot.paused,
        volume:   snapshot.volume,
        filters:  snapshot.filters,
        voice:    snapshot.voice,
    }))
}

pub async fn import_player(State(state): State<AppState>, Path(session_id): Path<String>, Json(export): Json<PlayerExport>) -> ApiResult<Json<PlayerModel>> {
    let session = session(&state, &session_id)?;
    let player  = session.player_or_create(guild(&export.guild_id)?, &state);

    validate_filters(&state, &export.filters)?;
    player.set_filters(export.filters);
    player.set_volume(export.volume);
    player.set_paused(export.paused);

    if export.voice.channel_id.is_some() {
        player.connect(export.voice).map_err(ApiError::bad_request)?;
    }

    if let Some(track) = export.track {
        let (track, decoded) = decode(&state, &track.encoded, track.user_data)?;
        player.play(TrackJob { track, decoded, start_ms: export.position, end_ms: None });
    }

    Ok(Json(player_model(&player)))
}

pub async fn route_planner_status(State(state): State<AppState>) -> Response {
    match state.sources.http.planner() {
        Some(planner) => Json(planner.status()).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

#[derive(Deserialize)]
pub struct FreeAddress {
    address: String,
}

pub async fn free_address(State(state): State<AppState>, Json(body): Json<FreeAddress>) -> ApiResult<StatusCode> {
    let planner = state.sources.http.planner().ok_or_else(|| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "Can't access disabled route planner"))?;
    let address = body.address.parse().map_err(|_| ApiError::bad_request(format!("invalid address {}", body.address)))?;
    planner.free_address(address);
    Ok(StatusCode::NO_CONTENT)
}

pub async fn free_all(State(state): State<AppState>) -> ApiResult<StatusCode> {
    let planner = state.sources.http.planner().ok_or_else(|| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "Can't access disabled route planner"))?;
    planner.free_all();
    Ok(StatusCode::NO_CONTENT)
}

pub async fn drain(State(state): State<AppState>) -> Json<Value> {
    state.draining.store(true, Ordering::Relaxed);
    let players: usize = state.sessions.lock().values().map(|session| session.players().len()).sum();
    Json(json!({ "draining": true, "players": players }))
}

pub async fn health(State(state): State<AppState>) -> Response {
    if state.draining.load(Ordering::Relaxed) {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "status": "draining", "draining": true }))).into_response();
    }

    (StatusCode::OK, Json(json!({ "status": "ok", "draining": false }))).into_response()
}

pub async fn plugin_root(State(state): State<AppState>, Path(name): Path<String>, request: Request) -> ApiResult<Response> {
    dispatch_plugin_http(state, name, "/".to_owned(), request).await
}

pub async fn plugin_route(State(state): State<AppState>, Path((name, path)): Path<(String, String)>, request: Request) -> ApiResult<Response> {
    dispatch_plugin_http(state, name, format!("/{path}"), request).await
}

async fn dispatch_plugin_http(state: AppState, name: String, path: String, request: Request) -> ApiResult<Response> {
    let Some(host) = &state.plugins else {
        return Err(ApiError::not_found(format!("plugin {name} not found")));
    };

    let (parts, body) = request.into_parts();
    let method        = parts.method.as_str().to_owned();
    let query         = parts.uri.query().unwrap_or_default().to_owned();
    let headers       = parts
        .headers
        .iter()
        .filter_map(|(key, value)| value.to_str().ok().map(|value| (key.as_str().to_owned(), value.to_owned())))
        .collect();
    let body          = to_bytes(body, 2 * 1024 * 1024).await.map_err(|error| ApiError::bad_request(error.to_string()))?.to_vec();

    let plugin_request = PluginHttpRequest { method, path, query, headers, body };

    let Some(result) = host.handle_http(&name, plugin_request).await else {
        return Err(ApiError::not_found(format!("plugin {name} not found")));
    };

    let plugin_response = result.map_err(|error| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    let status          = StatusCode::from_u16(plugin_response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response    = Response::builder().status(status);

    for (key, value) in plugin_response.headers {
        if let (Ok(key), Ok(value)) = (HeaderName::from_bytes(key.as_bytes()), HeaderValue::from_str(&value)) {
            response = response.header(key, value);
        }
    }

    response
        .body(Body::from(plugin_response.body))
        .map_err(|error| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}
