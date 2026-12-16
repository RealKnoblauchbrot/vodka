//! `LARP_SAMPLE_RECORDERS=1` (opt-in, KNOBI fork): where the title's
//! recording threads spend their time, by module.
//!
//! A thread of ours stops each registered recording thread for a moment
//! about once a millisecond (`SuspendThread`, `GetThreadContext`,
//! `ResumeThread`), takes its instruction pointer, and lets it go. Only
//! samples taken while the thread runs a phase task count ([`busy`]); the
//! rest is idle time between tasks. Every [`REPORT`] the samples are sorted:
//! the title's image, `vodka.exe` (by function, through the build's PDB),
//! the driver and the other host modules (by name; ntdll's by export, where
//! the waits and locks are). The lines go to the log and the profiler.
//!
//! A sample outside the title and vodka.exe (a wait, a kernel call) is
//! credited to who made it: while the thread is stopped, [`STACK`] bytes
//! above its stack pointer are copied (`ReadProcessMemory`, which fails
//! instead of faulting); afterwards the copy is searched for return
//! addresses into vodka.exe and the title (a value there right after a call
//! instruction), and the first two of ours and the first of the title's
//! name the caller.
//!
//! Nothing that can take a lock (allocation, the symbol engine) runs while
//! a thread is stopped: the stopped thread could hold it.
//!
//! Two more of the title's threads are sampled in every round, not only in
//! tasks (v3): its render thread, which records the frame's first and last
//! render phases itself ([`render_phase`]) and waits between them, and its
//! submit thread, the one that presents ([`submit_call`]). Their samples
//! are sorted by the part of the frame the thread was in (render thread:
//! between frames, phase 62, while workers run tasks, after them, phase 64)
//! or by the call of the layer's it was inside (submit thread:
//! `ExecuteCommandLists`, the present, a frame event wait, none), so the
//! stretches where the render thread works alone can be told apart.
//!
//! With `LARP_SAMPLE_RECORDERS=all` (v4) every thread a title image starts
//! gets a slot too ([`title_thread`]), and in the rounds in which the render
//! thread is between frames (after phase 64, before the next phase 62)
//! those threads and the recording threads outside a task are sampled as
//! well. The report names, per thread, how often it ran (a sample not in a
//! wait) in those rounds, how often in the last such round before phase 62
//! (the thread that ends the render thread's wait runs then), and where:
//! the render thread spends that stretch waiting on another title thread.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering::Relaxed};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, HMODULE, LocalFree};
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, CONTEXT_CONTROL_AMD64, GetThreadContext, ReadProcessMemory, SYMBOL_INFOW, SYMOPT_DEFERRED_LOADS,
    SYMOPT_UNDNAME, SymFromAddrW, SymInitializeW, SymLoadModuleExW, SymSetOptions, SymSetSearchPathW,
};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
    GetModuleHandleExW, GetModuleHandleW,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, GetThreadDescription, OpenThread, ResumeThread, SuspendThread,
    THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION, THREAD_SUSPEND_RESUME,
};

/// Threads sampled at most (with `all`, every title thread takes one).
const MOST: usize = 192;
/// Time between two rounds over the threads.
const PERIOD: Duration = Duration::from_millis(1);
/// Time between two reports.
const REPORT: Duration = Duration::from_secs(10);
/// Functions named per report.
const TOP: usize = 14;
/// Stack bytes copied above a stopped thread's stack pointer.
const STACK: usize = 4096;
/// Callers kept per sample: ours, then the title's.
const OURS: usize = 2;

struct Slot {
    tid: AtomicUsize,
    busy: AtomicBool,
    /// [`WORKER`], [`RENDER`] or [`SUBMIT`].
    role: AtomicU8,
    /// The part of the frame (render thread, `RENDER_PARTS`) or the call
    /// (submit thread, `SUBMIT_PARTS`) the thread is in.
    part: AtomicU8,
    /// The title's start routine of a thread registered by [`title_thread`].
    start: AtomicUsize,
}

/// A recording thread: sampled only while it runs a phase task.
const WORKER: u8 = 0;
/// The title's render thread: sampled always, by part of the frame.
const RENDER: u8 = 1;
/// The title's submit thread: sampled always, by the call it is inside.
const SUBMIT: u8 = 2;
/// Another title thread (`all`): sampled while the render thread is
/// between frames.
const OTHER: u8 = 3;
/// Not stored: a sample of a recording thread outside a task, taken while
/// the render thread is between frames (`all`).
const GAP_WORKER: u8 = 4;

/// The render thread's parts of a frame, by `Slot::part`.
const BETWEEN_FRAMES: u8 = 0;
const IN_62: u8 = 1;
const AFTER_62: u8 = 2;
const IN_64: u8 = 3;
const IN_OTHER: u8 = 4;
/// Not stored: [`AFTER_62`] in a round in which no worker runs a task.
const AFTER_62_NO_TASK: u8 = 5;
const RENDER_PARTS: [&str; 6] = [
    "between frames (after phase 64, before 62)",
    "phase 62",
    "after phase 62 while workers run tasks",
    "phase 64",
    "another serial phase",
    "after phase 62 with no worker in a task",
];

/// The submit thread's calls, by `Slot::part`.
const OUTSIDE: u8 = 0;
const SUBMIT_PARTS: [&str; 4] =
    ["outside the layer's calls", "inside ExecuteCommandLists", "inside the present", "inside a frame event wait"];

static SLOTS: [Slot; MOST] = [const {
    Slot {
        tid: AtomicUsize::new(0),
        busy: AtomicBool::new(false),
        role: AtomicU8::new(WORKER),
        part: AtomicU8::new(0),
        start: AtomicUsize::new(0),
    }
}; MOST];
/// Title threads that found no free slot (`all`).
static FULL: AtomicUsize = AtomicUsize::new(0);
static TITLE: OnceLock<(usize, usize)> = OnceLock::new();
static STARTED: std::sync::Once = std::sync::Once::new();

thread_local! {
    static MINE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// The render thread's part before another serial phase began.
    static BEFORE_OTHER: std::cell::Cell<u8> = const { std::cell::Cell::new(BETWEEN_FRAMES) };
}

/// Whether `LARP_SAMPLE_RECORDERS` asks for it.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_SAMPLE_RECORDERS")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes" | "all"))
    })
}

/// Whether `LARP_SAMPLE_RECORDERS=all` asks for the other title threads
/// too (v4).
pub fn all() -> bool {
    static ALL: OnceLock<bool> = OnceLock::new();
    *ALL.get_or_init(|| std::env::var("LARP_SAMPLE_RECORDERS").is_ok_and(|v| v.trim().eq_ignore_ascii_case("all")))
}

/// A title image's thread starts, at its routine `start` (`all`): it gets a
/// slot as [`OTHER`] until it shows itself as a recording thread, the
/// render thread or the submit thread.
pub fn title_thread(start: usize) {
    if !all() || mine().is_some() {
        return;
    }
    match claim(OTHER) {
        Some(i) => SLOTS[i].start.store(start, Relaxed),
        None => {
            FULL.fetch_add(1, Relaxed);
        }
    }
}

/// The size of the image at `base` from its PE headers (0 if they are not
/// there).
fn image_size(base: usize) -> usize {
    // SAFETY: a mapped image's headers, read only after the "MZ"/"PE" marks.
    unsafe {
        if base == 0 || (base as *const u16).read_unaligned() != 0x5A4D {
            return 0;
        }
        let nt = base + ((base + 0x3C) as *const u32).read_unaligned() as usize;
        if (nt as *const u32).read_unaligned() != 0x4550 {
            return 0;
        }
        // IMAGE_NT_HEADERS64: signature (4), file header (20), then
        // SizeOfImage at 56 into the optional header.
        ((nt + 4 + 20 + 56) as *const u32).read_unaligned() as usize
    }
}

/// The calling thread runs (`true`) or ends (`false`) a phase task; the
/// first call registers it and starts the sampler. `title_base` is the
/// title's image.
pub fn busy(title_base: usize, running: bool) {
    if !on() {
        return;
    }
    let Some(i) = as_role(WORKER, true) else { return };
    SLOTS[i].busy.store(running, Relaxed);
    STARTED.call_once(|| {
        let size = image_size(title_base);
        let _ = TITLE.set((title_base, if size == 0 { 0x0C00_0000 } else { size }));
        let _ = std::thread::Builder::new().name("larp-recsample".into()).spawn(run);
    });
}

/// The calling thread's slot, if it has one.
fn mine() -> Option<usize> {
    MINE.with(|m| m.get())
}

/// The calling thread's slot as `role`: a slot of a title thread not yet
/// told apart ([`OTHER`]) takes `role`; with `may_claim` a thread without a
/// slot gets one. `None` if the thread has another role.
fn as_role(role: u8, may_claim: bool) -> Option<usize> {
    let i = match mine() {
        Some(i) => i,
        None if may_claim => return claim(role),
        None => return None,
    };
    let slot = &SLOTS[i];
    if slot.role.load(Relaxed) == OTHER {
        slot.part.store(if role == SUBMIT { OUTSIDE } else { BETWEEN_FRAMES }, Relaxed);
        slot.role.store(role, Relaxed);
    }
    (slot.role.load(Relaxed) == role).then_some(i)
}

/// A free slot for the calling thread, as `role`.
fn claim(role: u8) -> Option<usize> {
    // SAFETY: plain query.
    let tid = unsafe { GetCurrentThreadId() } as usize;
    let i = SLOTS.iter().position(|s| s.tid.compare_exchange(0, tid, Relaxed, Relaxed).is_ok())?;
    SLOTS[i].part.store(if role == SUBMIT { OUTSIDE } else { BETWEEN_FRAMES }, Relaxed);
    SLOTS[i].role.store(role, Relaxed);
    MINE.with(|m| m.set(Some(i)));
    Some(i)
}

/// A serial render phase, as the caller tells them apart.
#[derive(Clone, Copy, PartialEq)]
pub enum Serial {
    /// The frame's first (`begin of the frame's draws`).
    Begin,
    /// The frame's last (`end of the frame's draws`).
    End,
    /// Any other.
    Other,
}

/// The calling thread begins (`entering`) or ends a render phase `serial`.
/// A thread that is no recording worker and records [`Serial::Begin`] or
/// [`Serial::End`] is the title's render thread: from then on it is
/// sampled in every round, by the part of the frame it is in.
pub fn render_phase(serial: Serial, entering: bool) {
    if !on() {
        return;
    }
    let i = if serial == Serial::Other {
        match mine() {
            Some(i) if SLOTS[i].role.load(Relaxed) == RENDER => i,
            _ => return,
        }
    } else {
        match as_role(RENDER, true) {
            Some(i) => i,
            None => return,
        }
    };
    let slot = &SLOTS[i];
    let part = match (serial, entering) {
        (Serial::Begin, true) => IN_62,
        (Serial::Begin, false) => AFTER_62,
        (Serial::End, true) => IN_64,
        (Serial::End, false) => BETWEEN_FRAMES,
        (Serial::Other, true) => {
            BEFORE_OTHER.with(|b| b.set(slot.part.load(Relaxed)));
            IN_OTHER
        }
        (Serial::Other, false) => BEFORE_OTHER.with(|b| b.get()),
    };
    slot.part.store(part, Relaxed);
}

/// A call of the title's into the layer that its submit thread makes.
#[derive(Clone, Copy, PartialEq)]
pub enum SubmitCall {
    Execute = 1,
    Present = 2,
    FrameWait = 3,
}

/// Until it goes, the submit thread is inside `SubmitCall` ([`submit_call`]).
#[must_use]
pub struct InCall(Option<(usize, u8)>);

impl Drop for InCall {
    fn drop(&mut self) {
        if let Some((i, before)) = self.0 {
            SLOTS[i].part.store(before, Relaxed);
        }
    }
}

/// The calling thread enters `what`. The thread that presents is the
/// title's submit thread: from its first present on it is sampled in every
/// round, by the call it is inside.
pub fn submit_call(what: SubmitCall) -> InCall {
    if !on() {
        return InCall(None);
    }
    let i = if what == SubmitCall::Present {
        as_role(SUBMIT, true)
    } else {
        mine().filter(|&i| SLOTS[i].role.load(Relaxed) == SUBMIT)
    };
    let Some(i) = i else { return InCall(None) };
    InCall(Some((i, SLOTS[i].part.swap(what as u8, Relaxed))))
}

fn run() {
    // SAFETY: plain query.
    let exe = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    let exe_end = exe + image_size(exe);
    let exe_path = {
        let mut path = [0u16; 1024];
        // SAFETY: our buffer; the null module is the process's exe.
        let n = unsafe { GetModuleFileNameW(std::ptr::null_mut(), path.as_mut_ptr(), path.len() as u32) } as usize;
        path[..n].to_vec()
    };
    let exe_dir: Vec<u16> = {
        let cut = exe_path.iter().rposition(|&c| c == u16::from(b'\\')).unwrap_or(0);
        exe_path[..cut].iter().copied().chain([0]).collect()
    };
    let exe_path_z: Vec<u16> = exe_path.iter().copied().chain([0]).collect();
    // SAFETY: the symbol engine is used by this thread only; our strings.
    let loaded = unsafe {
        SymSetOptions(SYMOPT_UNDNAME | SYMOPT_DEFERRED_LOADS);
        SymInitializeW(GetCurrentProcess(), exe_dir.as_ptr(), 1);
        SymSetSearchPathW(GetCurrentProcess(), exe_dir.as_ptr());
        SymLoadModuleExW(
            GetCurrentProcess(),
            std::ptr::null_mut(),
            exe_path_z.as_ptr(),
            std::ptr::null(),
            exe as u64,
            (exe_end - exe) as u32,
            std::ptr::null(),
            0,
        )
    };
    let probe = function_of(run as fn() as usize + 16, &mut HashMap::new()).0;
    tracing::info!(loaded = format_args!("{loaded:#x}"), probe = %probe, "recording-thread sampler: vodka.exe symbols (probe should read a recsample function)");
    let (title, title_size) = *TITLE.get().unwrap_or(&(0, 0));
    tracing::info!(title = format_args!("{title:#x}+{title_size:#x}"), "recording-thread sampler on (LARP_SAMPLE_RECORDERS)");

    // Kept for the process's life.
    let mut handles: [HANDLE; MOST] = [std::ptr::null_mut(); MOST];
    let mut samples: Vec<Sample> = Vec::with_capacity(1 << 16);
    let mut stack = vec![0usize; STACK / 8];
    let (mut idle, mut missed) = (0u64, 0u64);
    let mut last = Instant::now();
    let mut modules: HashMap<usize, String> = HashMap::new();
    let mut names: HashMap<usize, (String, usize)> = HashMap::new();
    let mut labels: HashMap<usize, String> = HashMap::new();
    let all = all();
    // Rounds, and (`all`) those in which the render thread was between
    // frames, and the last of each such stretch.
    let (mut round, mut gap_rounds, mut was_gap) = (0u32, 0u64, false);
    let mut ends: Vec<u32> = Vec::new();
    loop {
        std::thread::sleep(PERIOD);
        round = round.wrapping_add(1);
        let tasks_running = SLOTS
            .iter()
            .any(|s| s.tid.load(Relaxed) != 0 && s.role.load(Relaxed) == WORKER && s.busy.load(Relaxed));
        let gap = all
            && SLOTS.iter().any(|s| {
                s.tid.load(Relaxed) != 0 && s.role.load(Relaxed) == RENDER && s.part.load(Relaxed) == BETWEEN_FRAMES
            });
        if was_gap && !gap {
            ends.push(round.wrapping_sub(1));
        }
        was_gap = gap;
        gap_rounds += u64::from(gap);
        for (i, slot) in SLOTS.iter().enumerate() {
            let tid = slot.tid.load(Relaxed);
            if tid == 0 {
                continue;
            }
            let role = slot.role.load(Relaxed);
            if role == OTHER && !gap {
                continue;
            }
            if handles[i].is_null() {
                // SAFETY: plain open of a live thread of this process.
                handles[i] = unsafe {
                    OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, 0, tid as u32)
                };
                if handles[i].is_null() {
                    continue;
                }
            }
            let mut kind = role;
            if role == WORKER && !slot.busy.load(Relaxed) {
                idle += 1;
                if !gap {
                    continue;
                }
                kind = GAP_WORKER;
            }
            let part = match slot.part.load(Relaxed) {
                AFTER_62 if role == RENDER && !tasks_running => AFTER_62_NO_TASK,
                part => part,
            };
            let mut context: CONTEXT = unsafe { std::mem::zeroed() };
            context.ContextFlags = CONTEXT_CONTROL_AMD64;
            let mut copied = 0usize;
            // SAFETY: our handle and buffer; nothing between suspend and
            // resume takes a lock or allocates (ReadProcessMemory is a plain
            // system call into this process's memory).
            let rip = unsafe {
                if SuspendThread(handles[i]) == u32::MAX {
                    None
                } else {
                    let got = GetThreadContext(handles[i], &mut context) != 0;
                    let rip = context.Rip as usize;
                    if got && !(title..title + title_size).contains(&rip) && !(exe..exe_end).contains(&rip) {
                        ReadProcessMemory(
                            GetCurrentProcess(),
                            context.Rsp as usize as *const core::ffi::c_void,
                            stack.as_mut_ptr().cast(),
                            STACK,
                            &mut copied,
                        );
                    }
                    ResumeThread(handles[i]);
                    got.then_some(rip)
                }
            };
            match rip {
                Some(rip) => {
                    let callers = callers(&stack[..copied / 8], (exe, exe_end), (title, title + title_size));
                    samples.push(Sample { rip, callers, role: kind, part, slot: i as u8, round, gap });
                }
                None => missed += 1,
            }
        }
        if last.elapsed() < REPORT {
            continue;
        }
        last = Instant::now();
        let of = |role: u8| samples.iter().filter(|s| s.role == role).copied().collect::<Vec<_>>();
        let (exe_range, title_range) = ((exe, exe_end), (title, title + title_size));
        report(&of(WORKER), idle, missed, exe_range, title_range, &mut modules, &mut names);
        report_parts("render thread", &RENDER_PARTS, &of(RENDER), exe_range, title_range, &mut modules, &mut names);
        report_parts("submit thread", &SUBMIT_PARTS, &of(SUBMIT), exe_range, title_range, &mut modules, &mut names);
        if all {
            let gap = Gap { samples: &samples, rounds: gap_rounds, ends: &ends, handles: &handles };
            report_gap(&gap, exe_range, title_range, &mut labels, &mut modules, &mut names);
        }
        gap_rounds = 0;
        ends.clear();
        samples.clear();
        idle = 0;
        missed = 0;
    }
}

/// One sample: where the thread was, and (outside the title and
/// vodka.exe) who called: up to [`OURS`] return addresses into vodka.exe,
/// then one into the title (0 where none was found); the thread's role and
/// part of the frame.
#[derive(Clone, Copy)]
struct Sample {
    rip: usize,
    callers: [usize; OURS + 1],
    /// The thread's role ([`GAP_WORKER`] for a recording thread outside a
    /// task) and part (`Slot`).
    role: u8,
    part: u8,
    /// The thread's slot, the round, and whether the render thread was
    /// between frames in it (`all`).
    slot: u8,
    round: u32,
    gap: bool,
}

/// Whether the bytes before `at` end in a call instruction: `call rel32`,
/// `call [rip+disp32]`, or `call r/m` of 2, 3 or 7 bytes. Read through
/// `ReadProcessMemory`, so an unreadable page is a no.
fn after_call(at: usize) -> bool {
    let mut b = [0u8; 8];
    let mut read = 0usize;
    // SAFETY: our buffer; the read fails instead of faulting.
    let ok = unsafe {
        ReadProcessMemory(GetCurrentProcess(), (at - 8) as *const core::ffi::c_void, b.as_mut_ptr().cast(), 8, &mut read)
    } != 0;
    if !ok || read != 8 {
        return false;
    }
    let back = |n: usize| b[8 - n];
    back(5) == 0xE8
        || (back(6) == 0xFF && back(5) == 0x15)
        || (back(2) == 0xFF && (back(1) >> 3) & 7 == 2 && back(1) >> 6 == 3)
        || (back(3) == 0xFF && (back(2) >> 3) & 7 == 2)
        || (back(7) == 0xFF && (back(6) >> 3) & 7 == 2)
}

/// The callers found in a copied stack, nearest first; the search ends at
/// the first of the title's (what is above it called the title).
fn callers(stack: &[usize], exe: (usize, usize), title: (usize, usize)) -> [usize; OURS + 1] {
    let mut found = [0usize; OURS + 1];
    let mut ours = 0;
    for &value in stack {
        if ours < OURS && (exe.0 + 8..exe.1).contains(&value) && after_call(value) {
            found[ours] = value;
            ours += 1;
        } else if found[OURS] == 0 && (title.0 + 8..title.1).contains(&value) && after_call(value) {
            found[OURS] = value;
            break;
        }
    }
    found
}

/// The module `rip` is in, by file name.
fn module_of(rip: usize, modules: &mut HashMap<usize, String>) -> String {
    let mut module: HMODULE = std::ptr::null_mut();
    // SAFETY: plain query; FROM_ADDRESS takes the address as the name.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            rip as *const u16,
            &mut module,
        )
    } != 0;
    if !found {
        return "(no module)".into();
    }
    modules
        .entry(module as usize)
        .or_insert_with(|| {
            let mut path = [0u16; 512];
            // SAFETY: a module of this process and our buffer.
            let n = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) } as usize;
            let path = String::from_utf16_lossy(&path[..n]);
            path.rsplit(['\\', '/']).next().unwrap_or(&path).to_owned()
        })
        .clone()
}

/// The function `rip` is in, with its start (from the symbol engine).
fn function_of(rip: usize, names: &mut HashMap<usize, (String, usize)>) -> (String, usize) {
    if let Some(known) = names.get(&rip) {
        return known.clone();
    }
    const MAX: usize = 256;
    let mut buffer = vec![0u64; (size_of::<SYMBOL_INFOW>() + MAX * 2).div_ceil(8)];
    let info = buffer.as_mut_ptr().cast::<SYMBOL_INFOW>();
    let mut displacement = 0u64;
    // SAFETY: our buffer, large enough for the structure and MAX characters.
    let found = unsafe {
        (*info).SizeOfStruct = size_of::<SYMBOL_INFOW>() as u32;
        (*info).MaxNameLen = MAX as u32;
        SymFromAddrW(GetCurrentProcess(), rip as u64, &mut displacement, info) != 0
    };
    let named = if found {
        // SAFETY: NameLen characters written at Name.
        let name = unsafe {
            let n = ((*info).NameLen as usize).min(MAX);
            String::from_utf16_lossy(std::slice::from_raw_parts((*info).Name.as_ptr(), n))
        };
        (name, rip - displacement as usize)
    } else {
        ("?".into(), rip)
    };
    names.insert(rip, named.clone());
    named
}

fn report(
    samples: &[Sample],
    idle: u64,
    missed: u64,
    exe: (usize, usize),
    title: (usize, usize),
    modules: &mut HashMap<usize, String>,
    names: &mut HashMap<usize, (String, usize)>,
) {
    let n = samples.len() as f64;
    if samples.is_empty() {
        return;
    }
    let mut by_module: HashMap<String, u64> = HashMap::new();
    let mut by_vodka: HashMap<String, u64> = HashMap::new();
    let mut by_host_fn: HashMap<String, u64> = HashMap::new();
    let mut by_title: HashMap<usize, u64> = HashMap::new();
    let mut by_chain: HashMap<String, u64> = HashMap::new();
    for &Sample { rip, callers, .. } in samples {
        if (title.0..title.1).contains(&rip) {
            *by_module.entry("title".into()).or_default() += 1;
            *by_title.entry((rip - title.0) & !0xFF).or_default() += 1;
        } else if (exe.0..exe.1).contains(&rip) {
            *by_module.entry("vodka.exe".into()).or_default() += 1;
            *by_vodka.entry(function_of(rip, names).0).or_default() += 1;
        } else {
            let module = module_of(rip, modules);
            let (function, _) = function_of(rip, names);
            let here = format!("{module}!{function}");
            *by_chain.entry(chain(here.clone(), &callers, title, names)).or_default() += 1;
            *by_host_fn.entry(here).or_default() += 1;
            *by_module.entry(module).or_default() += 1;
        }
    }
    let pct = |c: u64| 100.0 * c as f64 / n;
    let sorted = |m: &HashMap<String, u64>, k: usize| {
        let mut v: Vec<_> = m.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        v.into_iter().take(k).map(|(name, c)| format!("{name} {:.1}%", pct(*c))).collect::<Vec<_>>().join("; ")
    };
    let title_pct = pct(by_module.get("title").copied().unwrap_or(0));
    let vodka_pct = pct(by_module.get("vodka.exe").copied().unwrap_or(0));
    larp_tracy::plot!("recording threads: in the title (%)", title_pct);
    larp_tracy::plot!("recording threads: in vodka.exe (%)", vodka_pct);
    let busy_share = 100.0 * n / (n + idle as f64);
    tracing::info!(
        "recording threads sampled: {} samples while running tasks ({busy_share:.0}% of the rounds), {missed} missed; by module: {}",
        samples.len(),
        sorted(&by_module, 10)
    );
    tracing::info!("recording threads sampled: vodka.exe by function: {}", sorted(&by_vodka, TOP));
    tracing::info!("recording threads sampled: host modules by function: {}", sorted(&by_host_fn, TOP));
    tracing::info!("recording threads sampled: host calls by caller: {}", sorted(&by_chain, 20));
    let mut hot: Vec<_> = by_title.iter().collect();
    hot.sort_by(|a, b| b.1.cmp(a.1));
    let hot = hot
        .into_iter()
        .take(8)
        .map(|(off, c)| format!("title+{off:#x} {:.1}%", pct(*c)))
        .collect::<Vec<_>>()
        .join("; ");
    tracing::info!("recording threads sampled: title by 256-byte block: {hot}");
    larp_tracy::message!("recording threads: title {title_pct:.0}%, vodka.exe {vodka_pct:.0}%");
}

/// `here` followed by the callers found for it (`Sample::callers`).
fn chain(here: String, callers: &[usize; OURS + 1], title: (usize, usize), names: &mut HashMap<usize, (String, usize)>) -> String {
    let mut chain = here;
    for &at in callers[..OURS].iter().filter(|&&at| at != 0) {
        chain.push_str(" <- ");
        chain.push_str(&function_of(at, names).0);
    }
    if callers[OURS] != 0 {
        chain.push_str(&format!(" <- title+{:#x}", (callers[OURS] - title.0) & !0xFF));
    }
    chain
}

/// Where a sample was: the title's 256-byte block, a vodka.exe function, or
/// a host module's function with its callers.
fn place_of(
    sample: &Sample,
    exe: (usize, usize),
    title: (usize, usize),
    modules: &mut HashMap<usize, String>,
    names: &mut HashMap<usize, (String, usize)>,
) -> (String, String) {
    let rip = sample.rip;
    if (title.0..title.1).contains(&rip) {
        ("title".into(), format!("title+{:#x}", (rip - title.0) & !0xFF))
    } else if (exe.0..exe.1).contains(&rip) {
        ("vodka.exe".into(), function_of(rip, names).0)
    } else {
        let module = module_of(rip, modules);
        let here = format!("{module}!{}", function_of(rip, names).0);
        (module, chain(here, &sample.callers, title, names))
    }
}

/// The samples of the render or submit thread (`what`): their split by
/// part (`parts`, by `Sample::part`), then for each part with at least 2%
/// of them, by module and by place ([`place_of`]).
fn report_parts(
    what: &str,
    parts: &[&str],
    samples: &[Sample],
    exe: (usize, usize),
    title: (usize, usize),
    modules: &mut HashMap<usize, String>,
    names: &mut HashMap<usize, (String, usize)>,
) {
    if samples.is_empty() {
        return;
    }
    let n = samples.len() as f64;
    let mut counts = vec![0u64; parts.len()];
    for s in samples {
        if let Some(c) = counts.get_mut(usize::from(s.part)) {
            *c += 1;
        }
    }
    let split = parts
        .iter()
        .zip(&counts)
        .filter(|(_, c)| **c > 0)
        .map(|(part, c)| format!("{part} {:.1}%", 100.0 * *c as f64 / n))
        .collect::<Vec<_>>()
        .join("; ");
    tracing::info!("{what} sampled (LARP_SAMPLE_RECORDERS): {} samples; by part: {split}", samples.len());
    larp_tracy::message!("{what}: {split}");
    for (k, part) in parts.iter().enumerate() {
        let of: Vec<&Sample> = samples.iter().filter(|s| usize::from(s.part) == k).collect();
        if of.is_empty() || (of.len() as f64) < n * 0.02 {
            continue;
        }
        let m = of.len() as f64;
        let mut by_module: HashMap<String, u64> = HashMap::new();
        let mut by_place: HashMap<String, u64> = HashMap::new();
        for s in &of {
            let (module, place) = place_of(s, exe, title, modules, names);
            *by_module.entry(module).or_default() += 1;
            *by_place.entry(place).or_default() += 1;
        }
        let sorted = |map: &HashMap<String, u64>, top: usize| {
            let mut v: Vec<_> = map.iter().collect();
            v.sort_by(|a, b| b.1.cmp(a.1));
            v.into_iter().take(top).map(|(name, c)| format!("{name} {:.1}%", 100.0 * *c as f64 / m)).collect::<Vec<_>>().join("; ")
        };
        tracing::info!(
            "{what}, {part} ({:.1}% of its samples): by module: {}; by place: {}",
            100.0 * m / n,
            sorted(&by_module, 6),
            sorted(&by_place, 16)
        );
    }
}

/// Whether a sample outside the title and vodka.exe sits in a wait of the
/// host's (by the function's name: waits, sleeps, completion ports).
fn waiting(sample: &Sample, exe: (usize, usize), title: (usize, usize), names: &mut HashMap<usize, (String, usize)>) -> bool {
    let rip = sample.rip;
    if (title.0..title.1).contains(&rip) || (exe.0..exe.1).contains(&rip) {
        return false;
    }
    let function = function_of(rip, names).0;
    function.contains("Wait") || function.contains("Delay") || function.contains("RemoveIoCompletion")
}

/// A thread's name in the reports: its role, id, description (if the
/// title gave one) and start routine.
fn label_of(i: usize, handle: HANDLE, title: (usize, usize)) -> String {
    let slot = &SLOTS[i];
    let role = match slot.role.load(Relaxed) {
        WORKER => "recording thread",
        RENDER => "render thread",
        SUBMIT => "submit thread",
        _ => "title thread",
    };
    let mut name = String::new();
    if !handle.is_null() {
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: our handle; the description is a NUL-ended string the
        // call allocates with LocalAlloc, freed here.
        unsafe {
            if GetThreadDescription(handle, &mut text) >= 0 && !text.is_null() {
                let len = (0..).take_while(|&k| *text.add(k) != 0).count();
                name = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
                LocalFree(text.cast());
            }
        }
    }
    let start = slot.start.load(Relaxed);
    let at = if (title.0..title.1).contains(&start) {
        format!("title+{:#x}", start - title.0)
    } else {
        format!("{start:#x}")
    };
    let tid = slot.tid.load(Relaxed);
    if name.is_empty() { format!("{role} {tid} ({at})") } else { format!("{role} {tid} \"{name}\" ({at})") }
}

/// The samples of one report and its rounds with the render thread
/// between frames (`all`).
struct Gap<'a> {
    samples: &'a [Sample],
    /// Rounds with the render thread between frames.
    rounds: u64,
    /// The last round of each such stretch (the render thread went on).
    ends: &'a [u32],
    handles: &'a [HANDLE; MOST],
}

/// Per thread sampled in the gap between frames (`all`): the share of the
/// gap's rounds in which it ran (not in a wait), the share of gaps in whose
/// last round it ran, and where it ran and waited.
fn report_gap(
    gap: &Gap<'_>,
    exe: (usize, usize),
    title: (usize, usize),
    labels: &mut HashMap<usize, String>,
    modules: &mut HashMap<usize, String>,
    names: &mut HashMap<usize, (String, usize)>,
) {
    #[derive(Default)]
    struct Of {
        running: u64,
        at_end: u64,
        ran: HashMap<String, u64>,
        waited: HashMap<String, u64>,
    }
    if gap.rounds == 0 {
        return;
    }
    let ends: std::collections::HashSet<u32> = gap.ends.iter().copied().collect();
    let mut per: HashMap<usize, Of> = HashMap::new();
    for s in gap.samples.iter().filter(|s| s.gap && s.role != RENDER) {
        let of = per.entry(usize::from(s.slot)).or_default();
        let (_, place) = place_of(s, exe, title, modules, names);
        if waiting(s, exe, title, names) {
            *of.waited.entry(place).or_default() += 1;
        } else {
            of.running += 1;
            of.at_end += u64::from(ends.contains(&s.round));
            *of.ran.entry(place).or_default() += 1;
        }
    }
    let mut label = |i: usize| {
        labels.entry(i).or_insert_with(|| label_of(i, gap.handles[i], title)).clone()
    };
    let rounds = gap.rounds as f64;
    let frames = gap.ends.len().max(1) as f64;
    let mut order: Vec<(usize, &Of)> = per.iter().map(|(&i, of)| (i, of)).collect();
    order.sort_by(|a, b| b.1.running.cmp(&a.1.running));
    let running = order
        .iter()
        .take(12)
        .map(|(i, of)| format!("{} {:.0}%", label(*i), 100.0 * of.running as f64 / rounds))
        .collect::<Vec<_>>()
        .join("; ");
    tracing::info!(
        "gap between frames sampled (LARP_SAMPLE_RECORDERS=all): {} rounds, {} gaps, {} threads ({} title threads without a slot); \
         running in the gap's rounds: {running}",
        gap.rounds,
        gap.ends.len(),
        per.len(),
        FULL.load(Relaxed)
    );
    let mut by_end = order.clone();
    by_end.sort_by(|a, b| b.1.at_end.cmp(&a.1.at_end));
    let last = by_end
        .iter()
        .take(8)
        .filter(|(_, of)| of.at_end > 0)
        .map(|(i, of)| format!("{} {:.0}%", label(*i), 100.0 * of.at_end as f64 / frames))
        .collect::<Vec<_>>()
        .join("; ");
    tracing::info!("gap between frames: running in its last round before phase 62 (share of the gaps): {last}");
    let top = |map: &HashMap<String, u64>, k: usize| {
        let total = map.values().sum::<u64>().max(1) as f64;
        let mut v: Vec<_> = map.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        v.into_iter().take(k).map(|(name, c)| format!("{name} {:.1}%", 100.0 * *c as f64 / total)).collect::<Vec<_>>().join("; ")
    };
    for (i, of) in order.iter().take(6).filter(|(_, of)| of.running as f64 >= 0.05 * rounds) {
        tracing::info!(
            "gap between frames, {}: running {:.0}% of the rounds; running in: {}; waiting in: {}",
            label(*i),
            100.0 * of.running as f64 / rounds,
            top(&of.ran, 12),
            top(&of.waited, 4)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_return_address_follows_a_call() {
        // nop x3, call rel32, then the return address; a ret-less run of nops.
        let code: [u8; 16] = [0x90, 0x90, 0x90, 0xE8, 1, 2, 3, 4, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90];
        let base = code.as_ptr() as usize;
        assert!(after_call(base + 8));
        assert!(!after_call(base + 16));
        // call [rip+disp32]: FF 15 + 4 bytes.
        let code2: [u8; 8] = [0x90, 0x90, 0xFF, 0x15, 1, 2, 3, 4];
        assert!(after_call(code2.as_ptr() as usize + 8));
    }

    #[test]
    fn callers_take_ours_first_then_the_titles() {
        let ours: [u8; 16] = [0x90, 0x90, 0x90, 0xE8, 1, 2, 3, 4, 0x90, 0x90, 0x90, 0xE8, 1, 2, 3, 4];
        let theirs: [u8; 16] = [0x90, 0x90, 0x90, 0xE8, 1, 2, 3, 4, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90];
        let (o, t) = (ours.as_ptr() as usize, theirs.as_ptr() as usize);
        // Two of ours, then the title's; a value not after a call is skipped.
        let stack = [12345usize, o + 8, o + 9, o + 16, t + 8, 0];
        assert_eq!(callers(&stack, (o, o + 17), (t, t + 16)), [o + 8, o + 16, t + 8]);
        // The search ends at the title's frame: what is above it called the title.
        let stack = [o + 8, t + 8, o + 16];
        assert_eq!(callers(&stack, (o, o + 17), (t, t + 16)), [o + 8, 0, t + 8]);
    }
}
