mod scheduler;
mod shared;
mod worker;

use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use crossbeam_channel::{Sender, bounded, unbounded};
use parking_lot::Mutex;
use tlink_audio::{EncoderSettings, ResamplingQuality};
use tlink_protocol::{Exception, Filters, PlayerState, Track, TrackEndReason, VoiceState};
use tlink_sources::Sources;
use tlink_sources::sponsorblock::{Chapter, Segment};
use tlink_voice::{VoiceConnection, VoiceEvent, VoiceServerInfo};
use tokio::runtime::Handle;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

pub use scheduler::{FrameCounters, Scheduler};
pub use worker::TrackJob;

use shared::{Feed, PlayerShared, now_millis};
use worker::Control;

#[derive(Debug, Clone)]
pub enum PlayerEvent {
    TrackStart { track: Track },
    TrackEnd { track: Track, reason: TrackEndReason },
    TrackException { track: Track, exception: Exception },
    TrackStuck { track: Track, threshold_ms: u64 },
    WebSocketClosed { code: u16, reason: String, by_remote: bool },
    LayerEnd { id: String, reason: TrackEndReason, message: Option<String> },
    VoiceReceiveStart { user_id: u64, ssrc: u32 },
    VoiceReceiveEnd { user_id: u64 },
    SegmentsLoaded { segments: Vec<Segment> },
    SegmentSkipped { segment: Segment },
    ChaptersLoaded { chapters: Vec<Chapter> },
    ChapterStarted { chapter: Chapter },
}

#[derive(Debug, Clone)]
pub struct ReceivedAudio {
    pub user_id:   u64,
    pub ssrc:      u32,
    pub sequence:  u16,
    pub timestamp: u32,
    pub opus:      Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct PlayerSettings {
    pub encoder:            EncoderSettings,
    pub resampling:         ResamplingQuality,
    pub frame_buffer:       usize,
    pub stuck_threshold_ms: u64,
    pub use_seek_ghosting:  bool,
    pub voice_receive:      bool,
}

pub struct PlayerContext {
    pub sources:   Arc<Sources>,
    pub scheduler: Scheduler,
    pub runtime:   Handle,
    pub settings:  PlayerSettings,
}

struct Voice {
    connection: VoiceConnection,
    state:      VoiceState,
    task:       JoinHandle<()>,
}

struct Inner {
    control:    Option<Sender<Control>>,
    voice:      Option<Voice>,
    voice_info: VoiceState,
    segments:   Vec<Segment>,
    categories: Vec<String>,
}

pub struct Player {
    pub guild_id: u64,
    user_id:      u64,
    context:      Arc<PlayerContext>,
    shared:       Arc<PlayerShared>,
    inner:        Mutex<Inner>,
    receive:      OnceLock<broadcast::Sender<ReceivedAudio>>,
}

pub struct PlayerSnapshot {
    pub track:   Option<Track>,
    pub volume:  u16,
    pub paused:  bool,
    pub state:   PlayerState,
    pub voice:   VoiceState,
    pub filters: Filters,
}

impl Player {
    pub fn new(guild_id: u64, user_id: u64, context: Arc<PlayerContext>, events: mpsc::UnboundedSender<PlayerEvent>) -> Arc<Self> {
        let shared = Arc::new(PlayerShared::new(guild_id, events, context.settings.stuck_threshold_ms));
        context.scheduler.register(&shared);

        Arc::new(Self {
            guild_id,
            user_id,
            context,
            shared,
            inner:   Mutex::new(Inner { control: None, voice: None, voice_info: VoiceState::default(), segments: Vec::new(), categories: Vec::new() }),
            receive: OnceLock::new(),
        })
    }

    pub fn subscribe_audio(&self) -> broadcast::Receiver<ReceivedAudio> {
        self.receive.get_or_init(|| broadcast::channel(512).0).subscribe()
    }

    fn emit(&self, event: PlayerEvent) {
        let _ = self.shared.events.send(event);
    }

    pub fn current_track(&self) -> Option<Track> {
        self.shared.feed.lock().as_ref().and_then(|feed| feed.track.as_deref().cloned())
    }

    pub fn play(&self, job: TrackJob) {
        let replaced = self.take_feed();

        if let Some(track) = replaced {
            self.emit(PlayerEvent::TrackEnd { track, reason: TrackEndReason::Replaced });
        }

        let generation          = self.shared.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let (output, receiver)  = bounded(self.context.settings.frame_buffer.max(2));
        let (control, commands) = unbounded();
        let mut track           = job.track.clone();
        track.info.position     = job.start_ms;

        self.shared.position_ms.store(job.start_ms, Ordering::Relaxed);
        self.shared.reset_starvation();
        *self.shared.feed.lock()  = Some(Feed { generation, receiver: receiver.clone(), track: Some(Box::new(track.clone())) });
        self.inner.lock().control = Some(control);
        self.inner.lock().segments.clear();
        self.emit(PlayerEvent::TrackStart { track });
        self.load_segments(&job);

        worker::spawn(Arc::clone(&self.context), Arc::clone(&self.shared), generation, Some(job), output, receiver, commands);
    }

    fn take_feed(&self) -> Option<Track> {
        self.shared.generation.fetch_add(1, Ordering::Relaxed);
        self.inner.lock().control = None;
        self.shared.feed.lock().take().and_then(|feed| feed.track.map(|track| *track))
    }

    pub fn stop(&self, reason: TrackEndReason) {
        if let Some(track) = self.take_feed() {
            self.emit(PlayerEvent::TrackEnd { track, reason });
        }
    }

    pub fn set_user_data(&self, user_data: tlink_protocol::JsonObject) {
        if let Some(track) = self.shared.feed.lock().as_mut().and_then(|feed| feed.track.as_mut()) {
            track.user_data = user_data;
        }
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Relaxed);
    }

    pub fn set_volume(&self, volume: u16) {
        self.shared.volume.store(volume.min(1_000), Ordering::Relaxed);
    }

    pub fn set_filters(&self, filters: Filters) {
        *self.shared.filters.lock() = filters;
        self.shared.filters_rev.fetch_add(1, Ordering::Relaxed);
    }

    fn send_control(&self, control: Control) -> bool {
        match &self.inner.lock().control {
            Some(sender) => sender.send(control).is_ok(),
            None => false,
        }
    }

    pub fn seek(&self, position_ms: u64) {
        if self.send_control(Control::Seek(position_ms)) {
            self.shared.position_ms.store(position_ms, Ordering::Relaxed);
        }
    }

    pub fn set_end_time(&self, end_ms: Option<u64>) {
        self.send_control(Control::SetEnd(end_ms));
    }

    pub fn set_next(&self, next: Option<TrackJob>, crossfade_ms: u32) -> bool {
        self.send_control(Control::SetNext(next.map(|job| (job, crossfade_ms))))
    }

    pub fn add_layer(&self, id: String, job: TrackJob, volume: f32) {
        if self.send_control(Control::AddLayer { id: id.clone(), job: clone_job(&job), volume }) {
            return;
        }

        let generation          = self.shared.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let (output, receiver)  = bounded(self.context.settings.frame_buffer.max(2));
        let (control, commands) = unbounded();

        if control.send(Control::AddLayer { id, job, volume }).is_err() {
            return;
        }

        *self.shared.feed.lock()  = Some(Feed { generation, receiver: receiver.clone(), track: None });
        self.inner.lock().control = Some(control);
        worker::spawn(Arc::clone(&self.context), Arc::clone(&self.shared), generation, None, output, receiver, commands);
    }

    pub fn remove_layer(&self, id: String) -> bool {
        self.send_control(Control::RemoveLayer(id))
    }

    pub fn set_sponsorblock_categories(&self, categories: Vec<String>) {
        self.inner.lock().categories = categories;
    }

    pub fn sponsorblock_categories(&self) -> Vec<String> {
        self.inner.lock().categories.clone()
    }

    fn load_segments(&self, job: &TrackJob) {
        let categories = self.inner.lock().categories.clone();

        if categories.is_empty() || job.decoded.info.source_name != "youtube" {
            return;
        }

        let sources    = Arc::clone(&self.context.sources);
        let video      = job.decoded.info.identifier.clone();
        let length_ms  = job.decoded.info.length;
        let shared     = Arc::clone(&self.shared);
        let generation = self.shared.generation.load(Ordering::Relaxed);
        let control    = self.inner.lock().control.clone();

        self.context.runtime.spawn(async move {
            let segments = match tlink_sources::sponsorblock::segments(&sources, &video, &categories).await {
                Ok(segments) => segments,
                Err(error) => {
                    tracing::debug!(%error, video, "sponsorblock lookup failed");
                    Vec::new()
                }
            };

            let chapters = match tlink_sources::sponsorblock::chapters(&sources, &video, length_ms).await {
                Ok(chapters) => chapters,
                Err(error) => {
                    tracing::debug!(%error, video, "youtube chapters lookup failed");
                    Vec::new()
                }
            };

            if (segments.is_empty() && chapters.is_empty()) || shared.generation.load(Ordering::Relaxed) != generation {
                return;
            }

            if !segments.is_empty() {
                let _ = shared.events.send(PlayerEvent::SegmentsLoaded { segments: segments.clone() });
            }

            if !chapters.is_empty() {
                let _ = shared.events.send(PlayerEvent::ChaptersLoaded { chapters: chapters.clone() });
            }

            let mut pending         = segments;
            let mut current_chapter = None;

            while (!pending.is_empty() || !chapters.is_empty()) && shared.generation.load(Ordering::Relaxed) == generation {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                let position = shared.position_ms.load(Ordering::Relaxed);

                if let Some(control) = &control
                    && let Some(index) = pending.iter().position(|segment| position >= segment.start && position < segment.end)
                {
                    let segment = pending.remove(index);

                    if control.send(Control::Seek(segment.end)).is_err() {
                        return;
                    }

                    shared.position_ms.store(segment.end, Ordering::Relaxed);
                    let _ = shared.events.send(PlayerEvent::SegmentSkipped { segment });
                }

                pending.retain(|segment| segment.end > position);

                if let Some(index) = chapters.iter().position(|chapter| position >= chapter.start && position < chapter.end)
                    && current_chapter != Some(index)
                {
                    current_chapter = Some(index);
                    let _           = shared.events.send(PlayerEvent::ChapterStarted { chapter: chapters[index].clone() });
                }
            }
        });
    }

    pub fn connect(self: &Arc<Self>, state: VoiceState) -> Result<(), String> {
        let channel_id = state
            .channel_id
            .as_deref()
            .ok_or_else(|| "voice.channelId is required to connect".to_owned())?
            .parse::<u64>()
            .map_err(|_| "voice.channelId is not a valid snowflake".to_owned())?;

        let mut inner = self.inner.lock();

        if let Some(voice) = &inner.voice
            && voice.state == state
            && voice.connection.is_connected()
        {
            return Ok(());
        }

        if let Some(old) = inner.voice.take() {
            old.task.abort();
        }

        let info = VoiceServerInfo {
            guild_id:   self.guild_id,
            user_id:    self.user_id,
            channel_id,
            session_id: state.session_id.clone(),
            token:      state.token.clone(),
            endpoint:   state.endpoint.clone(),
        };

        let (events, mut receiver) = mpsc::unbounded_channel();
        let connection             = VoiceConnection::connect(info, self.context.settings.voice_receive, events);
        *self.shared.sender.lock() = Some(connection.sender());

        let player = Arc::downgrade(self);
        let task   = self.context.runtime.spawn(async move {
            while let Some(event) = receiver.recv().await {
                let Some(player) = player.upgrade() else {
                    return;
                };

                match event {
                    VoiceEvent::Connected => {}
                    VoiceEvent::Closed { code, reason, by_remote } => {
                        player.emit(PlayerEvent::WebSocketClosed { code, reason, by_remote });
                    }
                    VoiceEvent::Speaking { user_id, ssrc } => player.emit(PlayerEvent::VoiceReceiveStart { user_id, ssrc }),
                    VoiceEvent::UserDisconnected { user_id } => player.emit(PlayerEvent::VoiceReceiveEnd { user_id }),
                    VoiceEvent::Audio { user_id, ssrc, sequence, timestamp, opus } => {
                        if let Some(receive) = player.receive.get() {
                            let _ = receive.send(ReceivedAudio { user_id, ssrc, sequence, timestamp, opus });
                        }
                    }
                }
            }
        });

        inner.voice_info = state.clone();
        inner.voice      = Some(Voice { connection, state, task });
        Ok(())
    }

    pub fn snapshot(&self) -> PlayerSnapshot {
        let inner     = self.inner.lock();
        let position  = self.shared.position_ms.load(Ordering::Relaxed);
        let connected = inner.voice.as_ref().is_some_and(|voice| voice.connection.is_connected());
        let ping      = inner.voice.as_ref().map(|voice| voice.connection.ping()).unwrap_or(-1);

        let track = self.current_track().map(|mut track| {
            track.info.position = position.min(track.info.length);
            track
        });

        PlayerSnapshot {
            track,
            volume:  self.shared.volume.load(Ordering::Relaxed),
            paused:  self.shared.paused.load(Ordering::Relaxed),
            state:   PlayerState { time: now_millis(), position, connected, ping: if connected { ping } else { -1 } },
            voice:   inner.voice_info.clone(),
            filters: self.shared.filters.lock().clone(),
        }
    }

    pub fn is_playing(&self) -> bool {
        !self.shared.paused.load(Ordering::Relaxed) && self.current_track().is_some()
    }

    pub fn destroy(&self, reason: TrackEndReason) {
        self.stop(reason);

        if let Some(voice) = self.inner.lock().voice.take() {
            voice.connection.close();
            voice.task.abort();
        }

        *self.shared.sender.lock() = None;
    }
}

fn clone_job(job: &TrackJob) -> TrackJob {
    TrackJob { track: job.track.clone(), decoded: job.decoded.clone(), start_ms: job.start_ms, end_ms: job.end_ms }
}
