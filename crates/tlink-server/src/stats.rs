use std::fmt::Write;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use parking_lot::Mutex;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tlink_protocol::{Cpu, FrameStats, Memory, Stats};

use crate::{AppState, Session};

pub struct StatsCollector {
    system:     Mutex<System>,
    pid:        Pid,
    last_sent:  Mutex<(i64, i64)>,
}

impl StatsCollector {
    pub fn new() -> Self {
        Self {
            system:    Mutex::new(System::new().expect("system information is available")),
            pid:       sysinfo::get_current_pid().expect("current process id is available"),
            last_sent: Mutex::new((0, 0)),
        }
    }

    pub fn collect(&self, state: &AppState, with_frames: bool) -> Stats {
        let sessions: Vec<Arc<Session>> = state.sessions.lock().values().cloned().collect();
        let players: Vec<_>             = sessions.iter().flat_map(|session| session.players()).collect();
        let playing                     = players.iter().filter(|player| player.is_playing()).count() as u32;

        let mut system = self.system.lock();
        system.refresh_memory();
        system.refresh_cpu_usage();
        system.refresh_processes_specifics(ProcessesToUpdate::Some(&[self.pid]), false, ProcessRefreshKind::nothing().with_cpu().with_memory());

        let cores        = system.cpus().len().max(1) as u32;
        let process      = system.process(self.pid).expect("own process is visible to sysinfo");
        let used         = process.memory();
        let process_load = f64::from(process.cpu_usage()) / 100.0 / f64::from(cores);

        let frame_stats = with_frames.then(|| {
            let counters        = state.players.scheduler.counters();
            let sent            = counters.sent.load(Ordering::Relaxed);
            let nulled          = counters.nulled.load(Ordering::Relaxed);
            let mut last        = self.last_sent.lock();
            let (delta_sent, delta_nulled) = (sent - last.0, nulled - last.1);
            *last               = (sent, nulled);
            let divisor         = i64::from(playing.max(1));
            let sent_avg        = delta_sent / divisor;
            let nulled_avg      = delta_nulled / divisor;
            FrameStats { sent: sent_avg, nulled: nulled_avg, deficit: if playing == 0 { 0 } else { 3_000 - sent_avg - nulled_avg } }
        });

        Stats {
            players: players.len() as u32,
            playing_players: playing,
            uptime: state.started.elapsed().as_millis() as u64,
            memory: Memory {
                free:       system.available_memory(),
                used,
                allocated:  used,
                reservable: system.total_memory(),
            },
            cpu: Cpu { cores, system_load: f64::from(system.global_cpu_usage()) / 100.0, lavalink_load: process_load },
            frame_stats: frame_stats.filter(|_| playing > 0),
        }
    }
}

pub async fn metrics(State(state): State<AppState>) -> impl IntoResponse {
    let stats    = state.stats.collect(&state, false);
    let counters = state.players.scheduler.counters();
    let mut out  = String::new();

    let gauges = [
        ("tlink_players", "Players on this node", stats.players as f64),
        ("tlink_playing_players", "Players currently playing", f64::from(stats.playing_players)),
        ("tlink_uptime_seconds", "Process uptime", stats.uptime as f64 / 1000.0),
        ("tlink_memory_used_bytes", "Resident memory of the process", stats.memory.used as f64),
        ("tlink_system_load", "System cpu load from 0 to 1", stats.cpu.system_load),
        ("tlink_process_load", "Process cpu load from 0 to 1", stats.cpu.lavalink_load),
        ("tlink_sessions", "Connected client sessions", state.sessions.lock().len() as f64),
    ];

    for (name, help, value) in gauges {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}");
    }

    let _ = writeln!(out, "# HELP tlink_frames_sent_total Opus frames sent\n# TYPE tlink_frames_sent_total counter\ntlink_frames_sent_total {}", counters.sent.load(Ordering::Relaxed));
    let _ = writeln!(out, "# HELP tlink_frames_nulled_total Silence frames sent\n# TYPE tlink_frames_nulled_total counter\ntlink_frames_nulled_total {}", counters.nulled.load(Ordering::Relaxed));

    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], out)
}
