//! `LARP_INDIRECT_PROBE=<hash>[,<hash>...]`: the group counts of the named
//! programs' indirect dispatches (one record, no count buffer), read back
//! from the card. A program the layer runs as the title made it
//! (`crate::indirect::bounded`: the classified gathers among them) runs
//! whatever its writer put in the record, so this is how to see whether a
//! slow dispatch is asked for that much work.
//!
//! After each such execution the record's 12 bytes are copied into the next
//! slot of a ring in a read-back buffer that stays mapped
//! ([`after_dispatch`]). Nothing waits for the copy: each probe reads the
//! slot written [`BEHIND`] probes earlier, which the card has long run, and
//! sends it on. With several programs probed, a program's slot is read
//! back about `BEHIND / programs` probes of its own later.
//!
//! Where it goes: a profiler plot for each of the first two programs named
//! (groups in all, x * y * z), a profiler message when a program's record
//! changes, and every [`REPORT`] read-backs of a program a log line (info)
//! with its last, least, most and mean groups.
//!
//! What it costs: two buffer barriers and a 12-byte copy after each probed
//! dispatch. Unset, a single check of a `OnceLock`.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

use crate::host::HostList;

/// Slots of the ring.
const RING: u64 = 4096;
/// Bytes of a slot (a record's 12, rounded up).
const SLOT: u64 = 16;
/// How many probes back the slot read at a probe was written.
const BEHIND: u64 = RING / 2;
/// Read-backs of a program between its log lines.
const REPORT: u64 = 300;

#[derive(Default, Clone, Copy)]
struct Stats {
    seen: u64,
    least: u64,
    most: u64,
    sum: u64,
}

struct Probe {
    /// The programs named, by hash, in the order given.
    hashes: Vec<String>,
    back: ID3D12Resource,
    /// The read-back buffer, mapped.
    at: *const u32,
    /// Probes so far: the next slot is this one modulo [`RING`].
    next: AtomicU64,
    /// Each slot's program (its place in `hashes`, plus one; 0: none yet).
    who: Box<[AtomicU32]>,
    /// Each program's last record read back, packed (x, y, z by 21 bits).
    last: Box<[AtomicU64]>,
    stats: Mutex<Vec<Stats>>,
}

// SAFETY: `at` is the mapping of `back`, which lives as long as the probe
// (for good: it is a static's); it is only read, by volatile reads of slots
// the card wrote long before.
unsafe impl Send for Probe {}
// SAFETY: as for `Send`; every other field is a thread-safe type.
unsafe impl Sync for Probe {}

fn probe() -> Option<&'static Probe> {
    static PROBE: OnceLock<Option<Probe>> = OnceLock::new();
    PROBE.get_or_init(make).as_ref()
}

fn make() -> Option<Probe> {
    let spec = std::env::var("LARP_INDIRECT_PROBE").ok()?;
    let hashes: Vec<String> = spec
        .split([',', ';', ' '])
        .map(|h| h.trim().trim_start_matches("0x").to_ascii_lowercase())
        .filter(|h| h.len() == 16 && h.chars().all(|c| c.is_ascii_hexdigit()))
        .collect();
    if hashes.is_empty() {
        tracing::warn!(spec, "LARP_INDIRECT_PROBE: no 16-digit program hash in it; nothing probed");
        return None;
    }
    let device = &crate::host::host()?.device;
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: RING * SLOT,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut back: Option<ID3D12Resource> = None;
    let mut at = std::ptr::null_mut();
    // SAFETY: plain object creation; a read-back buffer may stay mapped.
    unsafe {
        device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut back)
            .ok()?;
        back.as_ref()?.Map(0, None, Some(&mut at)).ok()?;
    }
    let back = back?;
    crate::hostmem::committed(crate::hostmem::Pool::Diagnostics, &heap, &back);
    tracing::info!(programs = %hashes.join(","), "LARP_INDIRECT_PROBE: the group counts of these programs' indirect dispatches are read back");
    let n = hashes.len();
    Some(Probe {
        back,
        at: at.cast_const().cast(),
        next: AtomicU64::new(0),
        who: (0..RING).map(|_| AtomicU32::new(0)).collect(),
        last: (0..n).map(|_| AtomicU64::new(u64::MAX)).collect(),
        stats: Mutex::new(vec![Stats::default(); n]),
        hashes,
    })
}

/// After `list` executed one indirect dispatch record of program `hash` at
/// byte `at` of `src`: its copy into the ring, if the program is probed,
/// and the read-back of an earlier slot.
pub(crate) fn after_dispatch(list: &HostList, hash: &str, src: &ID3D12Resource, at: u64) {
    let Some(p) = probe() else { return };
    let Some(i) = p.hashes.iter().position(|h| h == hash) else { return };
    let n = p.next.fetch_add(1, Relaxed);
    if n >= BEHIND {
        read_back(p, (n - BEHIND) % RING);
    }
    let slot = n % RING;
    p.who[slot as usize].store(i as u32 + 1, Relaxed);
    crate::barriers::probe_copy(list, src, false);
    // SAFETY: an open list outside a render pass (a dispatch was just
    // recorded); our read-back buffer in the copy destination state, for
    // good; `src` live, held by the list, its record's 12 bytes in range
    // (the execution read them).
    unsafe { list.list.CopyBufferRegion(&p.back, slot * SLOT, src, at, 12) };
    crate::barriers::probe_copy(list, src, true);
    list.note_gpu_work();
}

fn read_back(p: &Probe, slot: u64) {
    let who = p.who[slot as usize].load(Relaxed);
    if who == 0 {
        return;
    }
    let i = (who - 1) as usize;
    // SAFETY: inside the mapped ring; the card wrote the slot `BEHIND`
    // probes ago and has run it since (see the module's notes).
    let [x, y, z] = unsafe {
        let s = p.at.add((slot * SLOT / 4) as usize);
        [s.read_volatile(), s.add(1).read_volatile(), s.add(2).read_volatile()]
    };
    let groups = u64::from(x) * u64::from(y) * u64::from(z);
    match i {
        0 => larp_tracy::plot!("indirect probe: groups (1st program)", groups),
        1 => larp_tracy::plot!("indirect probe: groups (2nd program)", groups),
        _ => {}
    }
    let packed = u64::from(x & 0x1f_ffff) | (u64::from(y & 0x1f_ffff) << 21) | (u64::from(z & 0x1f_ffff) << 42);
    if p.last[i].swap(packed, Relaxed) != packed {
        larp_tracy::message!("indirect probe {}: {x} x {y} x {z} groups", p.hashes[i]);
    }
    let mut stats = p.stats.lock().unwrap_or_else(|e| e.into_inner());
    let s = &mut stats[i];
    if s.seen == 0 {
        s.least = groups;
    }
    s.seen += 1;
    s.least = s.least.min(groups);
    s.most = s.most.max(groups);
    s.sum += groups;
    if s.seen >= REPORT {
        tracing::info!(
            program = %p.hashes[i],
            last = format_args!("{x}x{y}x{z}"),
            least = s.least,
            most = s.most,
            mean = s.sum / s.seen,
            dispatches = s.seen,
            "indirect probe: groups"
        );
        *s = Stats::default();
    }
}
