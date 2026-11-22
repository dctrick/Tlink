use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded, unbounded};
use tlink_audio::{DecodedChunk, Decoder, Encoder, FRAME_LEN, FRAME_MS, FilterChain, FrameAssembler, TimescaleStage};
use tlink_protocol::{DecodedTrack, Exception, Filters, Severity, Track, TrackEndReason};
use tracing::{debug, warn};

use crate::shared::{Frame, PlayerShared};
use crate::{PlayerContext, PlayerEvent};

pub struct TrackJob {
    pub track:    Track,
    pub decoded:  DecodedTrack,
    pub start_ms: u64,
    pub end_ms:   Option<u64>,
}

pub enum Control {
    Seek(u64),
    SetEnd(Option<u64>),
    SetNext(Option<(TrackJob, u32)>),
    AddLayer { id: String, job: TrackJob, volume: f32 },
    RemoveLayer(String),
}

struct Pipeline {
    track:       Track,
    decoded:     DecodedTrack,
    decoder:     Decoder,
    timescale:   TimescaleStage,
    assembler:   FrameAssembler,
    seekable:    bool,
    position_ms: f64,
    skip_to_ms:  Option<u64>,
    end_ms:      Option<u64>,
    recovered:   bool,
}

enum Produced {
    Pcm,
    Opus(Vec<u8>),
    Ended,
}

impl Pipeline {
    fn open(context: &PlayerContext, job: TrackJob, filters: &Filters) -> Result<Self, Exception> {
        let opened = context
            .runtime
            .block_on(context.sources.open(&job.decoded, job.start_ms))
            .map_err(|error| error.to_exception())?;

        let seekable    = opened.input.source.is_seekable() && !job.decoded.info.is_stream;
        let mut decoder = Decoder::open(opened.input).map_err(|error| Exception::new(Severity::Suspicious, error.to_string()))?;
        let mut start   = opened.starts_at_ms as f64;
        let mut skip    = None;

        if job.start_ms > opened.starts_at_ms {
            if seekable {
                start = decoder.seek(job.start_ms).map_err(|error| Exception::new(Severity::Common, error.to_string()))? as f64;
            } else if !job.decoded.info.is_stream {
                skip = Some(job.start_ms);
            }
        }

        let mut timescale = TimescaleStage::new(context.settings.resampling);
        timescale.configure(decoder.sample_rate(), filters.timescale.as_ref());

        Ok(Self {
            track:       job.track,
            decoded:     job.decoded,
            decoder,
            timescale,
            assembler:   FrameAssembler::new(),
            seekable,
            position_ms: start,
            skip_to_ms:  skip,
            end_ms:      job.end_ms,
            recovered:   false,
        })
    }

    fn position(&self) -> u64 {
        self.position_ms as u64
    }

    fn remaining_ms(&self) -> Option<u64> {
        if self.decoded.info.is_stream {
            return None;
        }

        let end = self.end_ms.unwrap_or(self.decoded.info.length);
        Some(end.saturating_sub(self.position()))
    }

    fn configure(&mut self, filters: &Filters) {
        self.timescale.configure(self.decoder.sample_rate(), filters.timescale.as_ref());
    }

    fn reset_buffers(&mut self) {
        self.timescale.reset();
        self.assembler.clear();
    }

    fn seek(&mut self, context: &PlayerContext, target: u64, filters: &Filters) -> Result<(), Exception> {
        if self.decoded.info.is_stream {
            return Ok(());
        }

        if self.seekable {
            let landed       = self.decoder.seek(target).map_err(|error| Exception::new(Severity::Common, error.to_string()))?;
            self.position_ms = landed as f64;
            self.skip_to_ms  = None;
            self.reset_buffers();
            return Ok(());
        }

        let job = TrackJob { track: self.track.clone(), decoded: self.decoded.clone(), start_ms: target, end_ms: self.end_ms };
        *self   = Pipeline::open(context, job, filters)?;
        Ok(())
    }

    fn recover(&mut self, context: &PlayerContext, filters: &Filters) -> bool {
        if self.recovered {
            return false;
        }

        self.recovered = true;
        let position   = self.position();
        let job        = TrackJob { track: self.track.clone(), decoded: self.decoded.clone(), start_ms: position, end_ms: self.end_ms };

        match Pipeline::open(context, job, filters) {
            Ok(mut reopened) => {
                reopened.recovered = true;
                *self              = reopened;
                true
            }
            Err(exception) => {
                warn!(track = self.decoded.info.identifier, message = exception.message, "stream recovery failed");
                false
            }
        }
    }

    fn produce(&mut self, passthrough: bool, frame: &mut [f32; FRAME_LEN]) -> Result<Produced, tlink_audio::AudioError> {
        self.decoder.set_passthrough(passthrough && self.assembler.available_frames() == 0 && self.skip_to_ms.is_none());

        loop {
            if self.assembler.pop(frame) {
                self.position_ms += FRAME_MS as f64 * self.timescale.speed_factor();

                if let Some(target) = self.skip_to_ms {
                    if self.position() < target {
                        continue;
                    }

                    self.skip_to_ms = None;
                }

                return Ok(Produced::Pcm);
            }

            let Some(chunk) = self.decoder.next_chunk()? else {
                if self.assembler.flush_padded(frame) {
                    self.position_ms += FRAME_MS as f64;
                    return Ok(Produced::Pcm);
                }

                return Ok(Produced::Ended);
            };

            match chunk {
                DecodedChunk::Opus { packet, position_ms } => {
                    self.position_ms = position_ms as f64 + FRAME_MS as f64;
                    return Ok(Produced::Opus(packet.to_vec()));
                }
                DecodedChunk::Pcm { samples, .. } => {
                    let buffer = self.assembler.buffer();
                    self.timescale.process(samples, buffer);
                }
            }
        }
    }
}

struct Layer {
    id:       String,
    pipeline: Pipeline,
    volume:   f32,
}

struct Fade {
    outgoing: Pipeline,
    total:    u32,
    done:     u32,
}

struct Worker {
    context:     Arc<PlayerContext>,
    shared:      Arc<PlayerShared>,
    generation:  u64,
    output:      Sender<Frame>,
    pending:     VecDeque<Frame>,
    drain:       Receiver<Frame>,
    control:     Receiver<Control>,
    main:        Option<Pipeline>,
    next:        Option<(TrackJob, u32)>,
    preloaded:   Option<Receiver<Result<Pipeline, Exception>>>,
    fade:        Option<Fade>,
    layers:      Vec<Layer>,
    chain:       FilterChain,
    filters:     Filters,
    filters_rev: u64,
    volume:      u16,
    encoder:     Option<Encoder>,
}

struct RenderPool {
    lanes: Vec<Sender<Box<Worker>>>,
    next:  AtomicUsize,
}

impl RenderPool {
    fn global() -> &'static Self {
        static POOL: OnceLock<RenderPool> = OnceLock::new();

        POOL.get_or_init(|| {
            let count = std::thread::available_parallelism().map(usize::from).unwrap_or(4).clamp(2, 8);

            let lanes = (0..count)
                .map(|index| {
                    let (sender, receiver) = unbounded();

                    std::thread::Builder::new()
                        .name(format!("tlink-render-{index}"))
                        .stack_size(256 * 1024)
                        .spawn(move || run_render_lane(receiver))
                        .expect("failed to spawn render pool thread");

                    sender
                })
                .collect();

            Self { lanes, next: AtomicUsize::new(0) }
        })
    }

    fn register(&self, worker: Box<Worker>) {
        let lane = self.next.fetch_add(1, Ordering::Relaxed) % self.lanes.len();
        let _    = self.lanes[lane].send(worker);
    }
}

fn run_render_lane(incoming: Receiver<Box<Worker>>) {
    let mut workers: Vec<Box<Worker>> = Vec::new();
    let mut frame                     = [0.0f32; FRAME_LEN];
    let mut mix                       = [0.0f32; FRAME_LEN];

    loop {
        if workers.is_empty() {
            let Ok(first) = incoming.recv() else {
                return;
            };

            workers.push(first);
        }

        while let Ok(worker) = incoming.try_recv() {
            workers.push(worker);
        }

        let mut progressed = false;

        workers.retain_mut(|worker| {
            if !worker.alive() {
                worker.shared.clear_feed_if(worker.generation);
                return false;
            }

            worker.apply_controls();

            if !worker.flush_pending(&mut progressed) {
                worker.shared.clear_feed_if(worker.generation);
                return false;
            }

            if !worker.pending.is_empty() || worker.output.is_full() {
                return true;
            }

            if worker.main.is_none() && worker.layers.is_empty() && worker.fade.is_none() {
                worker.shared.clear_feed_if(worker.generation);
                return false;
            }

            progressed = true;

            if !worker.step(&mut frame, &mut mix) {
                worker.shared.clear_feed_if(worker.generation);
                return false;
            }

            true
        });

        if !progressed && !workers.is_empty() {
            let active = workers.iter().any(|worker| worker.shared.is_active());
            let wait   = if active { Duration::from_millis(15) } else { Duration::from_millis(200) };

            match incoming.recv_timeout(wait) {
                Ok(worker) => workers.push(worker),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

pub fn spawn(context: Arc<PlayerContext>, shared: Arc<PlayerShared>, generation: u64, job: Option<TrackJob>, output: Sender<Frame>, drain: Receiver<Frame>, control: Receiver<Control>) {
    let runtime = context.runtime.clone();

    runtime.spawn_blocking(move || {
        if shared.generation.load(Ordering::Relaxed) != generation {
            return;
        }

        let filters     = shared.filters.lock().clone();
        let filters_rev = shared.filters_rev.load(Ordering::Relaxed);
        let volume      = shared.volume.load(Ordering::Relaxed);

        let main = match job {
            Some(job) => {
                let track = job.track.clone();

                match Pipeline::open(&context, job, &filters) {
                    Ok(pipeline) => Some(pipeline),
                    Err(exception) => {
                        let _ = shared.events.send(PlayerEvent::TrackException { track: track.clone(), exception });
                        let _ = shared.events.send(PlayerEvent::TrackEnd { track, reason: TrackEndReason::LoadFailed });
                        shared.clear_feed_if(generation);
                        return;
                    }
                }
            }
            None => None,
        };

        if shared.generation.load(Ordering::Relaxed) != generation {
            return;
        }

        let worker = Box::new(Worker {
            chain: FilterChain::new(&filters, volume),
            context,
            shared,
            generation,
            output,
            pending: VecDeque::new(),
            drain,
            control,
            main,
            next: None,
            preloaded: None,
            fade: None,
            layers: Vec::new(),
            filters,
            filters_rev,
            volume,
            encoder: None,
        });

        RenderPool::global().register(worker);
    });
}

impl PlayerShared {
    pub fn clear_feed_if(&self, generation: u64) {
        let mut feed = self.feed.lock();

        if feed.as_ref().is_some_and(|feed| feed.generation == generation) {
            *feed = None;
        }
    }
}

impl Worker {
    fn alive(&self) -> bool {
        self.shared.generation.load(Ordering::Relaxed) == self.generation
    }

    fn flush_pending(&mut self, progressed: &mut bool) -> bool {
        while let Some(frame) = self.pending.pop_front() {
            match self.output.try_send(frame) {
                Ok(()) => *progressed = true,
                Err(TrySendError::Full(returned)) => {
                    self.pending.push_front(returned);
                    return true;
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }

        true
    }

    fn emit(&mut self, frame: Frame) -> bool {
        if !self.alive() {
            return false;
        }

        if !self.pending.is_empty() {
            self.pending.push_back(frame);
            return true;
        }

        match self.output.try_send(frame) {
            Ok(()) => true,
            Err(TrySendError::Full(returned)) => {
                self.pending.push_back(returned);
                true
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    fn handle_control(&mut self, control: Control) {
        match control {
            Control::Seek(target) => {
                if !self.context.settings.use_seek_ghosting {
                    while self.drain.try_recv().is_ok() {}
                }

                if let Some(main) = self.main.as_mut()
                    && let Err(exception) = main.seek(&self.context, target, &self.filters)
                {
                    warn!(message = exception.message, "seek failed");
                }

                self.fade = None;
                self.shared.position_ms.store(target, Ordering::Relaxed);
            }
            Control::SetEnd(end) => {
                if let Some(main) = self.main.as_mut() {
                    main.end_ms = end;
                }
            }
            Control::SetNext(next) => {
                self.preloaded = None;
                self.next      = next;
                self.preload_next();
            }
            Control::AddLayer { id, job, volume } => match Pipeline::open(&self.context, job, &self.filters) {
                Ok(pipeline) => {
                    self.layers.retain(|layer| layer.id != id);
                    self.layers.push(Layer { id, pipeline, volume });
                }
                Err(exception) => {
                    let _ = self.shared.events.send(PlayerEvent::LayerEnd { id, reason: TrackEndReason::LoadFailed, message: exception.message });
                }
            },
            Control::RemoveLayer(id) => self.layers.retain(|layer| layer.id != id),
        }
    }

    fn apply_controls(&mut self) {
        while let Ok(control) = self.control.try_recv() {
            self.handle_control(control);
        }

        let revision = self.shared.filters_rev.load(Ordering::Relaxed);

        if revision != self.filters_rev {
            self.filters_rev = revision;
            self.filters     = self.shared.filters.lock().clone();
            self.chain       = FilterChain::new(&self.filters, self.volume);

            if let Some(main) = self.main.as_mut() {
                main.configure(&self.filters);
            }
        }

        let volume = self.shared.volume.load(Ordering::Relaxed);

        if volume != self.volume {
            self.volume = volume;
            self.chain.set_volume(volume);
        }
    }

    fn preload_next(&mut self) {
        let Some((job, _)) = self.next.as_ref() else {
            return;
        };

        let job = TrackJob { track: job.track.clone(), decoded: job.decoded.clone(), start_ms: job.start_ms, end_ms: job.end_ms };
        let (sender, receiver) = bounded(1);
        let context            = Arc::clone(&self.context);
        let filters            = self.filters.clone();
        self.preloaded         = Some(receiver);

        std::thread::Builder::new()
            .name("tlink-preload".into())
            .spawn(move || {
                let _ = sender.send(Pipeline::open(&context, job, &filters));
            })
            .expect("failed to spawn preload thread");
    }

    fn take_next(&mut self, wait: bool) -> Option<Pipeline> {
        let receiver = self.preloaded.as_ref()?;

        let result = if wait {
            match receiver.recv_timeout(std::time::Duration::from_secs(20)) {
                Ok(result) => result,
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => Err(Exception::new(Severity::Suspicious, "next track did not load in time")),
            }
        } else {
            receiver.try_recv().ok()?
        };

        self.preloaded = None;
        let (job, _)   = self.next.take()?;

        match result {
            Ok(pipeline) => Some(pipeline),
            Err(exception) => {
                let _ = self.shared.events.send(PlayerEvent::TrackException { track: job.track.clone(), exception });
                let _ = self.shared.events.send(PlayerEvent::TrackEnd { track: job.track, reason: TrackEndReason::LoadFailed });
                None
            }
        }
    }

    fn crossfade_ms(&self) -> u32 {
        self.next.as_ref().map(|(_, crossfade)| *crossfade).unwrap_or(0)
    }

    fn finish_main(&mut self, reason: TrackEndReason) -> bool {
        let Some(finished) = self.main.take() else {
            return true;
        };

        if !self.emit(Frame::TrackFinished { track: Box::new(finished.track), reason }) {
            return false;
        }

        if let Some(next) = self.take_next(true) {
            let mut track      = next.track.clone();
            track.info.position = next.position();

            if !self.emit(Frame::TrackStarted { track: Box::new(track) }) {
                return false;
            }

            self.main = Some(next);
        }

        true
    }

    fn step(&mut self, frame: &mut [f32; FRAME_LEN], mix: &mut [f32; FRAME_LEN]) -> bool {
        if self.fade.is_none()
            && let Some(main) = self.main.as_ref()
            && let crossfade = self.crossfade_ms()
            && crossfade > 0
            && main.remaining_ms().is_some_and(|remaining| remaining <= u64::from(crossfade))
            && let Some(next) = self.take_next(false)
        {
            let outgoing = self.main.take().expect("checked above");

            if !self.emit(Frame::TrackFinished { track: Box::new(outgoing.track.clone()), reason: TrackEndReason::Finished }) {
                return false;
            }

            let mut started       = next.track.clone();
            started.info.position = next.position();

            if !self.emit(Frame::TrackStarted { track: Box::new(started) }) {
                return false;
            }

            self.fade = Some(Fade { outgoing, total: (crossfade / FRAME_MS as u32).max(1), done: 0 });
            self.main = Some(next);
        }

        let passthrough = self.chain.is_transparent() && self.filters.timescale.is_none() && self.fade.is_none() && self.layers.is_empty();
        let produced    = self.produce_main(passthrough, frame);

        let position = match produced {
            MainOutput::Opus(opus, position_ms) => return self.emit(Frame::Audio { opus, position_ms }),
            MainOutput::Pcm(position) => position,
            MainOutput::Silent => {
                frame.iter_mut().for_each(|sample| *sample = 0.0);
                self.shared.position_ms.load(Ordering::Relaxed)
            }
            MainOutput::Stop => return false,
        };

        self.mix_fade(frame, mix);
        self.chain.process(frame);
        self.mix_layers(frame, mix);

        let encoder = match self.encoder.as_mut() {
            Some(encoder) => encoder,
            None => match Encoder::new(self.context.settings.encoder) {
                Ok(encoder) => self.encoder.insert(encoder),
                Err(error) => {
                    warn!(%error, "opus encoder init failed");
                    return false;
                }
            },
        };

        let opus = match encoder.encode(frame) {
            Ok(opus) => opus.to_vec(),
            Err(error) => {
                warn!(%error, "opus encode failed");
                return true;
            }
        };

        self.emit(Frame::Audio { opus, position_ms: position })
    }

    fn produce_main(&mut self, passthrough: bool, frame: &mut [f32; FRAME_LEN]) -> MainOutput {
        let Some(main) = self.main.as_mut() else {
            return MainOutput::Silent;
        };

        if let Some(end) = main.end_ms
            && main.position() >= end
        {
            return match self.finish_main(TrackEndReason::Finished) {
                true => MainOutput::Silent,
                false => MainOutput::Stop,
            };
        }

        match main.produce(passthrough, frame) {
            Ok(Produced::Opus(opus)) => MainOutput::Opus(opus, main.position()),
            Ok(Produced::Pcm) => MainOutput::Pcm(main.position()),
            Ok(Produced::Ended) => match self.finish_main(TrackEndReason::Finished) {
                true => MainOutput::Silent,
                false => MainOutput::Stop,
            },
            Err(error) => {
                debug!(%error, "decode error, attempting recovery");

                if main.recover(&self.context, &self.filters) {
                    return MainOutput::Silent;
                }

                let failed = self.main.take().expect("checked above");

                if !self.emit(Frame::TrackFailed { track: Box::new(failed.track), exception: Exception::new(Severity::Suspicious, error.to_string()) }) {
                    return MainOutput::Stop;
                }

                if let Some(next) = self.take_next(true) {
                    self.main = Some(next);
                }

                MainOutput::Silent
            }
        }
    }

    fn mix_fade(&mut self, frame: &mut [f32; FRAME_LEN], scratch: &mut [f32; FRAME_LEN]) {
        let Some(fade) = self.fade.as_mut() else {
            return;
        };

        let outgoing = match fade.outgoing.produce(false, scratch) {
            Ok(Produced::Pcm) => true,
            Ok(Produced::Opus(_) | Produced::Ended) | Err(_) => false,
        };

        let progress = fade.done as f32 / fade.total as f32;

        for (index, sample) in frame.iter_mut().enumerate() {
            let tail = if outgoing { scratch[index] * (1.0 - progress) } else { 0.0 };
            *sample  = *sample * progress + tail;
        }

        fade.done += 1;

        if fade.done >= fade.total || !outgoing {
            self.fade = None;
        }
    }

    fn mix_layers(&mut self, frame: &mut [f32; FRAME_LEN], scratch: &mut [f32; FRAME_LEN]) {
        let mut ended = Vec::new();

        for layer in &mut self.layers {
            match layer.pipeline.produce(false, scratch) {
                Ok(Produced::Pcm) => {
                    for (sample, layered) in frame.iter_mut().zip(scratch.iter()) {
                        *sample = (*sample + layered * layer.volume).clamp(-1.0, 1.0);
                    }
                }
                Ok(Produced::Opus(_) | Produced::Ended) => ended.push((layer.id.clone(), TrackEndReason::Finished, None)),
                Err(error) => ended.push((layer.id.clone(), TrackEndReason::LoadFailed, Some(error.to_string()))),
            }
        }

        for (id, reason, message) in ended {
            self.layers.retain(|layer| layer.id != id);
            let _ = self.emit(Frame::Event(Box::new(PlayerEvent::LayerEnd { id, reason, message })));
        }
    }
}

enum MainOutput {
    Opus(Vec<u8>, u64),
    Pcm(u64),
    Silent,
    Stop,
}
