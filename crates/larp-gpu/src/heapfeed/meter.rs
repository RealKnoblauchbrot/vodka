//! `LARP_HEAPFEED_METER=1` (opt-in, KNOBI fork): what the heap feed costs
//! the title's threads. Counts every announcement ([`super::written`]) by
//! [`super::Event`], with its bytes and the time stamp counter ticks spent
//! inside, and the layer's own part of the hottest hooks (the title's
//! function excluded); the frame line ([`super::line`]) turns them into
//! calls, megabytes and milliseconds per frame at info level.
//!
//! Times are wall time on the calling thread (a thread preempted inside
//! counts the wait), so under a full CPU they are an upper bound of its CPU
//! time. Each thread adds into its own counters and hands them over every
//! [`FLUSH`] calls, so the meter itself takes no shared cache line per call;
//! up to that many calls per thread show one line late.

use std::cell::RefCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use super::EVENTS;

/// A hook's own part: `drawpacket_build`'s draw record.
pub const DRAW_PACKET: usize = EVENTS;
/// `frameheap_view_finish_fill_items`' walk over the view's entities.
pub const VIEW_FINISHED: usize = EVENTS + 1;
/// `gbuf_material_bind_instances_q`: stamps, the tables and blocks it
/// finds unwritten, and the wait for setters.
pub const MATERIAL_BINDING: usize = EVENTS + 2;
/// `xmem_cache_writeback_range`: the announcement and the job's marks.
pub const WRITTEN_BACK: usize = EVENTS + 3;
/// Announcements that took the shards' small-write path (calls and bytes).
pub const SMALL: usize = EVENTS + 4;
const KINDS: usize = EVENTS + 5;

const NAMES: [&str; KINDS] = [
    "cache write-backs",
    "flips",
    "transient releases",
    "transient kicks",
    "retired transient pages",
    "material constants",
    "record pool",
    "views' instance lists",
    "writes of ours",
    "hook drawpacket_build (ours)",
    "hook view_finish walk (ours)",
    "hook material bind (ours)",
    "hook cache write-back (ours)",
    "of all announcements, small writes",
];

/// Calls handed over at once per thread.
const FLUSH: u32 = 256;

static ON: AtomicBool = AtomicBool::new(false);
/// Calls, ticks, bytes per kind.
static TOTALS: [[AtomicU64; 3]; KINDS] = [const { [const { AtomicU64::new(0) }; 3] }; KINDS];
/// The time stamp counter and the clock at the last line.
static SINCE: Mutex<Option<(u64, Instant)>> = Mutex::new(None);

struct Local {
    sums: [[u64; 3]; KINDS],
    calls: u32,
}

thread_local! {
    static LOCAL: RefCell<Local> = const { RefCell::new(Local { sums: [[0; 3]; KINDS], calls: 0 }) };
}

/// Reads `LARP_HEAPFEED_METER` once (from [`super::hooked`]).
pub(crate) fn init() {
    let on = std::env::var("LARP_HEAPFEED_METER").is_ok_and(|v| matches!(v.trim(), "1" | "on" | "true" | "yes"));
    if on {
        ON.store(true, Relaxed);
        *SINCE.lock().unwrap_or_else(|e| e.into_inner()) = Some((tsc(), Instant::now()));
        tracing::info!("heap feed meter on (LARP_HEAPFEED_METER): announcements and hooks timed on the title's threads");
    }
}

#[inline]
pub fn on() -> bool {
    ON.load(Relaxed)
}

#[inline]
fn tsc() -> u64 {
    // SAFETY: reads the time stamp counter.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Adds one call of `kind` (`ticks` inside, `bytes` carried).
#[inline]
pub fn add(kind: usize, ticks: u64, bytes: u64) {
    LOCAL.with(|l| {
        let Ok(mut l) = l.try_borrow_mut() else { return };
        let s = &mut l.sums[kind];
        s[0] += 1;
        s[1] += ticks;
        s[2] += bytes;
        l.calls += 1;
        if l.calls >= FLUSH {
            l.calls = 0;
            for (total, sum) in TOTALS.iter().zip(l.sums.iter_mut()) {
                for (t, v) in total.iter().zip(sum.iter_mut()) {
                    if *v != 0 {
                        t.fetch_add(std::mem::take(v), Relaxed);
                    }
                }
            }
        }
    });
}

/// Until it goes, the time is booked to its kind (nothing when the meter is
/// off).
#[must_use]
pub struct Timed {
    kind: usize,
    bytes: u64,
    /// Ticks booked so far (paused stretches excluded).
    acc: u64,
    /// When the running stretch began; 0 while paused.
    start: u64,
    on: bool,
}

impl Timed {
    /// Bytes this call carried.
    #[inline]
    pub fn bytes(&mut self, bytes: u64) {
        self.bytes = bytes;
    }

    /// Stops the clock (around the title's own function).
    #[inline]
    pub fn pause(&mut self) {
        if self.on && self.start != 0 {
            self.acc += tsc().wrapping_sub(self.start);
            self.start = 0;
        }
    }

    /// Starts the clock again after [`Timed::pause`].
    #[inline]
    pub fn resume(&mut self) {
        if self.on && self.start == 0 {
            self.start = tsc();
        }
    }
}

impl Drop for Timed {
    #[inline]
    fn drop(&mut self) {
        if self.on {
            self.pause();
            add(self.kind, self.acc, self.bytes);
        }
    }
}

/// Times from now until the guard goes, as `kind`.
#[inline]
pub fn timed(kind: usize) -> Timed {
    let on = on();
    Timed { kind, bytes: 0, acc: 0, start: if on { tsc() } else { 0 }, on }
}

/// The meter's line for `frames` frames since the last (info level).
pub(crate) fn line(frames: f64) {
    if !on() || frames <= 0.0 {
        return;
    }
    let now = (tsc(), Instant::now());
    let Some(since) = SINCE.lock().unwrap_or_else(|e| e.into_inner()).replace(now) else { return };
    let seconds = now.1.duration_since(since.1).as_secs_f64().max(1e-3);
    let hz = now.0.wrapping_sub(since.0) as f64 / seconds;
    let taken: [[u64; 3]; KINDS] = std::array::from_fn(|k| std::array::from_fn(|j| TOTALS[k][j].swap(0, Relaxed)));
    let ms = |ticks: u64| 1000.0 * ticks as f64 / hz / frames;
    let feed: [u64; 3] = std::array::from_fn(|j| taken[..EVENTS].iter().map(|k| k[j]).sum());
    let parts = (0..KINDS)
        .filter(|&k| taken[k][0] != 0)
        .map(|k| {
            let [calls, ticks, bytes] = taken[k];
            format!(
                "{} {:.0} calls {:.2} MB {:.2} ms ({:.2} us each)",
                NAMES[k],
                calls as f64 / frames,
                bytes as f64 / 1e6 / frames,
                ms(ticks),
                1e6 * ticks as f64 / hz / calls as f64
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    tracing::info!(
        "heap feed meter (LARP_HEAPFEED_METER) per frame over {frames:.0} frames: announcements {:.0} calls {:.2} MB {:.2} ms \
         wall inside; by kind: {parts}",
        feed[0] as f64 / frames,
        feed[2] as f64 / 1e6 / frames,
        ms(feed[1]),
    );
}
