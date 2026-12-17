# KNOBI fork: performance findings and open work

State: 2026-12-16, branch `fork` at `b8b77e9` (upstream v0.7.6 = `0f331e0` + our commits).
Written so that several agents can work on separate leads at the same time. Each lead in
[section 8](#8-open-leads-as-agent-tasks) is a self-contained task card.

Goal of the user: **60 stable real fps with good 1% lows**, as little upscaling as possible,
on the user's PC (below). Today: ~51–55 fps in the dense city through the launcher (release `651c9b6`), sometimes 60;
~52 fps with the Tracy build at `5baedb5` (profiler costs ~5–10 fps).

**Read [section 4.5](#45-the-frame-as-one-chain-cpu-and-gpu-in-lockstep) first:** the title runs CPU recording and GPU in
lockstep (phase 64 = render thread waits for the GPU to finish the frame it just presented), so "GPU 74% busy" does not
mean CPU-bound, and both the recording chain and the GPU work per frame set the frame time.

---

## 0. Rules for agents working from this file

- **Branches:** `main` mirrors upstream (`upstream` = skuza-oss/vodka, push disabled). Our work is on
  `fork` (private remote `origin` = RealKnoblauchbrot/vodka). Make your own branch or worktree from
  `fork` for your task (`git worktree add ..\vodka-<task> -b <task> fork`). Push only when the user asks.
- **Builds are expensive:** fat LTO, ~4–5 min for the Tracy build, ~10 min for the release package.
  A shader-translator change (`crates/larp-shader/**`, `crates/larp-gpu/src/shader_cache.rs`) changes
  the shader cache key: ~14 min of recompiling at the next game start. Ask the user before that.
- **One build hand-off at a time.** The user tests from `target\tracy\vodka.exe` (Tracy) and installs
  releases from `dist\VODKA-Setup.exe`. Two agents writing `target\tracy` at once break each other.
  In a worktree, use its own target dir and tell the user which exe to run.
- **Measure before and after** with the same tool and the same spot ([section 2](#2-how-to-measure)).
  Route, time of day and NPC density change FPS by several fps; 1% lows are noisy.
- **Never** run or build code from third-party forks (see section 9). Never post to upstream GitHub
  issues without the user's explicit OK.
- Commit messages end with the attribution line the session gives you.

---

## 1. Setup

| | |
|---|---|
| GPU | AMD Radeon RX 9070 XT (RDNA 4, 16 GB, device 0x7550), driver 32.0.32029.2010. No NVIDIA: DLSS, Reflex, MFG do not apply; FSR/XeSS only. |
| CPU | Ryzen 5 7600X3D, 6 cores / **12 threads (SMT on, confirmed in logs)** |
| OS | Windows 11 Pro, German locale (HRESULT texts in German) |
| Title | id `7952987A`, one supported build (`KNOWN_BLAKE3` b99f876b… in `crates/larp-hle/src/joinwake.rs`) |
| Console profile | **Series S** (decided: stay on S for now) |
| Output / render | 2560x1440 output, FSR Quality → render 1712x960 |
| Launcher config | `%APPDATA%\app.skuza.vodka\launcher-config.json` (data, cache, bindings, resolution, console, launch options) |
| Installed game exe | `%LOCALAPPDATA%\VODKA\vodka.exe` (with runtimes and mods); the launcher always starts this one |

### Our commits on `fork` (top first)

| Commit | What |
|---|---|
| `b8b77e9` | Opt-in `LARP_GLOBAL_TABLE_LOCK=block` (a lock per global block; warns if two blocks share a table or nest); `profile.ps1 -TableLock block` |
| `5baedb5` | Unused placeholder host lists go to the idle pool instead of being destroyed; counters for host list drops and global table waits (same block / other block / nested) |
| `ac5e097` | Address tables `TARGETS_AT`/`ADDRESSED` Mutex→RwLock; `texevents::left` lookup only in diagnostics builds; Tracy zones around the global table lock |
| `651c9b6` | Unkept host lists dropped on thread `larp-list-reaper`; shape hash once per view, 2 words/round, thread cache before global index |
| `0bbc554`, `2a9c9da` | `LARP_SAMPLE_RECORDERS` sampler (v1, v2) |
| `8d44e07` | Port of vodka-rdna #79: opt-in `LARP_JOIN_WAKE`, `LARP_WAIT_SPIN_US` |
| `1ba4594` | KNOBI marks (`KNOBI <commit>` in caption, F9 overlay, log, launcher; launcher refuses official updates) |
| `c5dac15` | Tracy sampling / context switches / system tracing compiled in (local only; upstream keeps them off for Wine) |
| `5a0117f` | Card-zone timestamp heap pool (removed profiler-only cost from list reset) |
| `57969ef` | `LARP_INDIRECT_PROBE` (indirect dispatch group-count readback) |
| `07ca4e3` | Tracy zones: BVH build, list reset/close, allocators |

---

## 2. How to measure

### Launch

`.\.local\profile.ps1` (untracked, git-excluded) starts `target\tracy\vodka.exe` **with exactly the
launcher's settings** (reads `launcher-config.json`; same data/saves, cache, bindings, resolution,
console, mods). Differences on purpose: Tracy exe, F9 overlay on, log file, card times.

| Flag | Effect |
|---|---|
| `-NoCardTimes` | no `LARP_CARD_TIMES` log (GPU timestamps still run while Tracy is connected) |
| `-SampleRecorders` | `LARP_SAMPLE_RECORDERS=1`: in-process sampler of the title's recording threads, log every 10 s |
| `-GpuCrashDetails` | `LARP_D3D12_DRED=hw` (also a workaround for the loading-screen hang, section 7) |
| `-SubrenderWorkers N` | title recording threads (default 6; 5 keeps the title's async compute on) |
| `-JoinWake report\|1\|all`, `-WaitSpinUs N` | #79 port options |
| `-IndirectProbe <hash,...>` | group counts of indirect dispatches of those shaders |
| `-ShaderProfiles <spec>`, `-ShaderSave` | `LARP_SHADER_PROFILES`, `LARP_SHADER_SAVE` → `.local\shader-save` |
| `-Console`, `-Resolution`, `-OwnData` | overrides; `-OwnData` uses the old `%LOCALAPPDATA%\larp\data` |
| `-Fine` | `LARP_TRACY_FINE=1`: per-call zones (very heavy) |

Standard A/B run: `.\.local\profile.ps1 -NoCardTimes -SampleRecorders`, dense city spot,
~1 min standing in a crowded area, ~1 min walking. Traces go to `DEBUG\traces\<name>.tracy`.

### Where data lands

- Logs: `%LOCALAPPDATA%\larp\logs\<yyyymmdd-hhmmss>.log` (newest = last run). VODKA refuses log files inside the repo.
- Crashes: `<data>\7952987A\crashes.log`; launcher log `%APPDATA%\app.skuza.vodka\logs\launcher.log`.
- Tracy 0.14.1: `.local\tracy\tracy-profiler.exe`, `.local\tracy\tracy-csvexport.exe`.
- Aggregates of `fix1.tracy`: `.local\perfdata\fix1_zones.csv`, `fix1_zones_self.csv`.

### Tracy export cheatsheet

Zone names contain commas: always use `-s '|'`.

```
X=.local/tracy/tracy-csvexport.exe
$X -s '|' T.tracy            # per zone totals (name|src_file|src_line|total_ns|total_perc|counts|mean_ns|min_ns|max_ns|std_ns)
$X -s '|' -e T.tracy         # same, self time
$X -s '|' -u -f "<zone>" T.tracy   # per event: name|src_file|src_line|ns_since_start|exec_time_ns|thread|value
$X -s '|' -g T.tracy         # GPU zones: name|src_file|start|duration
$X -m T.tracy                # messages
```

Frames: count events of zone `the title's present` (`-u -c -f "the title's present"`). Title phases are zones
`title records phase <n>[: name]`. Per-event exports can be hundreds of MB: stream them.

### Cost map (all measurements in one sortable page)

`python .local\perftools\costmap.py` writes `.local\perfdata\costmap.html` (search, sort, filter by category; each row
names its run, build and whether it is measured or inferred; source links open VS Code at the file and line) and
`costmap.csv` for Excel. It collects Tracy zones (with their source lines), title phases and GPU zones from `thin1`,
CPU by thread, translator functions/lines, the heap feed meter and sampler v3 places from the logs named in its
`SOURCES`; update those after new runs.

### The recording-thread sampler (`crates/larp-gpu/src/recsample.rs`)

Every ~1 ms it suspends each title recording thread that is inside a task (`lpt_exec_task` in
`apps/larp/src/subrender.rs`), reads RIP, copies 4 KiB of stack, resumes. Every 10 s it logs:
`recording threads sampled: ... by module`, `vodka.exe by function` (PDB symbols),
`host modules by function`, `host calls by caller` (wait/kernel samples with up to two vodka.exe
callers and one title return address, found by scanning the stack copy; stale frames can appear, e.g.
`RawVec::grow_one` in a chain is usually noise), `title by 256-byte block`.
Weight reports by their sample count when adding them up.

---

## 3. Latest numbers (dense city, night, Tracy build `651c9b6`, `-NoCardTimes -SampleRecorders`)

| | Value |
|---|---|
| Avg FPS (city window) | 49.1 (launcher release without Tracy: 51–55, sometimes 60) |
| Median frame | 19.6 ms; p99 34.8 ms; 1% low ~24 fps |
| GPU busy | ~74% of wall time → GPU alone would allow ~66 fps |
| Title recording threads | 6 threads, ~56 ms thread time per frame in `title records phase` zones |
| Hitches > 65 ms | only while loading/spawning/teleporting (BVH/translation wait, section 8 C) |

So: **CPU (recording) and GPU are both close to the limit.** 60 fps needs both a shorter recording
chain and ~2 ms less GPU work per frame, or a lower render resolution.

---

## 4. Where the CPU time goes

### 4.1 Inside the title's recording tasks (sampler, 109k samples, `0bbc554`/`651c9b6`)

> Note (2026-12-16, section 4.6): a stopping sampler cannot tell running from ready-but-preempted; the v4.1 cycle
> counters show the recording threads running only a minority of their task time, so "title" and "vodka.exe" shares
> below are shares of task *time*, not of CPU.

| Share | Where |
|---|---|
| ~42–44% | title code (flat: hottest 256-byte block 1.7%) |
| ~20% | vodka.exe |
| ~22% | `ntdll!ZwWaitForAlertByThreadId` (blocked on a lock/condvar/WaitOnAddress) |
| ~4.5% | `ntdll!ZwDelayExecution` (the title's `Sleep`) |
| ~1–5% | `win32u` (kernel graphics calls; was 5.2% before `651c9b6`) |
| ~2% | VCRUNTIME (memcpy etc.), ~1% AMD driver, ~0.6% D3D12Core |

Waits by caller (after `651c9b6`):

| Share | Wait | Owner |
|---|---|---|
| 4.6% | `Sleep` called by the title | title |
| 4.2% | Rust `Mutex::lock_contended` with a title return address (HLE export the title calls; exact export not identified) | ours |
| 4.1% | `GLOBAL_TABLE_LOCK` in `global_table_bound_gfx` (`apps/larp/src/hooks.rs`) | ours |
| 3.4% | plain waits from title code (task-graph dependencies, title+0x4dbd900 region) | title |
| 1.6% | `vodka::subrender::on_light_at_63b4` | ours (intended sync point) |
| 0.9% | `larp_gpu::draw::State::bind` lock | ours |

vodka.exe by function (after `651c9b6`): `descriptor::words_for` 1.9%, `descriptor::create_placed_srv` 1.4%,
`descriptor::shape_known` 1.2%, `larp_read_in_place_avx2_at` 1.0%, `tablefill::will_write` 0.7%,
`descriptor::placed_record` 0.6%, `heap_events::material_binding` 0.6%, `thin::bind_table` 0.5%,
`mi_theap_realloc_aligned` 0.5%, `HostHeap::make_from` 0.5%, `descriptor::view_at` 0.4%,
`mi_malloc_aligned` 0.4%, `object::add_ref` 0.3%, `rt::record_jobs` 0.2%.

### 4.2 Title phases (CPU ms per frame, whole `fix1.tracy` incl. loading; zone `title records phase <n>`)

| ms/frame | Phase | | ms/frame | Phase |
|---|---|---|---|---|
| 5.25 | 78 (max 468 ms: contains BVH builds) | | 1.58 | 14 |
| 4.57 | 1: lighting | | 1.55 | 83 |
| 3.52 | 21: paraboloid shadows | | 1.52 | 8 |
| 3.44 | 64: end of the frame's draws | | 1.50 | 76: g-buffer, trees |
| 3.34 | 11: scene, water | | 1.48 | 15: scene, post effects |
| 2.72 | 69: g-buffer, batch lod | | 1.42 | 13 |
| 2.61 | 65: g-buffer, depth prepass | | 1.17 | 84 |
| 2.43 | 67 | | 0.98 | 70: g-buffer, lod |
| 2.10 | 19: indirect lighting | | 0.95 | 58 |
| 2.09 | 30: hud | | 0.87 / 0.86 | 74: decals / 73: cutout |
| 2.09 | 36 | | 0.73 | 18: reflection map |

These are thread times on 6 parallel threads; the frame is limited by the longest dependency chain,
not the sum. Phase names come from `crates/larp-game` (subrender tables).

### 4.3 Other threads (ms per frame, `fix1.tracy`)

- Submission thread: `frame event wait` 5.2, `the title's ExecuteCommandLists` 4.9 (of it `execute_late: join the line` 4.1).
- `wait: the card (a fence)` 15.2 (frame latency wait, normal when GPU-near-bound).
- `list: reset` 193/frame × 32 µs = 6.2 ms (driver `Reset` 2.9 ms of it, 210 calls/frame).
- **Host list churn:** `host list made` 42.6/frame (16 µs each, on recording/translator threads) and
  `host list: dropped off the title's thread` 58.1/frame (165 µs each, now on the reaper thread). See lead A.
- DirectStorage: request/read/inflate up to ~17 ms/frame of its own threads while streaming.
- Shader translation / pipeline blobs: only after new areas load; worst frames 1 s.

### 4.4 Driving a car (`fix2.tracy`, 160–200 s, same area)

36.7 fps, 1% low 11.9, recording time 77.8 ms/frame instead of 54.2 (+43%); GPU still ~76% busy, so CPU-bound.
Growth is broad: phase 21 paraboloid shadows +2.9 ms, phase 78 +2.8, **phase 30 hud +2.6 (1.9 → 4.5 ms)**,
64 end of draws +1.9, 69 batch lod +1.5, 11 water +1.3, 67 +1.3, 14 +1.2, 8 +1.0, 65 depth prepass +1.0.
Other threads: DirectStorage inflate 4.1 → 10.9 ms/frame, BVH builds 3.3 → 6.4 per frame, host list drops
on the reaper 13 → 27 ms/frame, submission `execute_late: join the line` 5.5 → 7.8 ms/frame.

### 4.5 The frame as one chain: CPU and GPU in lockstep

> **Correction (end of 2026-12-16):** `fix1`, `fix2`, `fix4`, `lockA`, `lockB` all ran with the stopping sampler
> (`LARP_SAMPLE_RECORDERS`), which inflates phase 64. Without it (`thin1`, city 80–150 s, 3316 frames, `frames.py`):
> frame 21.1 ms = phase 62 0.68 + dispatch 0.15 + **worker window 16.4** (worker busy 77.8 ms/frame, 80% packed,
> longest task 8.8) + tail 0.78 + **phase 64 1.18 (median 0.23, p90 4.2)** + gap 1.94. So in the dense city the
> frame is mostly the recording window (CPU-bound, as lead K's A/B concluded); the GPU wait is small on average and
> matters in some frames only. The table and the lockstep bullets below describe sampler runs: shares and the
> mechanism hold, the phase 64 and GPU-idle sizes do not.

Per-frame split of the render thread's loop (Tracy: render thread = the one recording phases 62/64; scripts in
`.local\perfdata\frame-analysis\`, `frames.py`, `p64gpu.py`, `lockstep.py`, `idlesub.py`):

| ms per frame (mean) | `fix2` city 45–120 s | `fix4` 130–190 s | `fix2` driving 160–200 s |
|---|---|---|---|
| Frame | 20.4 | 20.7 | 27.2 |
| Phase 62 (render thread alone) | 0.6 | 0.7 | 0.8 |
| Worker window (first to last task of the 6 workers; 75% packed) | 11.8 | 12.4 | 16.0 |
| Tail: last worker task → phase 64 (render thread alone) | 1.7 | 1.6 | 2.2 |
| **Phase 64: render thread waits for the GPU** | **3.8** | **3.7** | **5.4** |
| Gap: phase 64 → next phase 62 (render thread alone) | 2.5 | 2.3 | 2.7 |

- The 6 recording threads work only in the worker window: **idle ~42% of every frame**. That is why 5 or 8 threads
  changed nothing (section 7). Inside the window the LPT packing is already tight: wave 1 (g-buffer phases, 78, 67, 19,
  36…) ends ~5.5 ms after the first task, wave 2 (21 paraboloid shadows, 11, 1 lighting, 30 hud, 13/14/15) ~3.4 ms
  later; no single phase gates the rest (78 is the longest task in ~1/3 of frames, ~7 ms).
- **Phase 64 is a wait for the GPU** to finish the frame just presented: in ~68% of frames it is > 2 ms, and those end
  0.24 ms (city) / 0.71 ms (driving) after the GPU finished `layer: the present's copy` (median). The title's present is
  posted as the workers finish; at that moment the GPU still has ~5–6 ms of the frame queued (busy 92% of it).
  So there is no CPU/GPU overlap across frames: frame ≈ recording chain + what the GPU has left + render thread alone.
- GPU per frame: 14.5 ms busy + 5.9 idle (`fix2`), 15.5 + 5.2 (`fix4`). Frame time correlates with GPU busy/frame
  (r = 0.43 `fix2`, 0.55 `fix4`) as much as with the CPU's phase 62 → present time (0.25 / 0.59): **both chains count.**
  Even with instant recording, frame ≈ GPU work + ~3 ms of render-thread-alone time ≈ 17.5–18.5 ms. A stable 60 needs
  ≲ 13 ms of GPU work per frame, or more overlap.
- **GPU idle by what the title's submit thread does** (`idlesub.py`): `fix2` 37% inside `execute_late: join the line`
  (the layer's submit step, before `submit: execute and signal`), 35% nothing submitted yet, ~22% frame event wait/present;
  `fix4` 50% / 45% / ~5% (= 12.7% and 11.3% of wall time). The submit step is the layer's serial work on one title thread:
  per list `steps of a list` (refreshes and copies of title memory), `small_send`, `submit: preludes`, host calls,
  texture/pieces/object sends (of it ~49 `host list made`/frame in `fix1`, gone since `5baedb5`). Every ms it holds a
  list is a ms the GPU may wait. (The ~7 ms/frame read off the ECL zone is only part of the submit thread's time in
  `ExecuteCommandLists`: `thin::submitted` runs before that zone opens and has none, ~11.6 ms/frame in `lockA`;
  lead K.)
- Wake chain after the GPU finishes a frame (`fix1`): fence thread wakes 0.16 ms, flights landed 0.24, render thread
  runs again 0.56 (median; p90 2.2).
- **The render thread hardly works (sampler v3, lead J; `lockA`, log `20261216-220920`, 35k samples/thread, city
  windows; Tracy `lockA` 110–180 s: frame 21.9, p62 0.7, window 13.2, tail 1.5, p64 3.8, gap 2.6 ms):**
  - Gap (between frames): **98% waiting**, `NtWaitForSingleObject <- title+0x4e4ba00` 82%, `<- title+0x56a00` 15%.
    Not released by the submit thread (phase 62 starts a median 2.0 ms after the submit thread's last call ends,
    10.5 ms after the present) nor by the GPU; floor ~1.5 ms (p10). It waits for another title thread, most likely
    the game's update thread. Unknown which: the samplers do not see it (lead J, next step).
  - Phase 64: 88% the fence wait (`fence_wait_detour <- title+0x1f6500` 54%, `<- title+0x56a00` 24%), 9% another
    `NtWaitForSingleObject <- title+0x56a00`, 3% `PeekMessage`.
  - Worker window: 82% waiting for the workers (`NtWaitForSingleObject <- title+0x2a4500` 74%), ~17% work.
  - After phase 62 with no worker in a task (dispatch + tail): 43% waits (`title+0x56a00` 24%,
    `heap_events::phase_submitting` 5%), 33% title code (`+0x4dbf600`, `+0x4e3b000`, `+0x4dbe700`), 22% vodka.exe
    (`larp_read_in_place_avx2_at` 12%).
  - Phase 62: vodka.exe 60% (`larp_read_in_place_avx2_at` 44%, `detile` 4%), title 20%.
  - So the render thread does only ~2–2.5 ms of its own work per frame; the rest of the chain is waits for the
    workers, the GPU and (gap) another title thread.
- **The title's submit thread is ~87% busy inside the layer** (v3): inside `ExecuteCommandLists` 86.8% of samples
  (~19 ms of 21.9), frame event wait 6.0%, outside the layer's calls 5.5% (`title+0x56a00` wait), present 1.7%.
  Inside ECL: ntdll 37% (mostly waits: `thin::Recording::wait_for_change` from `thin::submitted` 21% and from
  `boost_if_epoch` 5.5% = **~5 ms/frame waiting for the translation of lists the title already submitted**;
  `draw::State::bind` lock 2.8%), vodka.exe 41% (`draw::State::bind` 4.1%, `larp_read_in_place_avx2_at` 3.8%,
  `watch` drop 3.0%, `State::stage_lists` 2.8%, `Host::submit` 2.1%, `promoted_table_view_slot` 1.9%: translation it
  steals plus the submit step), AMD driver `amdxc64.dll` 11% (~2 ms/frame), win32u 5%, VCRUNTIME 4%, D3D12Core 3%.
  ~12–13 ms/frame of real CPU work on one thread: **the next serial limit** once recording gets faster (lead K).
  `lockB` (per-block table lock) gives the same split within 1 point.
- v3 costs: it suspends 8 threads ~1000×/s; city ran ~46–47 fps vs ~49 in `fix2`. Use v3 runs for shares, not FPS.
- Sampler aside (log `20261216-212410`): `ntdll!NtSetInformationThread` 1.5% of task time = the per-task priority
  boost/restore of the critical-path boost (`apps/larp/src/subrender.rs`, `boost_current_thread_priority`).

### 4.6 CPU budget by thread (sampler v4.1 cpu mode, no stops)

Source (all numbers below unless said otherwise): log `20261216-233028` (2026-12-16 22:30–22:33 UTC), run
`.\.local\profile.ps1 -Bin ..\vodka-sampler3\target\tracy -NoCardTimes -NoProfiler -SampleCpu`, build = sampler3
`cd95680` (now `c893e4e` in `fork`). **The log's mark reads `knobi="fe2875b"`, which is wrong for this exe:** the
worktree's `target\tracy` was seeded from the main one, so its `larp` build script (`apps/larp/build.rs`, `git -C
<CARGO_MANIFEST_DIR>/../..`, path baked in at compile time) runs git in the *main* worktree, whose HEAD was `fe2875b`
when the exe was linked at 23:14 (checked: `target\tracy\build\larp-*\output` of the worktree holds main-worktree
paths and `KNOBI_COMMIT=fe2875b`). It is the right build: the log has 36 `CPU by thread` lines. Analysis:
`python .local\perfdata\frame-analysis\agg41.py <log>` (city windows: ≥ 3000 draws, ≤ 59 fps; 5139 frames, ~22:31:50–
22:33:40) and `win41.py <log>` (per 10-s window). Measured = counters/clock; inferred = marked.

- **Frame (measured):** 21.41 ms (46.1 fps, 7120 draws/frame; fit over the 22 5-s lines: 20.76 ms at 6000 draws,
  21.68 at 7000, same as `thin1`'s 20.9/21.3). Render thread's parts: gap 2.74 / phase 62 0.87 / **worker window
  12.20** / after 62 without a task 2.05 / **phase 64 3.55** ms. (Compare `thin1`, Tracy connected: window 16.4,
  phase 64 1.18. Without the profiler the window is ~4 ms shorter and phase 64 / gap / no-task longer, frame the same.
  Whether the cpu mode itself still inflates phase 64 is open: it stops no thread, its own thread costs 1.6 ms CPU per
  frame.)
- **Is the CPU full? Yes (measured).** All threads together: **224 ms CPU per frame = 10.5 of 12 logical CPUs busy
  on average over the whole frame.** By part (weighted over the windows): gap 8.5, phase 62 7.6, **worker window 12.6**,
  no task 9.3, phase 64 6.1. The 12.6 > 12 is the booking lag (a thread's counter grows at context switches/ticks, so
  ~1 ms of cycles lands in the next part; totals are exact, short parts are noisy: per-window gap 5–15, phase 62 3–21);
  read it as **"saturated in the worker window"** (inferred from > 11 in every window). With SMT, 12 busy logical CPUs
  = 6 cores with both siblings busy.
- **Who uses it (measured, ms CPU per frame, total = gap/p62/window/no task/p64):**

  | Group | ms/frame | gap / p62 / window / no task / p64 | busy in gap |
  |---|---|---|---|
  | other title threads (x37; job pool etc., **heap feed runs here**) | **109.7** | 12.2 / 3.5 / 76.7 / 8.6 / 8.8 | 4.5 |
  | translators `larp-list-*` (x6) | **56.6** | 5.9 / 1.6 / 36.2 / 5.6 / 7.4 | 2.2 |
  | title recording threads (x6, in and out of tasks) | 27.2 | 1.5 / 0.5 / 21.5 / 2.2 / 1.5 | 0.6 |
  | submit thread | 11.3 | 1.4 / 0.4 / 7.3 / 0.9 / 1.3 | 0.5 |
  | audio (`larp-apu` x3, XMA x2, `larp-dsp`) | 7.2 | | |
  | render thread | 3.6 | 0.4 / 0.1 / 2.1 / 0.5 / 0.5 | 0.2 |
  | DirectStorage (x4), `larp-land`, `larp-relay`, sampler, input, rest | ~7.5 | | |

  Per thread: the submit thread is the single busiest (11.3); next 13 title threads with 5–11 ms each (top six
  10–11 ms, 7–8 ms of it in the window), then the six translators 8.7–10.7 each; each recording thread only 3.8–5.7.
- **Between frames (measured):** ~8.5 logical CPUs busy; the title's other threads 12.2 ms of the gap's CPU (4.5
  hardware threads), translators 5.9 (2.2), submit 1.4. So the gap is not idle: the title's job threads and our
  translators run through it (the render thread itself waits there, section 4.5).
- **The recording threads run little of their task time (inferred).** 21.5 ms CPU in a 12.2 ms window over 6
  threads = 1.8 threads running on average, while Tracy shows them in tasks ~80% of the window (`thin1`: 77.8 ms
  in tasks per frame). Waits in tasks were ~31% of the stopping sampler's samples (section 4.1), so a good part of
  the rest is **ready but not running: preempted by the title's job threads and our translators.** The stopping
  samplers cannot see that (a preempted thread's RIP is in title or vodka code), so section 4.1's "title 42–44%"
  includes time the thread did not run. This explains lead K's A/B: priority moves the CPU between translators and
  recording threads, it does not add any.
- **VODKA's own CPU per frame, ranked:**
  1. translators `larp-list-*` **56.6 ms** (measured; 25% of all CPU; ~8 µs per draw at 7100 draws). No profile of
     these threads yet: they have no Tracy zones and no sampler covered them.
  2. submit thread **11.3 ms** (measured; ~95% inside the layer by v3).
  3. the layer's share of the recording threads: ~20–25% (v2 sampler) of 27.2 = **~6 ms** (inferred).
  4. heap feed on the title's job threads: **≤ ~4.7 ms** (measured 2026-12-17, below). *Corrected:* this line first
     read "~20–35 ms (inferred from v4's 35–50% of 7 job threads' samples)"; the meter counts every call directly and
     wins. Why v4's shares were so high is not settled (v4's slow-stop rounds, section 8 J, may have biased them).
  5. audio emulation 7.2 ms (measured; not a frame-path target), DirectStorage ~2.7.

#### 4.6.1 Translators and heap feed measured (meter build, 2026-12-17)

Source: log `20261217-002819` (2026-12-16 23:28–23:30 UTC; city windows 23:29:37–23:30:33, ~4460 frames, 20.3 ms,
~6000 draws/frame; short run), `.\.local\profile.ps1 -NoCardTimes -NoProfiler -SampleXlate -HeapfeedMeter`, build
`target	racy` mark `knobi="01949fd+dirty"` = the code of `b4caa29` (committed right after the build). Scripts:
`python .local\perfdatarame-analysisgg42.py <log> 35` and `agg41.py <log>`. `-SampleXlate` stops the six
translators every ~1 ms: **shares only, no timing** (this run's FPS/phase numbers are not comparable).

- **Heap feed (measured, `LARP_HEAPFEED_METER`, wall time inside = upper bound of CPU):** 6393 announcements and
  **29.7 MB per frame**; **3.26 ms/frame inside `heapfeed::written`** (cache write-backs 6129 calls 17.5 MB 2.45 ms,
  0.40 µs each; transient releases 93 calls 12.2 MB 0.76 ms, 8.2 µs each; rest ≤ 0.03 ms). The hooks' own parts
  (title function excluded): material bind 0.97 ms (4919 calls, 0.20 µs), draw packet 0.35 ms (incl. its
  write-back), cache write-back hook 0.14 ms beyond its `written`. **Total ≤ ~4.7 ms/frame, ~4% of the title
  threads' 109 ms.** Not the lever it looked like (section 8 J, v4 bullet, corrected).
- **Translators (measured CPU 52.8 ms/frame, `larp-list` group, same windows; 100k samples):** running 48.2% of
  samples, the rest parked waiting for work (`thin::start` idle wait 47.4%) or on the `draw::State::bind` mutex
  (3.3%). Running samples by module: vodka.exe 74%, **AMD driver `amdxc64.dll` 19% (~10 ms/frame**; the command
  recording itself; export names like `GetSettingsBlobsAll` are only the nearest export, no driver symbols), D3D12Core 3%.
  Top places (share of running samples → ms/frame of the 52.8, inferred: samples ∝ CPU):

  | Place | share | ms/frame |
  |---|---|---|
  | `draw::State::bind` (self) | 12.2% | **6.5** |
  | `draw::State::stage_lists` | 8.6% | **4.6** |
  | `draw::State::promoted_table_view_slot` | 6.7% | **3.5** |
  | `descriptor::stage::quick` | 3.1% | 1.6 |
  | `draw::State::promoted_bundle_slot` | 2.7% | 1.4 |
  | `draw::stand` closures 2/6 | 3.3% | 1.7 |
  | driver from `allocators::open` (`HostList::open_side`) | ~2.6% | ~1.4 |
  | `draw::readable`, `execute_indirect`, `stage::take_entry`, `list_entry`, `take_placed`, `Seen::ready` | ~10% | ~5.3 |

  So **bind + stage_lists + the promoted slots ≈ 16 ms/frame** of translator CPU: the per-draw core of
  translation (~0.9 µs self in `bind` per draw at ~7000 draws). That, not the heap feed, is the biggest cut target.
  These functions are large with much inlined: the next step is a line-level profile (sampler places by source
  line through the PDB) before changing code.
- **`bind`'s mutex (measured as a wait, located by reading code):** the waits `lock_contended <- draw::State::bind`
  are the once-per-frame heap pass in `view_shifts` (`crates/larp-gpu/src/draw.rs` ~l.6363, `WHOLE_PASS`):
  every translator reaching a list's first use while one runs the pass blocks until it ends. 3.3% of samples ×
  6 threads × 20.3 ms ≈ **~4 ms thread time per frame** (inferred), wait not CPU.
- **Priorities (measured snapshot, `CPU by thread, scheduling priority now`):** title job threads **+1**
  (ABOVE_NORMAL), translators **0**, recording threads 0 outside tasks (+1 inside, `LARP_SUBRENDER_BOOST_PRIORITY`),
  render thread +1, the title's submit thread **15** (TIME_CRITICAL, the title's own request: the cap keeps ≥ 15).
  The +1 is VODKA's cap on the title's requests (`crates/larp-hle/src/modules/placement.rs` `title_priority_max`:
  +1 on ≤ 12 logical CPUs, `LARP_TITLE_PRIORITY_MAX=<n>|off`). **Inferred:** the title's job pool (109 ms CPU/frame)
  always outranks our translators and ties with the recording threads in tasks, which fits section 4.6's starved
  recording threads. Cheap A/B, no rebuild: `LARP_TITLE_PRIORITY_MAX=0` (`profile.ps1 -TitlePriorityMax 0`); done,
  4.6.2.

#### 4.6.2 A/B: title job threads at NORMAL (`LARP_TITLE_PRIORITY_MAX=0`), 2026-12-17

Source: A = log `20261217-004220` (default cap +1), B = log `20261217-004645` (cap 0; the first B try, log
`20261217-004634`, crashed 2 s into boot, below); both `.\.local\profile.ps1 -NoCardTimes -NoProfiler -SampleCpu
[-TitlePriorityMax 0]`, same build (`knobi="01949fd+dirty"` = code of `b4caa29`), same city spot, ~3 min each, no
stopping sampler. Scripts: `agg41.py`, `win41.py`, `fitdraws.py` (new: ms/frame fitted against draws/frame over the
5-s log lines). All measured.

| | A: cap +1 (default) | B: cap 0 |
|---|---|---|
| Frames analysed / mean fps / mean draws | 8437 / 46.8 / 6458 | 5910 / 44.7 / 6535 |
| Fitted ms/frame at 5500 / 6500 / 7500 draws | **19.7 / 21.5 / 23.2** | 20.9 / 22.3 / 23.8 |
| 99th percentile frame (mean of 5-s lines) | 32.9 ms | 28.7 ms |
| Render thread: gap / p62 / **worker window** / no task / p64 (ms) | 3.31 / 0.38 / **13.10** / 1.62 / 2.93 | **10.75** / 0.67 / **7.99** / 1.56 / 1.03 |
| CPU all threads (busy logical CPUs) | 225.7 ms (10.6) | 223.9 ms (10.2) |
| Title job threads CPU (of it in the gap) | 113.7 (13.9) | 116.7 (**67.9**) |
| Translators / recording threads / submit | 55.1 / 26.3 / 10.7 | 53.3 / 24.8 / 7.6 |

- With the title's job threads at NORMAL the recording threads get the CPU: **worker window 13.1 → 8.0 ms**. But
  the job threads' work moves out of the window into the gap (13.9 → 67.9 ms of their CPU there), and the render
  thread waits for it: **gap 3.3 → 10.8 ms**. Frame ~1 ms/frame slower at equal draws (~−2 fps), 99th percentile
  a bit better. Total CPU unchanged.
- **Reading (inferred):** the gap's wait (section 4.5: `NtWaitForSingleObject <- title+0x4e4ba00`) is for the title's
  job-pool work (the next frame's update/simulation), which by default overlaps the recording window. Priority only
  chooses which of the two chains waits; the CPU (≈ 224 ms per frame on 12 logical CPUs) is the limit. Confirms
  lead K's conclusion with the title's own threads: **only less CPU work per frame helps**, and the only part of it
  VODKA controls is its own (translators ~55 ms, submit ~11, heap feed ≤ 5, layer share of recording ~6).
- **Crash on the first B try (log `20261217-004634`, `crashes.log` unix time 1797464798 = 23:46:38 UTC):**
  `unhandled exception 0x80000003` (breakpoint, likely a title assert) at `larp-image-…dll+0x31f50`, on a title
  thread (stack bottom `title+0x2215eca`, the common start routine), 2 s into boot. First of its kind in
  `crashes.log`. Possibly the lower cap changes boot timing (inferred, n = 1). **Kept the default +1.**

#### 4.6.3 Translators by source line (2026-12-17)

Source: log `20261217-010109` (2026-12-17 00:01–00:06 UTC, 58 city windows, 6908 draws/frame, 368k translator
samples), `.\.local\profile.ps1 -NoCardTimes -NoProfiler -SampleXlate`, build `knobi="89dfa2e"` (line report added
there). Script: `python .local\perfdatarame-analysisgg42.py <log> 30`. Shares measured; ms/frame = share ×
the translators' 58.7 ms CPU (inferred: samples ∝ CPU; this run stops the translators, its FPS is not comparable).

- Function shares repeat 4.6.1 within 0.1 point (bind 12.2%, stage_lists 8.5%, promoted_table_view_slot 6.7%).
- **The line profile is flat.** One concentrated place: `stage_lists` @ `draw.rs:9165`, **5.0% of running samples
  ≈ 2.95 ms/frame**: the call `self.try_stand(... state.stand(...))`, i.e. the inlined rebuild of a descriptor
  table's standing list (`State::stand`, `draw.rs` ~l.9425) when the list of the table does not stand for this host
  list / live serial / heap / table writes. With its closures (`stand::closure$2` @ 9484 = `bind_record`, reading the
  title's 32-byte descriptor records, 1.1 ms; `closure$6` @ 9697/9703 = per-entry `work`, 0.55 ms) **`stand` ≈ 4.5–5
  ms/frame**. Every other line ≤ 1.7% (≤ 1 ms): `promoted_bundle_slot` @ 8500 (`finish_bundle`) 1.0 ms,
  `promoted_table_view_slot` @ 8789 (`stage::take`) 0.7 / @ 8682 0.6, `execute_indirect` @ 11124 0.7, `bind`
  spread over ~15 lines of 0.15–0.65 ms each, `descriptor::stage::{quick,take_entry,take_placed}` 0.5–0.6 each,
  mimalloc ~0.6.
- **Reading:** translation CPU is the per-draw cost of many small steps, not one hot spot. Single code cuts give
  ≤ 1–5 ms of translator CPU each, i.e. ≤ ~2% of the frame's 224 ms CPU (inferred: frame time scales with CPU
  only partly). The largest candidate is fewer `stand` rebuilds (why a table's list does not stand: new host list,
  live serial, table writes). Its reasons are counted only in diagnostics builds (`tablefill::N::{Found, Worked,
  Built*}`), which do not run at game speed.
- **Budget view (inferred from 4.6–4.6.3):** VODKA owns ~80 of ~224 ms CPU per frame (translators ~55–59, submit
  ~7–11, recording-thread share ~6, heap feed ≤ 5); the title ~140. Halving all translator CPU would free ~12% of
  the CPU. 47 → 60 fps needs ~22% less frame time. Fitted cost of draws (`fitdraws.py`, log `20261217-004220`):
  ~1.8 ms per 1000 draws/frame, so **title settings that cut draws (lead D) are the cheapest large lever**.

#### 4.6.4 FPS model: frame ≈ CPU per frame ÷ busy hardware threads (2026-12-17)

Source: the v4.1 `CPU by thread` lines of logs `20261217-004220` (A), `20261217-004645` (B), `20261216-233028`
(cpu run): 42 city windows of 10 s (≥ 3000 draws, ≤ 59 fps). Computed in `.local\perftools\costmap.py` (what-if
card of `costmap.html`).

- **Measured:** busy hardware threads stay at 10.6 ± 0.6 (A), 10.2 ± 0.3 (B), 10.5 ± 0.3 (cpu run) while frames vary
  18–31 ms: the CPU is saturated at any load. So frame ≈ CPU / 10.58 (k from A). Prediction vs measurement per
  window: A −0.1% (mean abs 3.3%), B −3.8% (3.8%), cpu run −1.1% (1.6%).
- **Measured fit:** CPU per frame = 137 + 13.6 ms per 1000 draws/frame (r = 0.66).
- **Estimates (inferred from the model, A's groups, ~6500 draws):** today 21.3 ms = 47.0 fps (measured 46.8).
  Translators −50% (−27.5 ms CPU) → ~53 fps; translators + submit thread −30% → ~51 fps; 1000 fewer draws → ~50 fps.
  **60 fps needs CPU ≤ ~176 ms/frame, ~49 ms less than now** (≈ 22%), and the GPU floor (GPU work per frame +
  the render thread's own time, ~15 + 1.5 ms assumed from section 4.5's sampler runs, not fitted) caps it near 60.
- **Limits:** assumes freed CPU goes to the frame's chains (the priority A/B showed the title's job pool can take
  it instead); serial limits (submit thread ~11 ms CPU) and the GPU floor are not fitted; valid near today's load.

---

## 5. Where the GPU time goes

City (`citydrive2.tracy`, card times on, 1712x960): ~20 of 26 ms per frame busy.

- Compute 9.7 ms/frame, spread over many shaders; the most expensive single one 0.5 ms (`39f0e9aeb156a61c`).
- Scene geometry (g-buffer) 6.5 ms.
- Post effects ~0.9 ms, RT structure builds ~0.8 ms, shadows ~0.8 ms.
- Title async compute: with 5 recording threads the title keeps its async compute switch; GPU busy fell 75%→60–67% (overlap works, ~1.5 ms/frame) but FPS did not rise (CPU-bound).
- ~6 ms/frame GPU idle gaps between submissions (GPU waits for the CPU).

Prologue fog (`Prolog almost complete.tracy`, 63–240 s): GPU 100% busy, compute shader
`7a071f906f98311b` (GatherRaymarchedLocalLightsClassified20, indirect dispatch) **27–31 ms per frame**.
Not present in the city. See lead E.

---

## 6. What the game itself uses (title side)

- **No single hot spot in title code.** 40%+ of recording time, flattest profile; hottest blocks:
  title+0x4d9f000 1.7%, +0x550cf00 1.6%, +0x550ce00 1.05%, +0x3262900 0.5%, +0x32700 0.4%,
  +0x33f00 0.3%, +0x4dbce00 0.3%. The 0x4d9xxxx–0x4e4xxxx range is the job system
  (`Job_PoolWakeWorkers` = title+0x4da4240, `TaskGraph_WaitAndReset` = title+0x5098940, from
  `crates/larp-hle/src/joinwake.rs`). +0x550ce00/+0x550cf00 is unidentified (a spin or a hot
  inner loop; worth a look). Low addresses (+0x32700, +0x33f00) are probably CRT memcpy/memset.
  There is no symbol table for the title in this repo; RVAs of hooked functions are in
  `crates/larp-game/src/hooks.rs` and `subrender_table.rs`.
- **The title's `Sleep` calls** (from `framewaits::sleeps`, only logged with card times on;
  older run, all threads, per frame): `+0x2215b0b Sleep(1000)` 19–24 ms asleep, `+0x3da3da9 Sleep(16)` 19–24 ms,
  `+0x25a595c Sleep(13)` 17–20 ms, `+0x1e951bb Sleep(2)` ~10 ms, `+0x43ae2ad Sleep(2)` ~10 ms,
  `+0x3a1a214 Sleep(1)` ~4 ms, `+0x986b03 Sleep(0)` 1×/frame but ~2.5 ms asleep (a yield that comes back late
  on a busy CPU; this one is on the recording threads), `+0x32b59a8 Sleep(0)` ~0.9 ms.
  Most are waiting loops on non-recording threads.
- **Title task graph:** ~1/3 of ~350 joins/s found queued work with sleeping workers
  (`LARP_JOIN_WAKE=report`), but waking them (`=1`) gave no FPS (section 7).
- **Title settings that change CPU/GPU load** (`crates/larp-game/src/settings.rs`, written to
  `<data>\7952987A\settings.ini`, all marked `untested`, F10 applies `When::Now` keys immediately):
  - Likely CPU (draw count): `lod_scale`, `small_cull_threshold`, `grass_lod`, `tree_quality`,
    `imposter_quality`, `vehicle_hd_count`, `vehicle_lod_bias`, `decoration_resolution_shift`, `damage_models_enabled`.
  - Likely GPU: `volumetrics_quality`, `volumetrics_lighting_quality`, `volumetrics_raymarch_resolution_unclamped`
    (upstream issue #2709 reported +13% on an RTX 4090), `directional_shadow_quality`, `local_shadow_quality`,
    `global_illumination_quality`, `lighting_quality`, `reflection_quality`, `water_*`, `rt_*`, `shadow_*`, `ssro_sample_count`, `pom_quality`, `vrs_enabled`.
  - Switches: `async_compute_enabled`, `transfer_queues_enabled`.
  None of these have been A/B-tested yet. See lead D.

---

## 7. Done, tried, and ruled out

| What | Result |
|---|---|
| Upstream v0.7.6 (CPU starvation fix `19c68e6`, frame pacing `3f1f5ef`) | likely the biggest gain so far: city 31–41 fps (v0.7.5, card times on) → 38–47 fps (v0.7.6); different times of day, not a clean A/B |
| Card-zone timestamp pool (`5a0117f`) | removed profiler-only cost (list reset 189 → 38 µs); no effect on release |
| Host lists dropped off-thread (`651c9b6`) | `DestroyAllocation2` on recording threads 4.8% → 0.2% |
| Shape hash/lookup (`651c9b6`) | 3.5% → 1.2%; with the above: records-phase time 60.8 → 56.3 ms/frame, 47.0 → 49.1 fps; launcher ~50 → 51–55 |
| Address tables RwLock, `left` diagnostics-only (`ac5e097`) | no measurable change (city 49.1 → 49.5 fps, `fix2.tracy`) |
| Unused placeholder host lists pooled (`5baedb5`) | churn 63 → 0 per frame; city 49.5 → 52.5 fps (`fix4.tracy`) |
| 5 recording threads (title async compute on) | GPU busy −10 pts, FPS 46.5 → 44.0, 1% low 26.8 → 29.2: no gain |
| 8 recording threads | 46.5 fps, threads only 50–57% busy: no gain |
| `LARP_JOIN_WAKE=1` (#79) | no FPS change; fewer >65 ms hitches (7 → 3), likely chance |
| `LARP_WAIT_SPIN_US=50` | no gain; one city flicker seen → keep off |
| `LARP_SKIP_YIELDS=1` (title's yield-once `Sleep(0)` at +0x986b03/+0x32b59a8, guard title+0x11fa20) | 3.7 ms/frame asleep → 0, but fit at 6500 draws 21.72 → 22.23 ms, CPU 239 → 250 ms/frame (title job threads took the time); logs `20261217-132734` / `-133226` → keep off |
| #78 `LARP_KEEP_SRV_LAYOUT` (vodka-rdna) | not ported: title barriers cost only 0.09 ms/frame GPU; hang risk on RDNA4 |
| "list reset costs a core" | wrong; it was profiler overhead (card zones) |
| SMT | already on |

### Stability: DXGI_ERROR_DEVICE_HUNG (0x887A0006)

Intermittent hang in the loading screen / first 3D frames on the RX 9070 XT. DRED once showed a page fault in a
recently freed "list scratch" at an `ExecuteIndirect`. Matches upstream issues #2030, #2031, #2479, #1979.
Runs with `LARP_D3D12_DRED=hw` (`-GpuCrashDetails`) have not hung so far (timing-sensitive). Before a hang the log shows
RT dispatches over unbuilt structures dropped and a 700 ms translation wait. Suggested, not yet tried:
`LARP_AMD_FAST_FP=0`, minimal RT settings, `frame_generation=off`.

### Shader compile (first boot)

Full first boot: 19k translations (843 thread-s, VODKA) vs 81k driver pipeline creates (5,702 thread-s, AMD driver):
the driver is 85% of compile time. Worst compute shaders: `1a72961fb4e91af0`, `2e28ea6fb9dad3c2` (12 s each to translate),
`efdb8133aabc37fe` (6 s driver). Cache key = BLAKE3 of larp-shader sources + settings + GPU, not the build id.

---

## 8. Open leads as agent tasks

Ranked by expected value for "60 fps + good 1% lows". Each card: goal, where, how to verify, risk.

### A. Host list churn: ~43 made and ~58 dropped per frame — **high value, low-medium risk**

- **Result (`fix4.tracy`, `5baedb5`): solved.** `host list made`/`dropped` 63/frame → 0; log: 610k unused placeholders kept, 269 dropped as recorded and not run, 0 pool full. City 49.5 → 52.5 fps, median 19.6 → 17.6 ms, 1% low 26.0 → 28.1, recording 56.1 → 51.8 ms/frame (routes differ a bit).
- **Was:** first fix in `5baedb5` (unused placeholders are pooled; log line `host lists let go so far: ...` counts the reasons). Measure with the next run; if `dropped as recorded and not run` stays high, find those lists.
- **Facts (`fix2.tracy`):** ~63 made and ~63 dropped per frame in the city, 69 while driving (reaper 27 ms/frame). Earlier: `host list made` 42.6/frame (16 µs each, on whichever thread needs a list; thread not checked), `host list: dropped off the title's
  thread` 58.1/frame (165 µs each). The idle pool (`IDLE`, `IDLE_MOST = (1024 lists, 256 MiB)` in
  `crates/larp-gpu/src/list.rs`) should make both near zero. A list is dropped in `impl Drop for HostLease` when it did not run
  (`ran` false), when `IDLE_FULL` is set, or when `idle.1 + scratch_kept() > 256 MiB`. Each made list = 2 allocators + 2 lists,
  some a budget and an argument buffer: kernel allocations.
- **Do first:** count which of the three reasons fires (counters `copystat::C::HostListsOver/HostListsNotRun` exist in
  diagnostics builds; or add a Tracy plot/log line). Check whether lists with large `scratch_kept()` blow the byte budget.
- **Ideas:** when over the byte budget, give the list's scratch chunks back (`host::give_chunks`) and keep the list itself;
  find out why lists are dropped without running and whether they can be reset and reused.
- **Verify:** both counts near 0 in Tracy; sampler: less time in `host list made` callers; FPS A/B.

### B. Global table lock (`GLOBAL_TABLE_LOCK`, 4.1% of recording time) — **medium value, high risk**

- **Where:** `global_table_bound` in `apps/larp/src/hooks.rs`; table locks in `crates/larp-gpu/src/list/thin.rs`
  (`Rewriting`, `table_writing`, `LOCKS`). One lock for all 62 blocks, so a first bind of block A waits for a rewrite of block B.
  The holder also takes write locks on every lane of each table it writes and waits for translating draws to leave.
- **Why one lock:** rewrites take table locks lazily in any order, and a block's setter may bind another block
  (`GLOBAL_TABLE_INSIDE`). Two concurrent rewrites could deadlock.
- **Measured (`fix2.tracy`):** waiting for another thread's rewrite 12.6×/frame, 627 µs mean = **7.9 ms/frame of thread time** (9.3 while driving); the rewrites themselves 40/frame × 81 µs = 3.3 ms/frame; waiting for translating draws ~0 (0.2 µs). So the holder's time is the title's rewrite (which includes our descriptor work), not our translators. `5baedb5` logs `global tables: ... (N for the same block, M for another block); K binds of an unwritten block inside a rewrite` every 2048 first binds: if M is large and K is 0, a lock per block is likely safe and worth it.
- **Counted (`fix4`, `5baedb5`):** 340k first binds, 109k waited: 33.8k for the same block, 75.4k for another block; **0 nested**. Waits 6.1 ms/frame.
- **A/B (`lockA.tracy` one lock / `lockB.tracy` per block, both on the sampler-v3 build `60a4579`+v3, logs `20261216-220920` / `-221414`):**
  per block ran clean (no shared-table or nested warning, no visual errors reported). Waits for another thread's rewrite
  8.2 → 2.0 ms/frame (82k waits, 57.5k of them for another block → 19.8k, all same-block); but each rewrite got slower
  (79 → 121 µs, 3.3 → 4.8 ms/frame). Sampler: waits in task time 22.8% → 6.8% (global table lock 5.0 → 1.1%, title
  dependency waits 2.9 → 0.1%). **FPS: no clear change** (49.4 vs 48.8 in comparable windows; normalized by draws/frame
  B is ~+2 fps at 6000 draws and equal at 7000). Explained by section 4.5: the recording threads are idle ~42% of the
  frame anyway, so less waiting inside the window barely shortens the frame. **Kept opt-in.** Worth re-testing once the
  frame is less lockstep-bound.
- **Was next (`b8b77e9`):** `LARP_GLOBAL_TABLE_LOCK=block` (`profile.ps1 -TableLock block`), A/B against the default. Watch the log for the two warnings (shared table, nested rewrite) and for wrong textures.
- **Before that:** read `fix2.tracy` (built with `ac5e097`): zones `global tables: another thread's rewrite waited for`,
  `global tables: the title rewrites a block's table`, `global tables: a table's draws being translated leave`.
  If most of the hold time is the last zone, shorten that (e.g. fewer lanes, or not waiting for draws of other frame halves)
  instead of splitting the lock.
- **Verify:** sampler share of `global_table_bound_gfx` waits; no new rendering errors (wrong/null textures for a frame).

### C. Load/teleport freezes (1% lows) — **high value for lows, medium risk**

- **Facts:** freezes up to 1.1 s while loading, spawning or teleporting. In the worst one, 921 ms was
  `rt::record` → `list::with_recording` → `thin::for_external` → `Recording::wait`: the BVH hook waits until the translator
  threads replayed the list's earlier commands, then records the builds (59 ms). Computing the builds is cheap.
- **Idea:** compute the build jobs at the title's call as now, but put only their recording into the deferred command stream
  as an op, so nothing waits (`crates/larp-gpu/src/rt.rs`, `crates/larp-gpu/src/bvh.rs`, `crates/larp-gpu/src/list/thin.rs`).
- **Verify:** Tracy `thin_wait`/`ray tracing: build: ...` zones; hitch count > 65 ms after a teleport.

### D. Title settings A/B — **possibly high value, no code**

- **Goal:** find title settings that cut CPU recording time (draw count) or GPU time without big visual loss, so FSR can stay at Quality.
- **How:** one key at a time in `%APPDATA%\app.skuza.vodka\data\7952987A\settings.ini` (or F10), same city spot,
  `.\.local\profile.ps1 -NoCardTimes -SampleRecorders` or the launcher + F9. Keys in section 6. Check `When::Reset` keys need a restart.
- **Verify:** FPS, records-phase ms/frame, GPU busy %; screenshots for visual cost.

### E. Prologue fog shader `7a071f906f98311b` (27–31 ms GPU) — **high value in fog scenes**

- Needs a run at the prologue fog spot (first half of the prologue, ~1–4 min in). Run with
  `-IndirectProbe 7a071f906f98311b,9c15f00bc28065f6`. The pass's own cap at 2160p is 9,180 groups; scale it by the render resolution (~580 at 960x544).
  Hundreds = real work, translation slow (try `-ShaderProfiles '7a071f906f98311b=standard'` etc., `-ShaderSave` to dump it,
  hand-written replacement as for `136986812880cead` in `shaders\replace`). Thousands = classification pass bug.
- Also try `volumetrics_raymarch_resolution_unclamped = on` and lower `volumetrics_*` there.

### F. Remaining view-creation cost (~6%) — **low-medium value, medium risk**

- `crates/larp-gpu/src/descriptor.rs` (`words_for`, `create_placed_srv`, `placed_record`, `shape_known`), `tablefill::will_write`,
  `stage::carry`, `host::HostHeap::make_from`. Many copies of 56–64-byte descriptions per view; `remake` on every placed create.
  Must stay bit-exact (wrong views = black/garbage textures). Shapes/hash are in-memory only (`651c9b6` changed the hash safely).

### G. HLE mutex contended from title code (4.2%) — **medium value, unknown risk**

- Sampler chains `ZwWaitForAlertByThreadId <- Mutex::lock_contended <- title+0x4e4ca00` (and +0x4e30c00, +0x5004400, +0xb28e00):
  a vodka export the title calls takes a std `Mutex`. Identify which export (improve the sampler: keep the first vodka.exe
  return address that is not in std, or log the import the title called from those RVAs), then see if it can be lock-free or sharded.

### H. GPU side — **needed for a stable 60**

- GPU is ~15 ms of 16.7 at 60 fps. Options: settings (lead D), per-shader translator profiles for the top compute shaders
  (`LARP_SHADER_PROFILES`), checking GPU idle gaps between submissions (Tracy GPU rows + `submission` zones).
- Because of the lockstep (section 4.5), GPU time saved should come off phase 64 almost 1:1. Cheap check of that model:
  one run with FSR Balanced (or one GPU-heavy setting lower) at the same spot; phase 64 should shrink by about the GPU
  ms saved, and FPS rise, although recording does not change.

### J. Render-thread and submit-thread sampler (v3) — **finds the 4.5–5 ms the render thread works alone**

- **Status:** done, in `fork` as `b5fcf16` (`profile.ps1 -SampleRecorders`). First runs `lockA`/`lockB`: results in section 4.5 (render thread hardly works; gap = wait for another title
  thread; submit thread ~87% busy in the layer). Same switch
  `LARP_SAMPLE_RECORDERS=1`: besides the workers in tasks, the render thread (registers at phase 62/64,
  `apps/larp/src/hooks.rs` `phase_invoke`) and the submit thread (registers at its first present; `queue.rs`
  execute/present, `frame.rs` frame event wait) are sampled every round. New log lines every 10 s:
  `render thread sampled ...; by part: between frames / phase 62 / after phase 62 while workers run tasks /
  after phase 62 with no worker in a task / phase 64`, `submit thread sampled ...; by part: outside the layer's calls /
  inside ExecuteCommandLists / inside the present / inside a frame event wait`, then per part the modules and the top
  places (title block, vodka.exe function, or host function with callers).
- **v4 (`ab87c74`, run `foryou.tracy`, log `20261216-224812`):** every thread a title image starts registers in
  `larp-hle` `title_start` (all 55 start there, at `title+0x2215ea0`, so start addresses cannot tell them apart);
  v4 stopped them all in each round with the render thread between frames. **Gap attribution failed:** stopping a
  waiting thread takes ~1 ms when every core is busy (it must run to stop), rounds stretched to 40–70 ms, so samples
  fell outside the gap they were booked to (worker samples 10× fewer than v3). What holds regardless of timing:
  - ~7 title job threads (idle in `NtWaitForSingleObject <- title+0x221c300` / `<- title+0x4da2800`, running title
    code `+0x35a3d00…+0x35a4a00`) spend **35–50% of their running samples in the layer's heap feed** (*corrected
    2026-12-17: the heap feed meter measures ≤ ~4.7 ms/frame in total, ~4% of the title threads' CPU, section
    4.6.1; these shares were biased or covered few threads*):
    `heapfeed::written` (self 14–30%), `larp_read_in_place_avx2_at` (8–26%), `heap_events::written_back`/
    `view_finished`. That is the copy of every range the title announces written (write-back) into upload memory,
    on the title's own thread (`crates/larp-gpu/src/heapfeed.rs`, `apps/larp/src/heap_events.rs`; memory is not
    write-combined, `xmem.rs` drops it). ~~Candidate lever for "less CPU per frame"~~: too small (4.6.1).
  - Thread running title `+0x5054xxx` (waits `+0x225100`); one thread in layer resource creation
    (`pieces::create_buffer`, `pieces::State::meeting`, descriptor staging, `host::read_to`); two threads started in
    a host module (`0x7ff9aec53e10`).
  - The submit thread sorts heap-feed small writes (`heapfeed::flush_sharded_batch` + `sort_unstable` of
    `ShardedSmallWrite`, ~15% of its running samples in that run).
- **v4.1 (`b636b41`, cpu mode `c893e4e`; were `98ed454`/`cd95680` on `sampler3`, merged into `fork` 2026-12-16 after
  the cpu-mode run worked; results in [section 4.6](#46-cpu-budget-by-thread-sampler-v41-cpu-mode-no-stops)):** the CPU budget without stops. Every round it reads every
  thread's cycle counter (`QueryThreadCycleTime`, all threads of the process, list renewed every second) and books
  the growth to the render thread's part of the frame. Every 10 s: `CPU by thread (...)` (wall ms per frame by part,
  CPU ms per frame, busy hardware threads overall and by part), `CPU by thread group ...` (role, description or
  start module) and `CPU by thread ...` (top 32). `LARP_SAMPLE_RECORDERS=cpu` (`profile.ps1 -SampleCpu`) counts only
  and stops no thread (phase 64 grows with the stopping sampler: 3.6 ms in `lockA` vs 1.2 in `thin1`); `=all`
  (`-SampleAll`) also samples one title thread a round in turn (`sampled in turn ...` lines), backing off after a
  slow stop. Parser: `.local\perfdata\frame-analysis\agg41.py <log>`. Run:
  `.\.local\profile.ps1 -Bin ..\vodka-sampler3\target\tracy -NoCardTimes -NoProfiler -SampleCpu`.

### K. Submit-step latency (GPU waits for the layer's submit step) — **high value, medium risk**

- **Facts:** section 4.5: half of the GPU's idle time (`fix4`) falls while the title's submit thread is inside the layer's
  submit step. Work there per list: deferred steps (refreshes/copies of title memory), preludes, small sends,
  texture/pieces/object sends, host calls (`crates/larp-gpu/src/host.rs` `run_deferred`, `small_send`, `submit`).
  v3 (section 4.5): the submit thread is ~87% busy inside ECL, ~19 ms/frame: ~5 ms of it waiting in `thin::submitted`
  for translation of the lists just submitted (`crates/larp-gpu/src/list/thin.rs`), the rest CPU work (inline
  translation it steals, the submit step, ~2 ms AMD driver). Split by place in the measurement below.
- **Ideas:** move per-list preparation that does not depend on submission order to the list's close (translator threads)
  so that the submit only sends; send the first lists of a submission before preparing the rest (`LARP_SEND_AS_PREPARED`
  exists: check what it already does, log line `send as prepared`); measure per-zone cost with the v3 sampler's submit-thread
  `vodka.exe` places first.
- **Verify:** `idlesub.py` share of GPU idle in `join the line`; phase 64 length; FPS.
- **Measured (`lockA.tracy` + its sampler-v3 log `20261216-220920`, city 100–180 s, 21.5 ms/frame):** the title's
  submit thread (Tracy thread 30) is inside ExecuteCommandLists **~91% of wall time (~19.5 ms/frame)**, the rest it
  waits for the title (`NtWaitForSingleObject <- title+0x56a00`). Of that, the zone `the title's ExecuteCommandLists`
  (our submit work: `join the line` 7.0 ms — `small_send` 2.3, `steps` 1.8, `preludes` 1.1, `texture_send` 0.6,
  `make_waiting` 0.4, `execute and signal` 0.3 …) is only **7.9 ms/frame**. The other **~11.6 ms/frame** is
  `thin::submitted` (`crates/larp-gpu/src/list/thin.rs`), before that zone and without one: waiting for our translator
  threads to finish the submitted lists (`Recording::wait_for_change <- submitted` 23.7% + `<- boost_if_epoch` 5.2% of
  the thread's samples) and translating queued lists inline (`draw::State::bind`, `stage_lists`, `read_in_place`,
  `watch` drop …). The submit thread is close to saturated, so **the translation tail of the frame's lists is the
  serial path** (frame ≥ ~19.5 ms → ≤ ~51 fps, matching the observed ceiling).
- **`thin1.tracy` (`b8b77e9`, `-ThinTraceMs 2`, no sampler; log `20261216-224124`; aggregation
  `.local\perftools\thinagg.py <log>`):** city 80–150 s 21.1 ms/frame (~47 fps), phase 64 only 1.2 ms/frame (the
  sampler inflates it: 3.6 in `lockA`). Per frame, submissions waiting ≥ 2 ms: ~2.4, **~8.5–9.5 ms/frame** in
  `thin::submitted` (≈ 4.2 translating lists inline on the submit thread, ~7 lists; ≈ 4.6 sleeping on a translator).
  **The last list of such a submission sat ~6.5–7.5 ms in the ready queue before any thread took it** (`queue_us`),
  then ~6 ms translating (~26 chunks ≈ 10k words); during its chunks the translator ran at ~2.2 TSC cycles/ns,
  i.e. about half the wall time on a CPU. So the tail is mostly **waiting for a free, running translator**, not the
  translation itself.
- **Why plausible:** translators run at NORMAL (`LARP_THIN_PRIORITY` default `demand`: +1 only while a blocked
  submission owns them), the title's recording threads at ABOVE_NORMAL during tasks (`LARP_SUBRENDER_BOOST_PRIORITY`
  default), 6 translators (`LARP_THIN_THREADS` default logical/2), 12 logical CPUs shared with 6 title workers, the
  submit and render threads, audio (+2), DirectStorage.
- **A/B without a rebuild (existing switches, now `profile.ps1 -ThinPriority above_normal` / `-ThinThreads 8`):**
  compare `thinagg.py` wait/queue per frame, `.local\perftools\p64.py <tag> t0 t1` (phase 64), FPS against `thin1`.
- **Result (`thinB1.tracy` above_normal, log `20261216-225501`; `thinB2.tracy` 8 threads, log `20261216-225936`):**

  | | A `thin1` (6, demand) | B1 above_normal | B2 8 threads |
  |---|---|---|---|
  | Submit thread in `thin::submitted` per frame | 8.5–9.5 ms | **1.5–2.8 ms** | 4–6 ms |
  | Last list queued before a translator took it | 6–7.5 ms | **0.6–1.4 ms** | 3.2–4.4 ms |
  | Phase 64 per frame | 1.18 ms | 0.47 ms | 1.02 ms |
  | Title recording thread time (records phases) | 79.6 ms/frame | **88–93 ms/frame** | 66.5 (lighter area) |
  | FPS (Tracy window) | 47.4 (80–150 s) | 47.6 (60–170 s) | 54.2 (40–80 s, short, ~6000 draws) |
  | ms/frame fitted at 6000 / 7000 draws (log) | 20.9 / 21.3 | 18.6 / 20.9 | 18.8 / 21.1 |
  | 1% low | 28.6 | 25.9 | 28.0 |

  **B1 removes the submit-thread wait but takes the CPU from the title's recording threads: FPS the same, 1% lows
  a bit worse** (the #2091 trade-off the `demand` default was made for). B2 halves the wait; its run was short and
  in a lighter area, so its +FPS is not proven. **Reading: the CPU (6 cores / 12 threads) is close to full in the
  frame; moving priority shifts the wait, it does not shorten the frame. The lever is less CPU work per frame**
  (translation per call, title-side layer work), or proof otherwise from an elevated Tracy run (context switches,
  CPU occupancy, call stacks of the `larp-list-*` threads). Defaults kept.

### I. Small ones

- `+0x986b03 Sleep(0)` on recording threads (~2.5 ms asleep per frame): a yield that comes back late; could become
  `SwitchToThread`/short spin, semantics must stay a yield (`crates/larp-hle/src/modules/waits.rs`).
- `vodka::subrender::on_light_at_63b4` waits (1.6%), `draw::State::bind` lock (0.9%).

---

## 9. Third-party fork VGLALALA/vodka-rdna (reviewed 2026-12-16 at `706416a`)

Base upstream v0.6.1, 128 own commits, AMD-focused. No malware found. Trust risk: CI mirrors to `git.gtahub.st` and
auto-merges PRs from allow-listed authors. Fetched objects only (`refs/rdna/main`), never built or run.
Ported: #79 (see section 7). Candidates not ported: #78 `LARP_KEEP_SRV_LAYOUT`, `LARP_SWAP_BUFFERS=3`, `LARP_EVEN_PACING`,
#80 DirectStorage adaptive staging (upstream 0.7.6 has its own), AMD Anti-Lag 2 (latency only).
