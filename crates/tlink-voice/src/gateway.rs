use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{Instant, Interval, interval_at, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tracing::{debug, info, warn};

use crate::dave::{Dave, OP_EXECUTE_TRANSITION, OP_PREPARE_EPOCH, OP_PREPARE_TRANSITION, Outgoing};
use crate::error::VoiceError;
use crate::receive;
use crate::transport::{Cipher, Transport, bind_udp, choose_mode, discover_ip};
use crate::{Control, Shared, VoiceEvent, VoiceServerInfo};

const OP_IDENTIFY: u8             = 0;
const OP_SELECT_PROTOCOL: u8      = 1;
const OP_READY: u8                = 2;
const OP_HEARTBEAT: u8            = 3;
const OP_SESSION_DESCRIPTION: u8  = 4;
const OP_SPEAKING: u8             = 5;
const OP_HEARTBEAT_ACK: u8        = 6;
const OP_RESUME: u8               = 7;
const OP_HELLO: u8                = 8;
const OP_RESUMED: u8              = 9;
const OP_CLIENTS_CONNECT: u8      = 11;
const OP_CLIENT_DISCONNECT: u8    = 13;
const MAX_RESUME_ATTEMPTS: u32    = 5;
const SETUP_TIMEOUT: Duration     = Duration::from_secs(15);

enum Exit {
    Shutdown,
}

struct Ended {
    code:      u16,
    reason:    String,
    by_remote: bool,
    error:     Option<VoiceError>,
}

#[derive(Deserialize)]
struct Envelope {
    op:  u8,
    #[serde(default)]
    d:   Value,
    seq: Option<i64>,
}

#[derive(Deserialize)]
struct Ready {
    ssrc:  u32,
    ip:    String,
    port:  u16,
    modes: Vec<String>,
}

#[derive(Deserialize)]
struct SessionDescription {
    mode:                  String,
    secret_key:            Vec<u8>,
    #[serde(default)]
    dave_protocol_version: u16,
}

#[derive(Deserialize)]
struct ServerSpeaking {
    user_id: String,
    ssrc:    u32,
}

pub async fn run(shared: Arc<Shared>, info: VoiceServerInfo, events: mpsc::UnboundedSender<VoiceEvent>, mut control: mpsc::UnboundedReceiver<Control>) {
    let mut resume   = false;
    let mut attempts = 0;
    let mut seq_ack  = -1i64;

    loop {
        let result = session(&shared, &info, &events, &mut control, resume, &mut seq_ack).await;

        shared.ping.store(-1, Ordering::Relaxed);

        let ended = match result {
            Ok(Exit::Shutdown) => {
                shared.clear_transport();
                return;
            }
            Err(ended) => ended,
        };

        let resumable = matches!(ended.code, 1001 | 1006 | 4015) || ended.error.is_some();

        if resumable && attempts < MAX_RESUME_ATTEMPTS && shared.has_transport() {
            attempts += 1;
            resume    = true;
            warn!(guild = info.guild_id, code = ended.code, attempt = attempts, "voice gateway dropped, resuming");
            tokio::time::sleep(Duration::from_millis(500 * u64::from(attempts))).await;
            continue;
        }

        if let Some(error) = &ended.error {
            warn!(guild = info.guild_id, %error, "voice gateway failed");
        }

        shared.clear_transport();
        shared.connected.store(false, Ordering::Relaxed);
        let _ = events.send(VoiceEvent::Closed { code: ended.code, reason: ended.reason, by_remote: ended.by_remote });
        return;
    }
}

fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("system clock is before the unix epoch").as_millis() as u64
}

fn host(endpoint: &str) -> &str {
    endpoint.trim_start_matches("wss://").trim_end_matches('/')
}

async fn session(
    shared:  &Arc<Shared>,
    info:    &VoiceServerInfo,
    events:  &mpsc::UnboundedSender<VoiceEvent>,
    control: &mut mpsc::UnboundedReceiver<Control>,
    resume:  bool,
    seq_ack: &mut i64,
) -> Result<Exit, Ended> {
    let url = format!("wss://{}/?v=8", host(&info.endpoint));

    let (socket, _) = timeout(SETUP_TIMEOUT, tokio_tungstenite::connect_async(url.as_str()))
        .await
        .map_err(|_| failure(VoiceError::Timeout("websocket connect")))?
        .map_err(|error| failure(VoiceError::WebSocket(error)))?;

    let (mut sink, mut stream) = socket.split();

    let opening = if resume {
        json!({ "op": OP_RESUME, "d": {
            "server_id": info.guild_id.to_string(),
            "session_id": info.session_id,
            "token": info.token,
            "seq_ack": *seq_ack,
        }})
    } else {
        json!({ "op": OP_IDENTIFY, "d": {
            "server_id": info.guild_id.to_string(),
            "user_id": info.user_id.to_string(),
            "session_id": info.session_id,
            "token": info.token,
            "max_dave_protocol_version": Dave::max_protocol_version(),
        }})
    };

    send_json(&mut sink, &opening).await?;

    let mut heartbeat: Option<Interval>               = None;
    let mut pending_udp: Option<(std::net::UdpSocket, u32)> = None;
    let mut unacked                                   = 0u32;
    let setup_deadline                                = Instant::now() + SETUP_TIMEOUT;

    loop {
        let ready = shared.connected.load(Ordering::Relaxed);

        tokio::select! {
            message = stream.next() => {
                let message = match message {
                    Some(Ok(message)) => message,
                    Some(Err(error)) => return Err(failure(VoiceError::WebSocket(error))),
                    None => return Err(Ended { code: 1006, reason: "connection lost".into(), by_remote: true, error: None }),
                };

                match message {
                    Message::Text(text) => {
                        let envelope: Envelope = serde_json::from_str(&text).map_err(|error| failure(VoiceError::Json(error)))?;

                        if let Some(seq) = envelope.seq {
                            *seq_ack = seq;
                        }

                        let outgoing = handle_text(shared, info, events, envelope, &mut heartbeat, &mut pending_udp, &mut unacked)
                            .await
                            .map_err(failure)?;

                        for message in outgoing {
                            send_outgoing(&mut sink, message).await?;
                        }
                    }
                    Message::Binary(bytes) => {
                        if bytes.len() < 3 {
                            continue;
                        }

                        *seq_ack     = i64::from(u16::from_be_bytes([bytes[0], bytes[1]]));
                        let outgoing = shared.dave.lock().on_binary(bytes[2], &bytes[3..]);

                        match outgoing {
                            Ok(outgoing) => {
                                for message in outgoing {
                                    send_outgoing(&mut sink, message).await?;
                                }
                            }
                            Err(error) => warn!(guild = info.guild_id, %error, "dave binary message failed"),
                        }
                    }
                    Message::Close(frame) => return Err(closed(frame)),
                    _ => {}
                }
            }
            _ = tick(&mut heartbeat) => {
                if unacked >= 3 {
                    return Err(failure(VoiceError::Timeout("heartbeat")));
                }

                unacked += 1;
                send_json(&mut sink, &json!({ "op": OP_HEARTBEAT, "d": { "t": now_millis(), "seq_ack": *seq_ack } })).await?;
            }
            command = control.recv() => {
                match command {
                    Some(Control::Speaking(speaking)) => {
                        let Some(ssrc) = shared.ssrc() else {
                            continue;
                        };

                        send_json(&mut sink, &json!({ "op": OP_SPEAKING, "d": { "speaking": u8::from(speaking), "delay": 0, "ssrc": ssrc } })).await?;
                    }
                    Some(Control::Close) | None => {
                        let _ = sink.send(Message::Close(Some(CloseFrame { code: CloseCode::Normal, reason: "".into() }))).await;
                        return Ok(Exit::Shutdown);
                    }
                }
            }
            _ = tokio::time::sleep_until(setup_deadline), if !ready && !resume => {
                return Err(failure(VoiceError::Timeout("session setup")));
            }
        }
    }
}

async fn tick(heartbeat: &mut Option<Interval>) {
    match heartbeat {
        Some(interval) => {
            interval.tick().await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn handle_text(
    shared:      &Arc<Shared>,
    info:        &VoiceServerInfo,
    events:      &mpsc::UnboundedSender<VoiceEvent>,
    envelope:    Envelope,
    heartbeat:   &mut Option<Interval>,
    pending_udp: &mut Option<(std::net::UdpSocket, u32)>,
    unacked:     &mut u32,
) -> Result<Vec<Outgoing>, VoiceError> {
    match envelope.op {
        OP_HELLO => {
            let period = envelope.d["heartbeat_interval"]
                .as_f64()
                .ok_or_else(|| VoiceError::UnexpectedPayload(envelope.d.to_string()))?;
            let period = Duration::from_millis(period as u64);
            *heartbeat = Some(interval_at(Instant::now() + period, period));
            Ok(Vec::new())
        }
        OP_READY => {
            let ready: Ready = serde_json::from_value(envelope.d)?;
            let mode         = choose_mode(&ready.modes)?;
            let remote       = format!("{}:{}", ready.ip, ready.port)
                .parse()
                .map_err(|_| VoiceError::UnexpectedPayload(format!("bad voice address {}:{}", ready.ip, ready.port)))?;

            let (socket, address, port) = tokio::task::spawn_blocking(move || -> Result<_, VoiceError> {
                let socket          = bind_udp(remote)?;
                let (address, port) = discover_ip(&socket, ready.ssrc)?;
                socket.set_read_timeout(Some(Duration::from_millis(500)))?;
                Ok((socket, address, port))
            })
            .await
            .map_err(|error| VoiceError::UnexpectedPayload(error.to_string()))??;

            *pending_udp = Some((socket, ready.ssrc));
            debug!(guild = info.guild_id, %address, port, mode, "voice udp ready");

            Ok(vec![Outgoing::Json(json!({ "op": OP_SELECT_PROTOCOL, "d": {
                "protocol": "udp",
                "data": { "address": address.to_string(), "port": port, "mode": mode },
            }}))])
        }
        OP_SESSION_DESCRIPTION => {
            let description: SessionDescription = serde_json::from_value(envelope.d)?;
            let (socket, ssrc) = pending_udp.take().ok_or_else(|| VoiceError::UnexpectedPayload("session description before ready".into()))?;
            let cipher         = Cipher::new(&description.mode, &description.secret_key)?;
            let receiver       = socket.try_clone()?;
            let receive_cipher = Cipher::new(&description.mode, &description.secret_key)?;

            *shared.transport.lock() = Some(Transport::new(socket, ssrc, cipher));
            let outgoing             = shared.dave.lock().on_session_description(description.dave_protocol_version)?;
            shared.connected.store(true, Ordering::Relaxed);

            if shared.receive.load(Ordering::Relaxed) {
                receive::spawn(Arc::clone(shared), receiver, receive_cipher, events.clone());
            }

            info!(guild = info.guild_id, mode = description.mode, dave = description.dave_protocol_version, "voice connected");
            let _ = events.send(VoiceEvent::Connected);
            Ok(outgoing)
        }
        OP_HEARTBEAT_ACK => {
            *unacked = 0;

            if let Some(sent) = envelope.d["t"].as_u64() {
                shared.ping.store(now_millis().saturating_sub(sent) as i64, Ordering::Relaxed);
            }

            Ok(Vec::new())
        }
        OP_RESUMED => {
            shared.connected.store(true, Ordering::Relaxed);
            info!(guild = info.guild_id, "voice session resumed");
            Ok(Vec::new())
        }
        OP_SPEAKING => {
            let speaking: ServerSpeaking = serde_json::from_value(envelope.d)?;
            let user_id                  = parse_id(&speaking.user_id)?;
            shared.ssrc_users.lock().insert(speaking.ssrc, user_id);
            let _ = events.send(VoiceEvent::Speaking { user_id, ssrc: speaking.ssrc });
            Ok(Vec::new())
        }
        OP_CLIENTS_CONNECT => {
            let users = envelope.d["user_ids"]
                .as_array()
                .ok_or_else(|| VoiceError::UnexpectedPayload(envelope.d.to_string()))?
                .iter()
                .map(|user| user.as_str().ok_or_else(|| VoiceError::UnexpectedPayload(user.to_string())).and_then(parse_id))
                .collect::<Result<Vec<_>, _>>()?;
            shared.dave.lock().add_users(users);
            Ok(Vec::new())
        }
        OP_CLIENT_DISCONNECT => {
            let user = envelope.d["user_id"].as_str().ok_or_else(|| VoiceError::UnexpectedPayload(envelope.d.to_string()))?;
            let user = parse_id(user)?;
            shared.dave.lock().remove_user(user);
            shared.ssrc_users.lock().retain(|_, owner| *owner != user);
            let _ = events.send(VoiceEvent::UserDisconnected { user_id: user });
            Ok(Vec::new())
        }
        op if op == OP_PREPARE_TRANSITION => {
            let transition_id    = json_u16(&envelope.d, "transition_id")?;
            let protocol_version = json_u16(&envelope.d, "protocol_version")?;
            shared.dave.lock().on_prepare_transition(transition_id, protocol_version)
        }
        op if op == OP_EXECUTE_TRANSITION => {
            let transition_id = json_u16(&envelope.d, "transition_id")?;
            shared.dave.lock().on_execute_transition(transition_id)?;
            Ok(Vec::new())
        }
        op if op == OP_PREPARE_EPOCH => {
            let epoch            = envelope.d["epoch"].as_u64().ok_or_else(|| VoiceError::UnexpectedPayload(envelope.d.to_string()))?;
            let protocol_version = json_u16(&envelope.d, "protocol_version")?;
            shared.dave.lock().on_prepare_epoch(epoch, protocol_version)
        }
        _ => Ok(Vec::new()),
    }
}

fn parse_id(raw: &str) -> Result<u64, VoiceError> {
    raw.parse().map_err(|_| VoiceError::UnexpectedPayload(format!("bad snowflake {raw}")))
}

fn json_u16(value: &Value, key: &str) -> Result<u16, VoiceError> {
    value[key]
        .as_u64()
        .and_then(|number| u16::try_from(number).ok())
        .ok_or_else(|| VoiceError::UnexpectedPayload(value.to_string()))
}

fn failure(error: VoiceError) -> Ended {
    let (code, reason) = match &error {
        VoiceError::Closed { code, reason } => (*code, reason.clone()),
        other => (1006, other.to_string()),
    };

    Ended { code, reason, by_remote: false, error: Some(error) }
}

fn closed(frame: Option<CloseFrame>) -> Ended {
    match frame {
        Some(frame) => Ended { code: u16::from(frame.code), reason: frame.reason.to_string(), by_remote: true, error: None },
        None => Ended { code: 1006, reason: "closed without frame".into(), by_remote: true, error: None },
    }
}

type Sink = futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, Message>;

async fn send_json(sink: &mut Sink, value: &Value) -> Result<(), Ended> {
    sink.send(Message::Text(value.to_string().into())).await.map_err(|error| failure(VoiceError::WebSocket(error)))
}

async fn send_outgoing(sink: &mut Sink, outgoing: Outgoing) -> Result<(), Ended> {
    match outgoing {
        Outgoing::Json(value) => send_json(sink, &value).await,
        Outgoing::Binary(bytes) => sink.send(Message::Binary(bytes.into())).await.map_err(|error| failure(VoiceError::WebSocket(error))),
    }
}
