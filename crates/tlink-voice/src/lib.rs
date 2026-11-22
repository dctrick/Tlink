mod dave;
mod error;
mod gateway;
mod receive;
mod transport;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub use error::VoiceError;

use dave::Dave;
use transport::Transport;

pub const SILENCE_FRAME: [u8; 3] = [0xF8, 0xFF, 0xFE];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceServerInfo {
    pub guild_id:   u64,
    pub user_id:    u64,
    pub channel_id: u64,
    pub session_id: String,
    pub token:      String,
    pub endpoint:   String,
}

#[derive(Debug, Clone)]
pub enum VoiceEvent {
    Connected,
    Closed { code: u16, reason: String, by_remote: bool },
    Speaking { user_id: u64, ssrc: u32 },
    UserDisconnected { user_id: u64 },
    Audio { user_id: u64, ssrc: u32, sequence: u16, timestamp: u32, opus: Vec<u8> },
}

enum Control {
    Speaking(bool),
    Close,
}

struct Shared {
    transport:  Mutex<Option<Transport>>,
    dave:       Mutex<Dave>,
    ssrc_users: Mutex<HashMap<u32, u64>>,
    ping:       AtomicI64,
    connected:  AtomicBool,
    speaking:   AtomicBool,
    receive:    AtomicBool,
    generation: AtomicU64,
    control:    mpsc::UnboundedSender<Control>,
}

impl Shared {
    fn ssrc(&self) -> Option<u32> {
        self.transport.lock().as_ref().map(Transport::ssrc)
    }

    fn has_transport(&self) -> bool {
        self.transport.lock().is_some()
    }

    fn clear_transport(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.connected.store(false, Ordering::Relaxed);
        *self.transport.lock() = None;
    }
}

pub struct VoiceConnection {
    shared: Arc<Shared>,
    task:   JoinHandle<()>,
    info:   VoiceServerInfo,
}

impl VoiceConnection {
    pub fn connect(info: VoiceServerInfo, receive: bool, events: mpsc::UnboundedSender<VoiceEvent>) -> Self {
        let (control, control_rx) = mpsc::unbounded_channel();

        let shared = Arc::new(Shared {
            transport:  Mutex::new(None),
            dave:       Mutex::new(Dave::new(info.user_id, info.channel_id)),
            ssrc_users: Mutex::new(HashMap::new()),
            ping:       AtomicI64::new(-1),
            connected:  AtomicBool::new(false),
            speaking:   AtomicBool::new(false),
            receive:    AtomicBool::new(receive),
            generation: AtomicU64::new(0),
            control,
        });

        let task = tokio::spawn(gateway::run(Arc::clone(&shared), info.clone(), events, control_rx));
        Self { shared, task, info }
    }

    pub fn info(&self) -> &VoiceServerInfo {
        &self.info
    }

    pub fn sender(&self) -> VoiceSender {
        VoiceSender { shared: Arc::clone(&self.shared) }
    }

    pub fn ping(&self) -> i64 {
        self.shared.ping.load(Ordering::Relaxed)
    }

    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::Relaxed)
    }

    pub fn dave_protocol_version(&self) -> u16 {
        self.shared.dave.lock().protocol_version()
    }

    pub fn close(&self) {
        let _ = self.shared.control.send(Control::Close);
    }
}

impl Drop for VoiceConnection {
    fn drop(&mut self) {
        self.close();
        self.shared.clear_transport();
        let task = std::mem::replace(&mut self.task, tokio::spawn(async {}));

        tokio::spawn(async move {
            if tokio::time::timeout(std::time::Duration::from_secs(2), task).await.is_err() {
                tracing::debug!("voice gateway task did not stop in time");
            }
        });
    }
}

#[derive(Clone)]
pub struct VoiceSender {
    shared: Arc<Shared>,
}

impl VoiceSender {
    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::Relaxed)
    }

    pub fn send_opus(&self, frame: &[u8]) -> Result<bool, VoiceError> {
        if !self.is_connected() {
            return Ok(false);
        }

        self.set_speaking(true);
        let mut dave  = self.shared.dave.lock();
        let encrypted = dave.encrypt_opus(frame);
        let mut slot  = self.shared.transport.lock();

        let Some(transport) = slot.as_mut() else {
            return Ok(false);
        };

        transport.send_opus(&encrypted)?;
        Ok(true)
    }

    pub fn skip_frame(&self) {
        if let Some(transport) = self.shared.transport.lock().as_mut() {
            transport.advance_silent_frame();
        }
    }

    pub fn set_speaking(&self, speaking: bool) {
        if self.shared.speaking.swap(speaking, Ordering::Relaxed) != speaking {
            let _ = self.shared.control.send(Control::Speaking(speaking));
        }
    }
}
