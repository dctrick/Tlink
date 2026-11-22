use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use tracing::warn;

use crate::shared::PlayerShared;

const TICK: Duration        = Duration::from_millis(20);
const MAX_DRIFT: Duration   = Duration::from_millis(200);
const SPIN_WINDOW: Duration = Duration::from_micros(800);

#[derive(Default)]
pub struct FrameCounters {
    pub sent:   AtomicI64,
    pub nulled: AtomicI64,
}

pub struct Scheduler {
    lanes:    Vec<Sender<Weak<PlayerShared>>>,
    next:     AtomicUsize,
    counters: Arc<FrameCounters>,
}

impl Scheduler {
    pub fn new(threads: usize) -> Self {
        let counters = Arc::new(FrameCounters::default());

        let lanes = (0..threads.max(1))
            .map(|index| {
                let (sender, receiver) = unbounded();
                let counters           = Arc::clone(&counters);

                std::thread::Builder::new()
                    .name(format!("tlink-send-{index}"))
                    .spawn(move || run_lane(receiver, counters))
                    .expect("failed to spawn audio send thread");

                sender
            })
            .collect();

        Self { lanes, next: AtomicUsize::new(0), counters }
    }

    pub fn counters(&self) -> &Arc<FrameCounters> {
        &self.counters
    }

    pub fn register(&self, player: &Arc<PlayerShared>) {
        let lane = self.next.fetch_add(1, Ordering::Relaxed) % self.lanes.len();

        if self.lanes[lane].send(Arc::downgrade(player)).is_err() {
            warn!("audio send lane is gone, player will not transmit");
        }
    }
}

fn run_lane(registrations: Receiver<Weak<PlayerShared>>, counters: Arc<FrameCounters>) {
    let mut players: Vec<Weak<PlayerShared>> = Vec::new();
    let mut deadline                          = Instant::now() + TICK;

    loop {
        while let Ok(player) = registrations.try_recv() {
            players.push(player);
        }

        players.retain(|weak| match weak.upgrade() {
            Some(player) => {
                player.tick(&counters);
                true
            }
            None => false,
        });

        let now = Instant::now();

        if now > deadline + MAX_DRIFT {
            deadline = now;
        }

        deadline += TICK;
        sleep_until(deadline);
    }
}

fn sleep_until(deadline: Instant) {
    loop {
        let now = Instant::now();

        if now >= deadline {
            return;
        }

        let remaining = deadline - now;

        if remaining > SPIN_WINDOW {
            std::thread::sleep(remaining - SPIN_WINDOW);
        } else {
            std::thread::yield_now();
        }
    }
}
