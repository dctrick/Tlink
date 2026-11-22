use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use rand::distr::{Alphanumeric, SampleString};
use tlink_protocol::OutgoingMessage;
use tokio::sync::{broadcast, mpsc};
use tracing::{info, warn};

use crate::session::{Connection, Session, schedule_expiry, spawn_event_forwarder};
use crate::{ApiError, ApiResult, AppState};

pub async fn websocket(State(state): State<AppState>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> ApiResult<Response> {
    let user_id = headers
        .get("User-Id")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| ApiError::bad_request("missing User-Id header"))?
        .parse::<u64>()
        .map_err(|_| ApiError::bad_request("User-Id header is not a valid snowflake"))?;

    let client_name = headers.get("Client-Name").and_then(|value| value.to_str().ok()).unwrap_or("unknown").to_owned();
    let requested   = headers.get("Session-Id").and_then(|value| value.to_str().ok()).map(str::to_owned);

    let resumable = requested.and_then(|id| {
        let sessions = state.sessions.lock();
        let session  = sessions.get(&id)?;
        (session.resuming().0 && !session.is_connected() && session.user_id == user_id).then(|| Arc::clone(session))
    });

    if resumable.is_none() && state.draining.load(Ordering::Relaxed) {
        return Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "node is draining"));
    }

    let resumed = resumable.is_some();

    let session = match resumable {
        Some(session) => session,
        None => {
            let id                  = Alphanumeric.sample_string(&mut rand::rng(), 16).to_lowercase();
            let (session, receiver) = Session::new(id.clone(), user_id, client_name.clone());
            spawn_event_forwarder(Arc::clone(&session), receiver);
            state.sessions.lock().insert(id, Arc::clone(&session));
            session
        }
    };

    info!(session = session.id, client = client_name, resumed, "websocket connected");

    let mut response = upgrade.on_upgrade(move |socket| run(state, session, socket, resumed));
    response.headers_mut().insert("Session-Resumed", HeaderValue::from_static(if resumed { "true" } else { "false" }));
    Ok(response)
}

async fn run(state: AppState, session: Arc<Session>, socket: WebSocket, resumed: bool) {
    let (mut sink, mut stream) = socket.split();
    let (sender, mut receiver) = mpsc::unbounded_channel::<String>();
    let connection_id          = state.connection_ids.fetch_add(1, Ordering::Relaxed);

    let ready = OutgoingMessage::Ready { resumed, session_id: session.id.clone() };

    if sender.send(serde_json::to_string(&ready).expect("ready serializes")).is_err() {
        return;
    }

    let backlog = session.attach(Connection { sender: sender.clone(), id: connection_id });

    for message in backlog {
        if sender.send(message).is_err() {
            return;
        }
    }

    let writer = tokio::spawn(async move {
        while let Some(message) = receiver.recv().await {
            if sink.send(Message::Text(message.into())).await.is_err() {
                return;
            }
        }
    });

    while let Some(message) = stream.next().await {
        match message {
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(Message::Text(text)) => warn!(session = session.id, message = %text, "ignoring client websocket message, commands go through REST"),
            Ok(_) => {}
        }
    }

    writer.abort();

    if !session.detach(connection_id) {
        return;
    }

    let (resuming, timeout) = session.resuming();

    if resuming {
        info!(session = session.id, timeout, "websocket closed, session can be resumed");
        schedule_expiry(state, session, timeout);
        return;
    }

    if let Some(session) = state.sessions.lock().remove(&session.id) {
        session.destroy();
    }
}

pub async fn receive(State(state): State<AppState>, Path((session_id, guild_id)): Path<(String, String)>, upgrade: WebSocketUpgrade) -> ApiResult<Response> {
    let session = state.sessions.lock().get(&session_id).cloned().ok_or_else(|| ApiError::not_found("session not found"))?;
    let guild   = guild_id.parse::<u64>().map_err(|_| ApiError::bad_request("guildId is not a valid snowflake"))?;
    let player  = session.player(guild).ok_or_else(|| ApiError::not_found("player not found"))?;

    if !state.players.settings.voice_receive {
        return Err(ApiError::bad_request("voice receive is disabled, set tlink.voiceReceive: true"));
    }

    let mut audio = player.subscribe_audio();

    Ok(upgrade
        .on_upgrade(move |socket| async move {
            let (mut sink, mut stream) = socket.split();

            loop {
                tokio::select! {
                    packet = audio.recv() => match packet {
                        Ok(packet) => {
                            let mut frame = Vec::with_capacity(18 + packet.opus.len());
                            frame.extend_from_slice(&packet.user_id.to_be_bytes());
                            frame.extend_from_slice(&packet.ssrc.to_be_bytes());
                            frame.extend_from_slice(&packet.sequence.to_be_bytes());
                            frame.extend_from_slice(&packet.timestamp.to_be_bytes());
                            frame.extend_from_slice(&packet.opus);

                            if sink.send(Message::Binary(frame.into())).await.is_err() {
                                return;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => warn!(skipped, "voice receive client is too slow"),
                        Err(broadcast::error::RecvError::Closed) => return,
                    },
                    message = stream.next() => match message {
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                        Some(Ok(_)) => {}
                    },
                }
            }
        })
        .into_response())
}
