use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU16;

use davey::{DaveSession, MediaType, ProposalsOperationType};
use serde_json::{Value, json};
use tracing::{debug, warn};

use crate::error::VoiceError;

pub const OP_PREPARE_TRANSITION: u8        = 21;
pub const OP_EXECUTE_TRANSITION: u8        = 22;
pub const OP_TRANSITION_READY: u8          = 23;
pub const OP_PREPARE_EPOCH: u8             = 24;
pub const OP_EXTERNAL_SENDER: u8           = 25;
pub const OP_KEY_PACKAGE: u8               = 26;
pub const OP_PROPOSALS: u8                 = 27;
pub const OP_COMMIT_WELCOME: u8            = 28;
pub const OP_ANNOUNCE_COMMIT: u8           = 29;
pub const OP_WELCOME: u8                   = 30;
pub const OP_INVALID_COMMIT_WELCOME: u8    = 31;

pub enum Outgoing {
    Json(Value),
    Binary(Vec<u8>),
}

pub struct Dave {
    user_id:          u64,
    channel_id:       u64,
    session:          Option<DaveSession>,
    protocol_version: u16,
    pending:          HashMap<u16, u16>,
    recognized:       HashSet<u64>,
}

impl Dave {
    pub fn new(user_id: u64, channel_id: u64) -> Self {
        let mut recognized = HashSet::new();
        recognized.insert(user_id);

        Self {
            user_id,
            channel_id,
            session: None,
            protocol_version: 0,
            pending: HashMap::new(),
            recognized,
        }
    }

    pub fn max_protocol_version() -> u16 {
        davey::DAVE_PROTOCOL_VERSION
    }

    pub fn protocol_version(&self) -> u16 {
        self.protocol_version
    }

    pub fn add_users(&mut self, users: impl IntoIterator<Item = u64>) {
        self.recognized.extend(users);
    }

    pub fn remove_user(&mut self, user: u64) {
        self.recognized.remove(&user);
    }

    pub fn on_session_description(&mut self, protocol_version: u16) -> Result<Vec<Outgoing>, VoiceError> {
        self.protocol_version = protocol_version;

        if protocol_version == 0 {
            return Ok(Vec::new());
        }

        self.reinit(protocol_version)
    }

    pub fn on_prepare_epoch(&mut self, epoch: u64, protocol_version: u16) -> Result<Vec<Outgoing>, VoiceError> {
        if epoch != 1 {
            return Ok(Vec::new());
        }

        self.reinit(protocol_version)
    }

    pub fn on_prepare_transition(&mut self, transition_id: u16, protocol_version: u16) -> Result<Vec<Outgoing>, VoiceError> {
        if let Some(session) = self.session.as_mut() {
            session.prepare_transition(transition_id, protocol_version).map_err(dave_error)?;
        }

        if transition_id == 0 {
            self.protocol_version = protocol_version;
            return Ok(Vec::new());
        }

        self.pending.insert(transition_id, protocol_version);
        Ok(vec![transition_ready(transition_id)])
    }

    pub fn on_execute_transition(&mut self, transition_id: u16) -> Result<(), VoiceError> {
        if let Some(session) = self.session.as_mut() {
            session.execute_transition(transition_id).map_err(dave_error)?;
        }

        if let Some(protocol_version) = self.pending.remove(&transition_id) {
            self.protocol_version = protocol_version;
        }

        Ok(())
    }

    pub fn on_binary(&mut self, opcode: u8, payload: &[u8]) -> Result<Vec<Outgoing>, VoiceError> {
        match opcode {
            OP_EXTERNAL_SENDER => {
                self.session_mut()?.set_external_sender(payload).map_err(dave_error)?;
                Ok(Vec::new())
            }
            OP_PROPOSALS => self.on_proposals(payload),
            OP_ANNOUNCE_COMMIT => self.on_commit_or_welcome(payload, true),
            OP_WELCOME => self.on_commit_or_welcome(payload, false),
            other => {
                debug!(opcode = other, "ignoring unknown dave binary opcode");
                Ok(Vec::new())
            }
        }
    }

    pub fn encrypt_opus<'a>(&mut self, frame: &'a [u8]) -> Cow<'a, [u8]> {
        if self.protocol_version == 0 {
            return Cow::Borrowed(frame);
        }

        let Some(session) = self.session.as_mut() else {
            return Cow::Borrowed(frame);
        };

        match session.encrypt_opus(frame) {
            Ok(encrypted) => encrypted,
            Err(_) => Cow::Borrowed(frame),
        }
    }

    pub fn decrypt(&mut self, user_id: u64, packet: &[u8]) -> Option<Vec<u8>> {
        if self.protocol_version == 0 {
            return Some(packet.to_vec());
        }

        let session = self.session.as_mut()?;
        session.decrypt(user_id, MediaType::AUDIO, packet).ok()
    }

    fn session_mut(&mut self) -> Result<&mut DaveSession, VoiceError> {
        self.session.as_mut().ok_or_else(|| VoiceError::Dave("no active dave session".into()))
    }

    fn reinit(&mut self, protocol_version: u16) -> Result<Vec<Outgoing>, VoiceError> {
        let version = NonZeroU16::new(protocol_version).ok_or_else(|| VoiceError::Dave("protocol version 0".into()))?;

        match self.session.as_mut() {
            Some(session) => session.reinit(version, self.user_id, self.channel_id, None).map_err(dave_error)?,
            None => self.session = Some(DaveSession::new(version, self.user_id, self.channel_id, None).map_err(dave_error)?),
        }

        let key_package = self.session_mut()?.create_key_package().map_err(dave_error)?;
        Ok(vec![binary(OP_KEY_PACKAGE, &key_package)])
    }

    fn on_proposals(&mut self, payload: &[u8]) -> Result<Vec<Outgoing>, VoiceError> {
        let (&operation, proposals) = payload.split_first().ok_or_else(|| VoiceError::Dave("empty proposals".into()))?;

        let operation = match operation {
            0 => ProposalsOperationType::APPEND,
            1 => ProposalsOperationType::REVOKE,
            other => return Err(VoiceError::Dave(format!("unknown proposals operation {other}"))),
        };

        let expected: Vec<u64> = self.recognized.iter().copied().collect();
        let result             = self.session_mut()?.process_proposals(operation, proposals, Some(&expected)).map_err(dave_error)?;

        let Some(commit_welcome) = result else {
            return Ok(Vec::new());
        };

        let mut body = commit_welcome.commit;

        if let Some(welcome) = commit_welcome.welcome {
            body.extend_from_slice(&welcome);
        }

        Ok(vec![binary(OP_COMMIT_WELCOME, &body)])
    }

    fn on_commit_or_welcome(&mut self, payload: &[u8], is_commit: bool) -> Result<Vec<Outgoing>, VoiceError> {
        if payload.len() < 2 {
            return Err(VoiceError::Dave("short commit or welcome".into()));
        }

        let transition_id    = u16::from_be_bytes([payload[0], payload[1]]);
        let body             = &payload[2..];
        let expected: Vec<u64> = self.recognized.iter().copied().collect();
        let session          = self.session_mut()?;

        let processed = if is_commit {
            session.process_commit(body).map(|_| ()).map_err(dave_error)
        } else {
            session.process_welcome(body, Some(&expected)).map_err(dave_error)
        };

        if let Err(error) = processed {
            warn!(%error, transition_id, "invalid dave commit or welcome, recovering");
            let mut outgoing = vec![Outgoing::Json(json!({ "op": OP_INVALID_COMMIT_WELCOME, "d": { "transition_id": transition_id } }))];
            outgoing.extend(self.reinit(self.protocol_version.max(1))?);
            return Ok(outgoing);
        }

        let protocol_version = self.protocol_version.max(1);
        self.on_prepare_transition(transition_id, protocol_version)
    }
}

fn transition_ready(transition_id: u16) -> Outgoing {
    Outgoing::Json(json!({ "op": OP_TRANSITION_READY, "d": { "transition_id": transition_id } }))
}

fn binary(opcode: u8, payload: &[u8]) -> Outgoing {
    let mut message = Vec::with_capacity(payload.len() + 1);
    message.push(opcode);
    message.extend_from_slice(payload);
    Outgoing::Binary(message)
}

fn dave_error(error: impl std::fmt::Display) -> VoiceError {
    VoiceError::Dave(error.to_string())
}
