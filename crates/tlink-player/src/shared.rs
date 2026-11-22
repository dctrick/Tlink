use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, TryRecvError};
use parking_lot::Mutex;
use tlink_protocol::{Exception, Filters, Track, TrackEndReason};
use tlink_voice::{SILENCE_FRAME, VoiceSender};
use tokio::sync::mpsc::UnboundedSender;

use crate::PlayerEvent;
use crate::scheduler::FrameCounters;

pub enum Frame {
    Audio { opus: Vec<u8>, position_ms: u64 },
    TrackStarted { track: Box<Track> },
    TrackFinished { track: Box<Track>, reason: TrackEndReason },
    TrackFailed { track: Box<Track>, exception: Exception },
    Event(Box<PlayerEvent>),
}

pub struct Feed {
    pub generation: u64,
    pub receiver:   Receiver<Frame>,
    pub track:      Option<Box<Track>>,
}

pub struct PlayerShared {
    pub guild_id:       u64,
    pub paused:         AtomicBool,
    pub volume:         AtomicU16,
    pub position_ms:    AtomicU64,
    pub generation:     AtomicU64,
    pub filters_rev:    AtomicU64,
    pub filters:        Mutex<Filters>,
    pub feed:           Mutex<Option<Feed>>,
    pub sender:         Mutex<Option<VoiceSender>>,
    pub events:         UnboundedSender<PlayerEvent>,
    pub stuck_threshold: u64,
    silence_left:       AtomicU8,
    starved_ms:         AtomicU64,
    stuck_reported:     AtomicBool,
}

pub fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("system clock is before the unix epoch").as_millis() as u64
}

impl PlayerShared {
    pub fn new(guild_id: u64, events: UnboundedSender<PlayerEvent>, stuck_threshold: u64) -> Self {
        Self {
            guild_id,
            paused:          AtomicBool::new(false),
            volume:          AtomicU16::new(100),
            position_ms:     AtomicU64::new(0),
            generation:      AtomicU64::new(0),
            filters_rev:     AtomicU64::new(0),
            filters:         Mutex::new(Filters::default()),
            feed:            Mutex::new(None),
            sender:          Mutex::new(None),
            events,
            stuck_threshold,
            silence_left:    AtomicU8::new(0),
            starved_ms:      AtomicU64::new(0),
            stuck_reported:  AtomicBool::new(false),
        }
    }

    pub fn reset_starvation(&self) {
        self.starved_ms.store(0, Ordering::Relaxed);
        self.stuck_reported.store(false, Ordering::Relaxed);
    }

    pub fn is_active(&self) -> bool {
        !self.paused.load(Ordering::Relaxed) && self.sender.lock().as_ref().is_some_and(|sender| sender.is_connected())
    }

    fn emit(&self, event: PlayerEvent) {
        let _ = self.events.send(event);
    }

    fn send_silence(&self, sender: &VoiceSender, counters: &FrameCounters) {
        let left = self.silence_left.load(Ordering::Relaxed);

        if left == 0 {
            sender.set_speaking(false);
            return;
        }

        self.silence_left.store(left - 1, Ordering::Relaxed);

        if let Err(error) = sender.send_opus(&SILENCE_FRAME) {
            tracing::debug!(guild = self.guild_id, %error, "silence frame send failed");
        }

        counters.nulled.fetch_add(1, Ordering::Relaxed);
    }

    pub fn tick(&self, counters: &FrameCounters) -> bool {
        let Some(sender) = self.sender.lock().clone() else {
            return false;
        };

        if !sender.is_connected() {
            return false;
        }

        if self.paused.load(Ordering::Relaxed) {
            self.send_silence(&sender, counters);
            return true;
        }

        let mut feed_slot = self.feed.lock();

        let Some(feed) = feed_slot.as_mut() else {
            drop(feed_slot);
            self.send_silence(&sender, counters);
            return true;
        };

        if feed.generation != self.generation.load(Ordering::Relaxed) {
            *feed_slot = None;
            return true;
        }

        loop {
            match feed.receiver.try_recv() {
                Ok(Frame::Audio { opus, position_ms }) => {
                    self.position_ms.store(position_ms, Ordering::Relaxed);
                    self.silence_left.store(5, Ordering::Relaxed);
                    self.reset_starvation();

                    match sender.send_opus(&opus) {
                        Ok(true) => {
                            counters.sent.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(false) => {}
                        Err(error) => tracing::debug!(guild = self.guild_id, %error, "frame send failed"),
                    }

                    return true;
                }
                Ok(Frame::TrackStarted { track }) => {
                    feed.track = Some(track.clone());
                    self.position_ms.store(track.info.position, Ordering::Relaxed);
                    self.emit(PlayerEvent::TrackStart { track: *track });
                }
                Ok(Frame::TrackFinished { track, reason }) => {
                    if feed.track.as_ref().is_some_and(|current| current.encoded == track.encoded) {
                        feed.track = None;
                    }

                    self.emit(PlayerEvent::TrackEnd { track: *track, reason });
                }
                Ok(Frame::TrackFailed { track, exception }) => {
                    self.emit(PlayerEvent::TrackException { track: (*track).clone(), exception });

                    if feed.track.as_ref().is_some_and(|current| current.encoded == track.encoded) {
                        feed.track = None;
                    }

                    self.emit(PlayerEvent::TrackEnd { track: *track, reason: TrackEndReason::LoadFailed });
                }
                Ok(Frame::Event(event)) => self.emit(*event),
                Err(TryRecvError::Empty) => {
                    if let Some(track) = &feed.track {
                        let starved = self.starved_ms.fetch_add(20, Ordering::Relaxed) + 20;

                        if starved >= self.stuck_threshold && !self.stuck_reported.swap(true, Ordering::Relaxed) {
                            self.emit(PlayerEvent::TrackStuck { track: (**track).clone(), threshold_ms: self.stuck_threshold });
                        }
                    }

                    drop(feed_slot);
                    self.send_silence(&sender, counters);
                    return true;
                }
                Err(TryRecvError::Disconnected) => {
                    *feed_slot = None;
                    drop(feed_slot);
                    self.send_silence(&sender, counters);
                    return true;
                }
            }
        }
    }
}
