use std::io;
use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::sync::mpsc;
use tracing::debug;

use crate::transport::{Cipher, Transport};
use crate::{Shared, VoiceEvent};

pub fn spawn(shared: Arc<Shared>, socket: UdpSocket, cipher: Cipher, events: mpsc::UnboundedSender<VoiceEvent>) {
    let generation = shared.generation.load(Ordering::Relaxed);

    std::thread::Builder::new()
        .name("tlink-voice-recv".into())
        .spawn(move || {
            let opener     = Transport::new(socket, 0, cipher);
            let mut buffer = [0u8; 2048];

            while shared.generation.load(Ordering::Relaxed) == generation && !events.is_closed() {
                let length = match opener.recv(&mut buffer) {
                    Ok(length) => length,
                    Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
                    Err(error) => {
                        debug!(%error, "voice receive socket closed");
                        return;
                    }
                };

                let Ok(Some(packet)) = opener.open_packet(&mut buffer[..length]) else {
                    continue;
                };

                let Some(user_id) = shared.ssrc_users.lock().get(&packet.ssrc).copied() else {
                    continue;
                };

                let Some(opus) = shared.dave.lock().decrypt(user_id, &packet.opus) else {
                    continue;
                };

                let _ = events.send(VoiceEvent::Audio {
                    user_id,
                    ssrc: packet.ssrc,
                    sequence: packet.sequence,
                    timestamp: packet.timestamp,
                    opus,
                });
            }
        })
        .expect("failed to spawn voice receive thread");
}
