use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::Duration;

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{AeadInOut, KeyInit};
use chacha20poly1305::XChaCha20Poly1305;

use crate::error::VoiceError;

pub const MODE_AES256_GCM: &str = "aead_aes256_gcm_rtpsize";
pub const MODE_XCHACHA20: &str  = "aead_xchacha20_poly1305_rtpsize";

const RTP_HEADER_LEN: usize = 12;
const TAG_LEN: usize        = 16;
const NONCE_SUFFIX: usize   = 4;
const OPUS_PAYLOAD: u8      = 0x78;
const FRAME_SAMPLES: u32    = 960;

pub fn choose_mode(offered: &[String]) -> Result<&'static str, VoiceError> {
    for preferred in [MODE_AES256_GCM, MODE_XCHACHA20] {
        if offered.iter().any(|mode| mode == preferred) {
            return Ok(preferred);
        }
    }

    Err(VoiceError::NoSupportedMode(offered.to_vec()))
}

pub enum Cipher {
    Aes(Box<Aes256Gcm>),
    XChaCha(Box<XChaCha20Poly1305>),
}

impl Cipher {
    pub fn new(mode: &str, key: &[u8]) -> Result<Self, VoiceError> {
        match mode {
            MODE_AES256_GCM => Ok(Self::Aes(Box::new(
                Aes256Gcm::new_from_slice(key).map_err(|_| VoiceError::InvalidKey)?,
            ))),
            MODE_XCHACHA20 => Ok(Self::XChaCha(Box::new(
                XChaCha20Poly1305::new_from_slice(key).map_err(|_| VoiceError::InvalidKey)?,
            ))),
            other => Err(VoiceError::NoSupportedMode(vec![other.to_owned()])),
        }
    }

    fn seal(&self, counter: u32, aad: &[u8], payload: &mut [u8]) -> Result<[u8; TAG_LEN], VoiceError> {
        match self {
            Self::Aes(cipher) => {
                let mut nonce = [0u8; 12];
                nonce[..4].copy_from_slice(&counter.to_be_bytes());
                let tag = cipher
                    .encrypt_inout_detached(&nonce.into(), aad, payload.into())
                    .map_err(|_| VoiceError::Encrypt)?;
                Ok(tag.into())
            }
            Self::XChaCha(cipher) => {
                let mut nonce = [0u8; 24];
                nonce[..4].copy_from_slice(&counter.to_be_bytes());
                let tag = cipher
                    .encrypt_inout_detached(&nonce.into(), aad, payload.into())
                    .map_err(|_| VoiceError::Encrypt)?;
                Ok(tag.into())
            }
        }
    }

    fn open(&self, nonce_suffix: [u8; 4], aad: &[u8], payload: &mut [u8], tag: [u8; TAG_LEN]) -> Result<(), VoiceError> {
        match self {
            Self::Aes(cipher) => {
                let mut nonce = [0u8; 12];
                nonce[..4].copy_from_slice(&nonce_suffix);
                cipher
                    .decrypt_inout_detached(&nonce.into(), aad, payload.into(), &tag.into())
                    .map_err(|_| VoiceError::Decrypt)
            }
            Self::XChaCha(cipher) => {
                let mut nonce = [0u8; 24];
                nonce[..4].copy_from_slice(&nonce_suffix);
                cipher
                    .decrypt_inout_detached(&nonce.into(), aad, payload.into(), &tag.into())
                    .map_err(|_| VoiceError::Decrypt)
            }
        }
    }
}

pub struct Transport {
    socket:    UdpSocket,
    ssrc:      u32,
    cipher:    Cipher,
    counter:   u32,
    sequence:  u16,
    timestamp: u32,
    packet:    Vec<u8>,
}

impl Transport {
    pub fn new(socket: UdpSocket, ssrc: u32, cipher: Cipher) -> Self {
        Self {
            socket,
            ssrc,
            cipher,
            counter:   rand::random(),
            sequence:  rand::random(),
            timestamp: rand::random(),
            packet:    Vec::with_capacity(1500),
        }
    }

    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    pub fn send_opus(&mut self, opus: &[u8]) -> Result<(), VoiceError> {
        self.sequence  = self.sequence.wrapping_add(1);
        self.timestamp = self.timestamp.wrapping_add(FRAME_SAMPLES);
        self.counter   = self.counter.wrapping_add(1);

        self.packet.clear();
        self.packet.extend_from_slice(&[0x80, OPUS_PAYLOAD]);
        self.packet.extend_from_slice(&self.sequence.to_be_bytes());
        self.packet.extend_from_slice(&self.timestamp.to_be_bytes());
        self.packet.extend_from_slice(&self.ssrc.to_be_bytes());
        self.packet.extend_from_slice(opus);

        let (header, payload) = self.packet.split_at_mut(RTP_HEADER_LEN);
        let tag               = self.cipher.seal(self.counter, header, payload)?;
        self.packet.extend_from_slice(&tag);
        self.packet.extend_from_slice(&self.counter.to_be_bytes());

        match self.socket.send(&self.packet) {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(error) => Err(VoiceError::Io(error)),
        }
    }

    pub fn recv(&self, buffer: &mut [u8]) -> io::Result<usize> {
        self.socket.recv(buffer)
    }

    pub fn advance_silent_frame(&mut self) {
        self.timestamp = self.timestamp.wrapping_add(FRAME_SAMPLES);
    }

    pub fn open_packet(&self, packet: &mut [u8]) -> Result<Option<ReceivedPacket>, VoiceError> {
        if packet.len() < RTP_HEADER_LEN + TAG_LEN + NONCE_SUFFIX || packet[0] >> 6 != 2 {
            return Ok(None);
        }

        let payload_type = packet[1] & 0x7F;

        if payload_type != OPUS_PAYLOAD {
            return Ok(None);
        }

        let has_extension = packet[0] & 0x10 != 0;
        let csrc_count    = (packet[0] & 0x0F) as usize;
        let sequence      = u16::from_be_bytes([packet[2], packet[3]]);
        let timestamp     = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let ssrc          = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
        let mut aad_len   = RTP_HEADER_LEN + csrc_count * 4;
        let mut ext_words = 0usize;

        if has_extension {
            if packet.len() < aad_len + 4 {
                return Ok(None);
            }

            ext_words = u16::from_be_bytes([packet[aad_len + 2], packet[aad_len + 3]]) as usize;
            aad_len  += 4;
        }

        let total = packet.len();

        if total < aad_len + TAG_LEN + NONCE_SUFFIX {
            return Ok(None);
        }

        let nonce: [u8; 4]          = packet[total - NONCE_SUFFIX..].try_into().map_err(|_| VoiceError::Decrypt)?;
        let tag_start               = total - NONCE_SUFFIX - TAG_LEN;
        let tag: [u8; TAG_LEN]      = packet[tag_start..total - NONCE_SUFFIX].try_into().map_err(|_| VoiceError::Decrypt)?;
        let (aad, rest)             = packet.split_at_mut(aad_len);
        let ciphertext              = &mut rest[..tag_start - aad_len];
        self.cipher.open(nonce, aad, ciphertext, tag)?;

        let body_start = ext_words * 4;

        if body_start > ciphertext.len() {
            return Ok(None);
        }

        Ok(Some(ReceivedPacket {
            ssrc,
            sequence,
            timestamp,
            opus: ciphertext[body_start..].to_vec(),
        }))
    }
}

pub struct ReceivedPacket {
    pub ssrc:      u32,
    pub sequence:  u16,
    pub timestamp: u32,
    pub opus:      Vec<u8>,
}

pub fn discover_ip(socket: &UdpSocket, ssrc: u32) -> Result<(IpAddr, u16), VoiceError> {
    let mut request = [0u8; 74];
    request[0..2].copy_from_slice(&1u16.to_be_bytes());
    request[2..4].copy_from_slice(&70u16.to_be_bytes());
    request[4..8].copy_from_slice(&ssrc.to_be_bytes());

    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut response = [0u8; 74];

    for _ in 0..5 {
        socket.send(&request)?;

        match socket.recv(&mut response) {
            Ok(74) if u16::from_be_bytes([response[0], response[1]]) == 2 => {
                let address_end = response[8..72].iter().position(|byte| *byte == 0).ok_or(VoiceError::IpDiscovery)?;
                let address     = std::str::from_utf8(&response[8..8 + address_end]).map_err(|_| VoiceError::IpDiscovery)?;
                let port        = u16::from_be_bytes([response[72], response[73]]);
                return Ok((address.parse().map_err(|_| VoiceError::IpDiscovery)?, port));
            }
            Ok(_) => continue,
            Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
            Err(error) => return Err(VoiceError::Io(error)),
        }
    }

    Err(VoiceError::IpDiscovery)
}

pub fn bind_udp(remote: SocketAddr) -> Result<UdpSocket, VoiceError> {
    let local  = if remote.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let socket = UdpSocket::bind(local)?;
    socket.connect(remote)?;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_then_open_round_trips_for_both_modes() {
        for mode in [MODE_AES256_GCM, MODE_XCHACHA20] {
            let key       = [7u8; 32];
            let local     = UdpSocket::bind("127.0.0.1:0").unwrap();
            let peer      = UdpSocket::bind("127.0.0.1:0").unwrap();
            local.connect(peer.local_addr().unwrap()).unwrap();
            let mut sender = Transport::new(local, 42, Cipher::new(mode, &key).unwrap());
            sender.send_opus(&[1, 2, 3, 4, 5]).unwrap();

            let mut buffer = [0u8; 1500];
            let length     = peer.recv(&mut buffer).unwrap();
            let receiver   = Transport::new(UdpSocket::bind("127.0.0.1:0").unwrap(), 1, Cipher::new(mode, &key).unwrap());
            let packet     = receiver.open_packet(&mut buffer[..length]).unwrap().unwrap();
            assert_eq!(packet.ssrc, 42);
            assert_eq!(packet.opus, vec![1, 2, 3, 4, 5]);
        }
    }

    #[test]
    fn prefers_aes_when_offered() {
        let offered = vec![MODE_XCHACHA20.to_owned(), MODE_AES256_GCM.to_owned()];
        assert_eq!(choose_mode(&offered).unwrap(), MODE_AES256_GCM);
    }
}
