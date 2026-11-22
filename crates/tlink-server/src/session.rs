use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};
use tlink_player::{Player, PlayerEvent};
use tlink_protocol::{Event, OutgoingMessage, TrackEndReason};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::info;

use crate::AppState;

const MAX_QUEUED: usize = 4_096;

pub struct Connection {
    pub sender: mpsc::UnboundedSender<String>,
    pub id:     u64,
}

struct SessionInner {
    connection:  Option<Connection>,
    queue:       VecDeque<String>,
    resuming:    bool,
    timeout:     u64,
    expiry:      Option<JoinHandle<()>>,
}

pub struct Session {
    pub id:          String,
    pub user_id:     u64,
    pub client_name: String,
    players:         Mutex<HashMap<u64, Arc<Player>>>,
    inner:           Mutex<SessionInner>,
    events:          mpsc::UnboundedSender<(u64, PlayerEvent)>,
}

impl Session {
    pub fn new(id: String, user_id: u64, client_name: String) -> (Arc<Self>, mpsc::UnboundedReceiver<(u64, PlayerEvent)>) {
        let (events, receiver) = mpsc::unbounded_channel();

        let session = Arc::new(Self {
            id,
            user_id,
            client_name,
            players: Mutex::new(HashMap::new()),
            inner:   Mutex::new(SessionInner { connection: None, queue: VecDeque::new(), resuming: false, timeout: 60, expiry: None }),
            events,
        });

        (session, receiver)
    }

    pub fn attach(&self, connection: Connection) -> Vec<String> {
        let mut inner = self.inner.lock();

        if let Some(expiry) = inner.expiry.take() {
            expiry.abort();
        }

        inner.connection = Some(connection);
        inner.queue.drain(..).collect()
    }

    pub fn detach(&self, connection_id: u64) -> bool {
        let mut inner = self.inner.lock();

        if inner.connection.as_ref().is_some_and(|connection| connection.id == connection_id) {
            inner.connection = None;
            return true;
        }

        false
    }

    pub fn is_connected(&self) -> bool {
        self.inner.lock().connection.is_some()
    }

    pub fn resuming(&self) -> (bool, u64) {
        let inner = self.inner.lock();
        (inner.resuming, inner.timeout)
    }

    pub fn set_resuming(&self, resuming: bool, timeout: u64) {
        let mut inner = self.inner.lock();
        inner.resuming = resuming;
        inner.timeout  = timeout;
    }

    pub fn set_expiry(&self, handle: JoinHandle<()>) {
        self.inner.lock().expiry = Some(handle);
    }

    pub fn send(&self, message: String) {
        let mut inner = self.inner.lock();

        if let Some(connection) = &inner.connection
            && connection.sender.send(message.clone()).is_ok()
        {
            return;
        }

        if inner.resuming {
            if inner.queue.len() >= MAX_QUEUED {
                inner.queue.pop_front();
            }

            inner.queue.push_back(message);
        }
    }

    pub fn send_message(&self, message: &OutgoingMessage) {
        self.send(serde_json::to_string(message).expect("outgoing messages always serialize"));
    }

    pub fn player(&self, guild_id: u64) -> Option<Arc<Player>> {
        self.players.lock().get(&guild_id).cloned()
    }

    pub fn players(&self) -> Vec<Arc<Player>> {
        self.players.lock().values().cloned().collect()
    }

    pub fn player_or_create(&self, guild_id: u64, state: &AppState) -> Arc<Player> {
        let mut players = self.players.lock();

        if let Some(player) = players.get(&guild_id) {
            return Arc::clone(player);
        }

        let (forward, mut receiver) = mpsc::unbounded_channel();
        let events                  = self.events.clone();

        tokio::spawn(async move {
            while let Some(event) = receiver.recv().await {
                if events.send((guild_id, event)).is_err() {
                    return;
                }
            }
        });

        let player = Player::new(guild_id, self.user_id, Arc::clone(&state.players), forward);
        players.insert(guild_id, Arc::clone(&player));
        player
    }

    pub fn remove_player(&self, guild_id: u64) -> bool {
        let removed = self.players.lock().remove(&guild_id);

        match removed {
            Some(player) => {
                player.destroy(TrackEndReason::Stopped);
                true
            }
            None => false,
        }
    }

    pub fn destroy(&self) {
        let players: Vec<Arc<Player>> = self.players.lock().drain().map(|(_, player)| player).collect();

        for player in players {
            player.destroy(TrackEndReason::Cleanup);
        }

        info!(session = self.id, client = self.client_name, "session closed");
    }
}

pub fn spawn_event_forwarder(session: Arc<Session>, mut receiver: mpsc::UnboundedReceiver<(u64, PlayerEvent)>) {
    let weak = Arc::downgrade(&session);
    drop(session);

    tokio::spawn(async move {
        while let Some((guild_id, event)) = receiver.recv().await {
            let Some(session) = weak.upgrade() else {
                return;
            };

            session.send(render_event(guild_id, event));
        }
    });
}

fn render_event(guild_id: u64, event: PlayerEvent) -> String {
    let guild_id = guild_id.to_string();

    let event = match event {
        PlayerEvent::TrackStart { track } => Event::TrackStartEvent { guild_id, track },
        PlayerEvent::TrackEnd { track, reason } => Event::TrackEndEvent { guild_id, track, reason },
        PlayerEvent::TrackException { track, exception } => Event::TrackExceptionEvent { guild_id, track, exception },
        PlayerEvent::TrackStuck { track, threshold_ms } => Event::TrackStuckEvent { guild_id, track, threshold_ms },
        PlayerEvent::WebSocketClosed { code, reason, by_remote } => Event::WebSocketClosedEvent { guild_id, code, reason, by_remote },
        PlayerEvent::VoiceReceiveStart { user_id, ssrc } => Event::VoiceReceiveStartEvent { guild_id, user_id: user_id.to_string(), ssrc },
        PlayerEvent::VoiceReceiveEnd { user_id } => Event::VoiceReceiveEndEvent { guild_id, user_id: user_id.to_string() },
        PlayerEvent::LayerEnd { id, reason, message } => {
            return plugin_event(&guild_id, "MixerLayerEndEvent", json!({ "layerId": id, "reason": reason, "message": message }));
        }
        PlayerEvent::SegmentsLoaded { segments } => {
            return plugin_event(&guild_id, "SegmentsLoaded", json!({ "segments": segments }));
        }
        PlayerEvent::SegmentSkipped { segment } => {
            return plugin_event(&guild_id, "SegmentSkipped", json!({ "segment": segment }));
        }
        PlayerEvent::ChaptersLoaded { chapters } => {
            return plugin_event(&guild_id, "ChaptersLoaded", json!({ "chapters": chapters }));
        }
        PlayerEvent::ChapterStarted { chapter } => {
            return plugin_event(&guild_id, "ChapterStarted", json!({ "chapter": chapter }));
        }
    };

    serde_json::to_string(&OutgoingMessage::Event(Box::new(event))).expect("events always serialize")
}

fn plugin_event(guild_id: &str, kind: &str, fields: Value) -> String {
    let mut message = json!({ "op": "event", "type": kind, "guildId": guild_id });

    if let (Value::Object(target), Value::Object(extra)) = (&mut message, fields) {
        target.extend(extra);
    }

    message.to_string()
}

pub fn schedule_expiry(state: AppState, session: Arc<Session>, timeout: u64) {
    let id     = session.id.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(timeout)).await;

        if let Some(session) = state.sessions.lock().remove(&id) {
            session.destroy();
        }
    });

    session.set_expiry(handle);
}
