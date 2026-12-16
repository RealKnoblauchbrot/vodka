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
//! With `LARP_SAMPLE_RECORDERS=all` (v4) the report covers the whole
//! process. Every round the cycle counter of every thread of the process
//! is read (`QueryThreadCycleTime`, no stop needed; the list of threads is
//! renewed every second) and its growth is booked to the part of the frame
//! the render thread is in, so each thread's CPU time per frame shows, by
//! part. And every thread a title image starts gets a slot
//! ([`title_thread`]): a few of those, and of the recording threads outside
//! a task, are sampled in turn each round (a stop takes long when every
//! core is busy, so not all at once) for where they run and wait.
//! `LARP_SAMPLE_RECORDERS=cpu` counts the CPU time alone and stops no
//! thread.
//!
//! `LARP_SAMPLE_RECORDERS=xlate` counts the CPU time as `cpu` does and
//! samples only the layer's translator threads (`larp-list-*`,
//! [`translator_thread`]), all of them in every round, by the render
//! thread's part of the frame: where the layer's largest CPU consumer
//! spends it. It stops those threads (shares, not timing).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, CONTEXT_CONTROL_AMD64, GetThreadContext, IMAGEHLP_LINEW64, ReadProcessMemory, SYMBOL_INFOW,
    SYMOPT_DEFERRED_LOADS, SYMOPT_LOAD_LINES, SYMOPT_UNDNAME, SymFromAddrW, SymGetLineFromAddrW64, SymInitializeW,
    SymLoadModuleExW, SymSetOptions, SymSetSearchPathW,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
    GetModuleHandleExW, GetModuleHandleW, GetProcAddress,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, GetThreadDescription, GetThreadPriority, OpenThread, ResumeThread,
    SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION, THREAD_SUSPEND_RESUME,
};

// In windows-sys' WindowsProgramming module, which this crate does not
// enable (a feature more rebuilds every user of windows-sys).
#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryThreadCycleTime(thread: HANDLE, cycles: *mut u64) -> i32;
}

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
/// Another title thread (`all`): sampled in turn ([`TURNS`] a round).
const OTHER: u8 = 3;
/// Not stored: a sample of a recording thread outside a task, taken in
/// turn with the other title threads (`all`).
const OUT_OF_TASK: u8 = 4;
/// A translator thread of the layer's (`xlate`): sampled in every round.
const XLATE: u8 = 5;
/// Threads outside the render, submit and task-running ones sampled a
/// round (`all`). A stop of a waiting thread can take a millisecond when
/// every core is busy (the thread must run to stop): after one, the turns
/// pause twice as long, so the rounds, and the cycle booking by part, stay
/// near [`PERIOD`].
const TURNS: usize = 1;
/// Time between two renewals of the list of the process's threads (`all`).
const LOOK: Duration = Duration::from_secs(1);
/// [`RENDER_PARTS`] and one more: no render thread known yet.
const NO_RENDER: usize = 6;
const COUNTED_PARTS: usize = 7;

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
/// Frames begun: the render thread's entries into phase 62.
static FRAMES: AtomicU64 = AtomicU64::new(0);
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
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes" | "all" | "cpu" | "xlate"))
    })
}

/// Whether `LARP_SAMPLE_RECORDERS=all` or `=cpu` asks for every thread's
/// CPU time (v4.1).
pub fn all() -> bool {
    static ALL: OnceLock<bool> = OnceLock::new();
    *ALL.get_or_init(|| {
        std::env::var("LARP_SAMPLE_RECORDERS")
            .is_ok_and(|v| ["all", "cpu", "xlate"].iter().any(|m| v.trim().eq_ignore_ascii_case(m)))
    })
}

/// Whether `LARP_SAMPLE_RECORDERS=xlate` asks for the translator threads
/// alone to be sampled (with every thread's CPU time counted).
pub fn xlate() -> bool {
    static XLATE_ONLY: OnceLock<bool> = OnceLock::new();
    *XLATE_ONLY.get_or_init(|| std::env::var("LARP_SAMPLE_RECORDERS").is_ok_and(|v| v.trim().eq_ignore_ascii_case("xlate")))
}

/// A translator thread of the layer's starts (`xlate`): it gets a slot and
/// is sampled in every round.
pub fn translator_thread() {
    if !xlate() || mine().is_some() {
        return;
    }
    if claim(XLATE).is_none() {
        FULL.fetch_add(1, Relaxed);
    }
}

/// Whether threads are stopped to be sampled: not with
/// `LARP_SAMPLE_RECORDERS=cpu`, which only counts the threads' CPU time (a
/// stop disturbs the timing it measures: phase 64 grows with the sampler).
fn stops() -> bool {
    static STOPS: OnceLock<bool> = OnceLock::new();
    *STOPS.get_or_init(|| !std::env::var("LARP_SAMPLE_RECORDERS").is_ok_and(|v| v.trim().eq_ignore_ascii_case("cpu")))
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
        (Serial::Begin, true) => {
            FRAMES.fetch_add(1, Relaxed);
            IN_62
        }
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
        SymSetOptions(SYMOPT_UNDNAME | SYMOPT_DEFERRED_LOADS | SYMOPT_LOAD_LINES);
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
    let mut lines: HashMap<usize, String> = HashMap::new();
    let all = all();
    // `all`: every thread's CPU time by the render thread's part of the
    // frame, and the threads sampled in turn.
    let mut cpu = Cpu::new();
    let (mut turn, mut turns_after) = (0usize, Instant::now());
    loop {
        std::thread::sleep(PERIOD);
        let tasks_running = SLOTS
            .iter()
            .any(|s| s.tid.load(Relaxed) != 0 && s.role.load(Relaxed) == WORKER && s.busy.load(Relaxed));
        let mut picked = [usize::MAX; TURNS];
        if all {
            cpu.round(render_part(tasks_running));
        }
        if !stops() {
            if last.elapsed() >= REPORT {
                last = Instant::now();
                cpu.report((title, title + title_size), &mut modules);
            }
            continue;
        }
        let only_xlate = xlate();
        if all && !only_xlate && Instant::now() >= turns_after {
            let mut n = 0;
            for k in 0..MOST {
                let i = (turn + k) % MOST;
                let s = &SLOTS[i];
                if s.tid.load(Relaxed) == 0 {
                    continue;
                }
                let role = s.role.load(Relaxed);
                if role == OTHER || (role == WORKER && !s.busy.load(Relaxed)) {
                    picked[n] = i;
                    n += 1;
                    if n == TURNS {
                        break;
                    }
                }
            }
            if n > 0 {
                turn = (picked[n - 1] + 1) % MOST;
            }
        }
        for (i, slot) in SLOTS.iter().enumerate() {
            let tid = slot.tid.load(Relaxed);
            if tid == 0 {
                continue;
            }
            let role = slot.role.load(Relaxed);
            let in_turn = picked.contains(&i);
            if role == OTHER && !in_turn {
                continue;
            }
            // `xlate`: the translator threads alone are stopped.
            if only_xlate != (role == XLATE) {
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
                if !in_turn {
                    continue;
                }
                kind = OUT_OF_TASK;
            }
            let part = match slot.part.load(Relaxed) {
                AFTER_62 if role == RENDER && !tasks_running => AFTER_62_NO_TASK,
                part => part,
            };
            let stop_began = in_turn.then(Instant::now);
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
            if let Some(began) = stop_began {
                let took = began.elapsed();
                turns_after = Instant::now() + took * 2;
            }
            match rip {
                Some(rip) => {
                    let callers = callers(&stack[..copied / 8], (exe, exe_end), (title, title + title_size));
                    // A thread sampled in turn: the render thread's part
                    // once the stop is over (a stop can take long).
                    let part = if in_turn || role == XLATE { render_part(tasks_running) as u8 } else { part };
                    samples.push(Sample { rip, callers, role: kind, part, slot: i as u8 });
                }
                None if kind == WORKER => missed += 1,
                None => {}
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
        let translators = of(XLATE);
        if !translators.is_empty() {
            report_parts("translator threads", &RENDER_PARTS, &translators, exe_range, title_range, &mut modules, &mut names);
            // The same samples as one part, with more places.
            let whole: Vec<Sample> = translators.iter().map(|s| Sample { part: 0, ..*s }).collect();
            report_whole("translator threads", &whole, exe_range, title_range, &mut modules, &mut names, &mut lines);
        }
        if all {
            cpu.report(title_range, &mut modules);
            report_turns(&samples, &handles, exe_range, title_range, &mut labels, &mut modules, &mut names);
        }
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
    /// The thread's role ([`OUT_OF_TASK`] for a recording thread outside a
    /// task) and part (`Slot`; for a thread sampled in turn, the render
    /// thread's part).
    role: u8,
    part: u8,
    /// The thread's slot.
    slot: u8,
}

/// The render thread's part of the frame now ([`RENDER_PARTS`]), or
/// [`NO_RENDER`] before it is known.
fn render_part(tasks_running: bool) -> usize {
    SLOTS
        .iter()
        .find(|s| s.tid.load(Relaxed) != 0 && s.role.load(Relaxed) == RENDER)
        .map_or(NO_RENDER, |s| match s.part.load(Relaxed) {
            AFTER_62 if !tasks_running => usize::from(AFTER_62_NO_TASK),
            part => usize::from(part),
        })
}

/// The time stamp counter, which the threads' cycle counters count in.
fn tsc() -> u64 {
    #[allow(unused_unsafe)]
    // SAFETY: reads the time stamp counter.
    let now = unsafe { core::arch::x86_64::_rdtsc() };
    now
}

/// `NtQueryInformationThread`, for a thread's start address.
type QueryInformation = unsafe extern "system" fn(HANDLE, i32, *mut core::ffi::c_void, u32, *mut u32) -> i32;
/// `ThreadQuerySetWin32StartAddress`.
const START_ADDRESS: i32 = 9;

/// One thread of the process whose cycles are counted (`all`).
struct Counted {
    handle: HANDLE,
    cycles: u64,
    /// Cycles by the render thread's part of the frame.
    by_part: [u64; COUNTED_PARTS],
    /// Its name in the report and its group's.
    label: Option<(String, String)>,
}

/// The CPU time of every thread of the process (`all`), by the render
/// thread's part of the frame, from the threads' cycle counters, and the
/// wall time of each part.
struct Cpu {
    threads: HashMap<u32, Counted>,
    /// Wall time by part, seconds.
    wall: [f64; COUNTED_PARTS],
    last_round: Instant,
    last_look: Option<Instant>,
    /// Time stamp counter, clock and frames at the report's start.
    since: (u64, Instant, u64),
    query: Option<QueryInformation>,
}

impl Cpu {
    fn new() -> Self {
        let ntdll: Vec<u16> = "ntdll.dll".encode_utf16().chain([0]).collect();
        // SAFETY: ntdll is loaded in every process; the export has the
        // signature of `QueryInformation`.
        let query = unsafe {
            let module = GetModuleHandleW(ntdll.as_ptr());
            GetProcAddress(module, c"NtQueryInformationThread".as_ptr().cast())
                .map(|f| std::mem::transmute::<unsafe extern "system" fn() -> isize, QueryInformation>(f))
        };
        Self {
            threads: HashMap::new(),
            wall: [0.0; COUNTED_PARTS],
            last_round: Instant::now(),
            last_look: None,
            since: (tsc(), Instant::now(), FRAMES.load(Relaxed)),
            query,
        }
    }

    /// One round: the time since the last booked to `part`, and each
    /// thread's cycles since.
    fn round(&mut self, part: usize) {
        let now = Instant::now();
        self.wall[part] += now.duration_since(self.last_round).as_secs_f64();
        self.last_round = now;
        if self.last_look.is_none_or(|t| now.duration_since(t) >= LOOK) {
            self.look();
            self.last_look = Some(now);
        }
        for c in self.threads.values_mut() {
            let mut cycles = 0u64;
            // SAFETY: our handle and value.
            if unsafe { QueryThreadCycleTime(c.handle, &mut cycles) } != 0 {
                c.by_part[part] += cycles.saturating_sub(c.cycles);
                c.cycles = cycles;
            }
        }
    }

    /// Adds the process's threads not counted yet.
    fn look(&mut self) {
        // SAFETY: plain queries; our structure with its size set; the
        // snapshot closed here.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return;
            }
            let pid = GetCurrentProcessId();
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more {
                let tid = entry.th32ThreadID;
                if entry.th32OwnerProcessID == pid && !self.threads.contains_key(&tid) {
                    let handle = OpenThread(THREAD_QUERY_INFORMATION, 0, tid);
                    if !handle.is_null() {
                        let mut cycles = 0u64;
                        QueryThreadCycleTime(handle, &mut cycles);
                        self.threads.insert(tid, Counted { handle, cycles, by_part: [0; COUNTED_PARTS], label: None });
                    }
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
        }
    }

    /// The report's lines: the parts' wall time and the busy hardware
    /// threads in each, then CPU ms per frame by group and by thread.
    fn report(&mut self, title: (usize, usize), modules: &mut HashMap<usize, String>) {
        let now = (tsc(), Instant::now(), FRAMES.load(Relaxed));
        let seconds = now.1.duration_since(self.since.1).as_secs_f64().max(1e-3);
        let frames = now.2.saturating_sub(self.since.2).max(1) as f64;
        let hz = now.0.saturating_sub(self.since.0) as f64 / seconds;
        self.since = now;
        let wall = std::mem::replace(&mut self.wall, [0.0; COUNTED_PARTS]);
        let ms = |cycles: u64| 1000.0 * cycles as f64 / hz / frames;
        let query = self.query;
        // (label, group, ms per frame by part)
        let mut rows: Vec<(String, String, [f64; COUNTED_PARTS])> = Vec::new();
        for (&tid, c) in &mut self.threads {
            let by = std::mem::replace(&mut c.by_part, [0; COUNTED_PARTS]);
            if by.iter().all(|&v| v == 0) {
                continue;
            }
            let (label, group) = c.label.get_or_insert_with(|| thread_label(tid, c.handle, title, query, modules)).clone();
            rows.push((label, group, std::array::from_fn(|k| ms(by[k]))));
        }
        // Shown: between frames, phase 62, workers in tasks, no task, phase 64.
        const SHOWN: [usize; 5] = [BETWEEN_FRAMES as usize, IN_62 as usize, AFTER_62 as usize, AFTER_62_NO_TASK as usize, IN_64 as usize];
        let split = |v: &[f64; COUNTED_PARTS]| SHOWN.iter().map(|&k| format!("{:.2}", v[k])).collect::<Vec<_>>().join("/");
        let total = |v: &[f64; COUNTED_PARTS]| v.iter().sum::<f64>();
        let wall_ms: [f64; COUNTED_PARTS] = std::array::from_fn(|k| 1000.0 * wall[k] / frames);
        let mut cpu = [0.0f64; COUNTED_PARTS];
        for (_, _, v) in &rows {
            for k in 0..COUNTED_PARTS {
                cpu[k] += v[k];
            }
        }
        let busy = SHOWN.iter().map(|&k| format!("{:.1}", cpu[k] / wall_ms[k].max(1e-6))).collect::<Vec<_>>().join("/");
        tracing::info!(
            "CPU by thread (LARP_SAMPLE_RECORDERS=all): {frames:.0} frames in {seconds:.1} s, {:.2} ms a frame; wall ms per frame \
             by the render thread's part (between frames/phase 62/workers in tasks/no task/phase 64): {}; all threads {:.1} ms \
             CPU per frame = {:.1} hardware threads busy, by part: {busy}",
            1000.0 * seconds / frames,
            split(&wall_ms),
            total(&cpu),
            total(&cpu) / (1000.0 * seconds / frames)
        );
        let mut groups: HashMap<String, (usize, [f64; COUNTED_PARTS])> = HashMap::new();
        for (_, group, v) in &rows {
            let g = groups.entry(group.clone()).or_insert((0, [0.0; COUNTED_PARTS]));
            g.0 += 1;
            for k in 0..COUNTED_PARTS {
                g.1[k] += v[k];
            }
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_by(|a, b| total(&b.1.1).total_cmp(&total(&a.1.1)));
        let line = groups
            .iter()
            .take(16)
            .map(|(g, (n, v))| format!("{g} x{n} {:.2} ({})", total(v), split(v)))
            .collect::<Vec<_>>()
            .join("; ");
        tracing::info!("CPU by thread group, ms per frame (between frames/phase 62/workers in tasks/no task/phase 64): {line}");
        rows.sort_by(|a, b| total(&b.2).total_cmp(&total(&a.2)));
        let line = rows
            .iter()
            .take(32)
            .map(|(label, _, v)| format!("{label} {:.2} ({})", total(v), split(v)))
            .collect::<Vec<_>>()
            .join("; ");
        tracing::info!("CPU by thread, ms per frame (between frames/phase 62/workers in tasks/no task/phase 64): {line}");
        // Each listed thread's scheduling priority now (a recording thread's
        // changes per task: read as a snapshot).
        let by_label: HashMap<&str, i32> = self
            .threads
            .values()
            .filter_map(|c| {
                let (label, _) = c.label.as_ref()?;
                // SAFETY: our handle, opened with query rights.
                Some((label.as_str(), unsafe { GetThreadPriority(c.handle) }))
            })
            .collect();
        let line = rows
            .iter()
            .take(32)
            .map(|(label, _, _)| format!("{label} {}", by_label.get(label.as_str()).copied().unwrap_or(i32::MIN)))
            .collect::<Vec<_>>()
            .join("; ");
        tracing::info!("CPU by thread, scheduling priority now: {line}");
    }
}

/// A thread's description, if it has one.
fn description(handle: HANDLE) -> String {
    let mut name = String::new();
    if handle.is_null() {
        return name;
    }
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: our handle; the description is a NUL-ended string the call
    // allocates with LocalAlloc, freed here.
    unsafe {
        if GetThreadDescription(handle, &mut text) >= 0 && !text.is_null() {
            let len = (0..).take_while(|&k| *text.add(k) != 0).count();
            name = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
        }
    }
    name
}

/// A counted thread's name and group: a slot's by its role, another by its
/// description or else by the module it started in.
fn thread_label(
    tid: u32,
    handle: HANDLE,
    title: (usize, usize),
    query: Option<QueryInformation>,
    modules: &mut HashMap<usize, String>,
) -> (String, String) {
    if let Some(i) = SLOTS.iter().position(|s| s.tid.load(Relaxed) == tid as usize && s.role.load(Relaxed) != XLATE) {
        let group = match SLOTS[i].role.load(Relaxed) {
            WORKER => "recording threads",
            RENDER => "render thread",
            SUBMIT => "submit thread",
            _ => "other title threads",
        };
        return (label_of(i, handle, title), group.into());
    }
    let name = description(handle);
    if !name.is_empty() {
        let group = name.trim_end_matches(|c: char| c.is_ascii_digit() || matches!(c, '-' | '_' | ' ' | '#'));
        return (format!("\"{name}\" {tid}"), format!("\"{group}\""));
    }
    let mut start = 0usize;
    if let Some(query) = query {
        // SAFETY: our handle and value of the class's size.
        unsafe { query(handle, START_ADDRESS, (&raw mut start).cast(), size_of::<usize>() as u32, std::ptr::null_mut()) };
    }
    let module = if start == 0 { "?".to_owned() } else { module_of(start, modules) };
    (format!("{module} thread {tid}"), format!("unnamed threads from {module}"))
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

/// The samples of `what` as a whole: running vs waiting, then by module
/// and by place (the top 30), running places apart from waits.
fn report_whole(
    what: &str,
    samples: &[Sample],
    exe: (usize, usize),
    title: (usize, usize),
    modules: &mut HashMap<usize, String>,
    names: &mut HashMap<usize, (String, usize)>,
    lines: &mut HashMap<usize, String>,
) {
    let n = samples.len() as f64;
    let mut by_module: HashMap<String, u64> = HashMap::new();
    let mut by_line: HashMap<String, u64> = HashMap::new();
    let mut ran: HashMap<String, u64> = HashMap::new();
    let mut waited: HashMap<String, u64> = HashMap::new();
    for s in samples {
        let (module, place) = place_of(s, exe, title, modules, names);
        *by_module.entry(module).or_default() += 1;
        if waiting(s, exe, title, names) {
            *waited.entry(place).or_default() += 1;
        } else {
            if (exe.0..exe.1).contains(&s.rip) {
                let line = line_of(s.rip, lines);
                *by_line.entry(format!("{place} @ {line}")).or_default() += 1;
            }
            *ran.entry(place).or_default() += 1;
        }
    }
    let sorted = |map: &HashMap<String, u64>, top: usize| {
        let mut v: Vec<_> = map.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        v.into_iter().take(top).map(|(name, c)| format!("{name} {:.1}%", 100.0 * *c as f64 / n)).collect::<Vec<_>>().join("; ")
    };
    let running = ran.values().sum::<u64>() as f64;
    tracing::info!(
        "{what} sampled as a whole: {} samples, running {:.1}%; by module: {}",
        samples.len(),
        100.0 * running / n.max(1.0),
        sorted(&by_module, 8)
    );
    tracing::info!("{what} sampled as a whole, running in (% of all samples): {}", sorted(&ran, 30));
    tracing::info!("{what} sampled as a whole, waiting in (% of all samples): {}", sorted(&waited, 8));
    tracing::info!("{what} sampled as a whole, vodka.exe by source line (% of all samples): {}", sorted(&by_line, 60));
}

/// The source line `rip` is on (`file:line`, the file's name only; inlined
/// code gives the inlined function's line), from the build's PDB.
fn line_of(rip: usize, lines: &mut HashMap<usize, String>) -> String {
    lines
        .entry(rip)
        .or_insert_with(|| {
            let mut line: IMAGEHLP_LINEW64 = unsafe { std::mem::zeroed() };
            line.SizeOfStruct = size_of::<IMAGEHLP_LINEW64>() as u32;
            let mut displacement = 0u32;
            // SAFETY: the symbol engine is used by the sampler's thread only; our structure with its size set; the
            // file name it returns points into the engine's memory and is copied at once.
            unsafe {
                if SymGetLineFromAddrW64(GetCurrentProcess(), rip as u64, &mut displacement, &mut line) == 0
                    || line.FileName.is_null()
                {
                    return "?".into();
                }
                let len = (0..).take_while(|&k| *line.FileName.add(k) != 0).count();
                let file = String::from_utf16_lossy(std::slice::from_raw_parts(line.FileName, len));
                let short = file.rsplit(['\\', '/']).next().unwrap_or(&file).to_owned();
                format!("{short}:{}", line.LineNumber)
            }
        })
        .clone()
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
    let name = description(handle);
    let start = slot.start.load(Relaxed);
    let at = if (title.0..title.1).contains(&start) {
        format!("title+{:#x}", start - title.0)
    } else {
        format!("{start:#x}")
    };
    let tid = slot.tid.load(Relaxed);
    if name.is_empty() { format!("{role} {tid} ({at})") } else { format!("{role} {tid} \"{name}\" ({at})") }
}

/// The title threads and the recording threads outside a task sampled in
/// turn (`all`): per thread, how often it ran (not in a host wait), where,
/// where between frames, and where it waited.
fn report_turns(
    samples: &[Sample],
    handles: &[HANDLE; MOST],
    exe: (usize, usize),
    title: (usize, usize),
    labels: &mut HashMap<usize, String>,
    modules: &mut HashMap<usize, String>,
    names: &mut HashMap<usize, (String, usize)>,
) {
    #[derive(Default)]
    struct Of {
        n: u64,
        running: u64,
        ran: HashMap<String, u64>,
        ran_between: HashMap<String, u64>,
        waited: HashMap<String, u64>,
    }
    let mut per: HashMap<usize, Of> = HashMap::new();
    for s in samples.iter().filter(|s| s.role == OTHER || s.role == OUT_OF_TASK) {
        let of = per.entry(usize::from(s.slot)).or_default();
        of.n += 1;
        let (_, place) = place_of(s, exe, title, modules, names);
        if waiting(s, exe, title, names) {
            *of.waited.entry(place).or_default() += 1;
        } else {
            of.running += 1;
            if s.part == BETWEEN_FRAMES {
                *of.ran_between.entry(place.clone()).or_default() += 1;
            }
            *of.ran.entry(place).or_default() += 1;
        }
    }
    if per.is_empty() {
        return;
    }
    let top = |map: &HashMap<String, u64>, k: usize| {
        let total = map.values().sum::<u64>().max(1) as f64;
        let mut v: Vec<_> = map.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        v.into_iter().take(k).map(|(name, c)| format!("{name} {:.1}%", 100.0 * *c as f64 / total)).collect::<Vec<_>>().join("; ")
    };
    let mut order: Vec<(usize, &Of)> = per.iter().map(|(&i, of)| (i, of)).collect();
    order.sort_by(|a, b| b.1.running.cmp(&a.1.running));
    tracing::info!(
        "title threads sampled in turn (LARP_SAMPLE_RECORDERS=all): {} threads, {} samples ({} title threads without a slot)",
        per.len(),
        per.values().map(|of| of.n).sum::<u64>(),
        FULL.load(Relaxed)
    );
    for (i, of) in order.iter().take(10).filter(|(_, of)| of.running > 0) {
        let label = labels.entry(*i).or_insert_with(|| label_of(*i, handles[*i], title)).clone();
        tracing::info!(
            "sampled in turn, {label}: {} samples, running {:.0}%; running in: {}; running between frames in: {}; waiting in: {}",
            of.n,
            100.0 * of.running as f64 / of.n as f64,
            top(&of.ran, 12),
            top(&of.ran_between, 6),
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
