# This fork compared with upstream VODKA

> [!WARNING]
> **This is an unofficial personal fork and comes with no support.** See the notice at the top of the [README](README.md). Neither I nor skuza and the VODKA community support these builds.

This repository follows [skuza-oss/vodka](https://github.com/skuza-oss/vodka). Two branches matter:

- `main` mirrors upstream `main` exactly and is only fast-forwarded.
- `fork` (the default branch) is `main` plus the commits listed here, rebased onto each upstream update.

The current base is upstream **v0.7.7** (`6a4f304`). To list every difference yourself, run `git log main..fork` or use [GitHub's compare view](../../compare/main...fork).

Fork builds name themselves `KNOBI <commit>` in the window caption, perf overlay, startup log (`vodka build (KNOBI fork)`), Tracy and the launcher.

## Changes on by default

| Change | What it does | Source |
|---|---|---|
| **AMD: hold back the first ray-tracing frames** | On an AMD host, ray-tracing dispatches are dropped for the first 60 frames that trace, and again after each loading screen (30 frames with no tracing). This targets `DXGI_ERROR_DEVICE_HUNG` right after a save finishes loading. As a result, ray-traced lighting appears about a second late after each load. Set `LARP_RT_HOLD_FRAMES=0` to turn it off, or `=<n>` to change the length. Other vendors are unchanged. | Upstream PR [#3063](https://github.com/skuza-oss/vodka/pull/3063) by HombaGay420, unchanged (ported from VGLALALA/vodka-rdna `aa1e59c` and port-gellhorn) |
| **GPU crash details on every failure path** | With GPU crash details on (`LARP_D3D12_DRED`), the device-removed data (page fault, stopped lists) is now written to the crash report however the removal was found. Before, a removal first noticed by a command-list reset or by the relay's fence check ended the run without it. On the relay path, stopped lists are named with their pipelines. | This fork. Upstream PR [#3961](https://github.com/skuza-oss/vodka/pull/3961) covers the same gap |
| Unkept host lists dropped off the title's threads | Host lists that are not kept are freed on a separate `larp-list-reaper` thread. Freeing them on the title's recording threads cost about 5% of those threads' time in the city. | This fork |
| Unused placeholder host lists kept | A placeholder list that did not run now goes back to the idle pool instead of being destroyed and remade each frame. | This fork |
| Address tables read in parallel | Texture address lookups from all recording threads use reader/writer locks instead of one exclusive lock. | This fork |
| Card-time timestamp heaps reused | Only matters with `LARP_CARD_TIMES=1`. | This fork |
| **Launcher self-update disabled** | An official release can't overwrite a fork build. To go back to upstream, install an official release over it. | This fork |

## Opt-in switches (off unless set)

| Variable | What it does |
|---|---|
| `LARP_JOIN_WAKE=report\|1\|all` | Wakes the title's task-graph joins earlier (port of vodka-rdna #79). |
| `LARP_WAIT_SPIN_US=<1..200>` | Spins briefly before the title's single-object waits (port of vodka-rdna #79). |
| `LARP_GLOBAL_TABLE_LOCK=block` | One lock per global table block instead of one for all, so rewrites of different blocks can run at the same time. |
| `LARP_SKIP_YIELDS` | Skips the title's `Sleep(0)` yield points. Measured with no gain so far. |

## Diagnostics (off unless set)

| Variable | What it does |
|---|---|
| `LARP_SAMPLE_RECORDERS=cpu\|xlate\|all` | Samples where the title's and the layer's threads spend CPU time. Writes it to the log and Tracy, and names shader translators by source line. |
| `LARP_INDIRECT_PROBE=<hash>[,...]` | Reads back the group counts of indirect dispatches for the listed programs. |
| `LARP_HEAPFEED_METER` | Times the heap feed on the title's threads. |
| Tracy builds | Extra zones (ray-tracing structure builds, list reset/close, allocators). CPU sampling, context switches and system tracing are compiled in. They gather data only when the program runs elevated. |

## Other

- `docs/knobi/` holds performance notes and measurements from this fork's profiling work.
- `CLAUDE.md` and `.rtk/` hold local tooling configuration for AI-assisted development.

## AI disclosure

This fork's own commits were implemented with Claude Opus 5.5 via Claude Code, as recorded in each commit's `Co-Authored-By` trailer. The ported commits keep their original authors.
