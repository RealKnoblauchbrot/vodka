//! The title's `Sleep`, passed to the host with the call's place in the
//! title noted for the frame's waits (`larp_gpu::framewaits`): its
//! polls sleep where its render thread ends a frame and where one of its
//! pools has run out, and only the place tells those apart.
//!
//! `LARP_WAIT_SPIN_US=<us>` (opt-in, default 0, at most 200): the title's
//! non-alertable single-object waits poll that long before they block, so a
//! wait whose object is signalled within the window skips the sleep and the
//! scheduler's wake-up. Ported from MrEikka/jaxe & VictoryX-dev/Revive#106
//! (GPL-3.0-or-later) via VGLALALA/vodka-rdna #79.
#![allow(non_snake_case)]

use std::hint::spin_loop;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    WaitForSingleObject as host_wait_for_single_object, WaitForSingleObjectEx as host_wait_for_single_object_ex,
};

use super::apu::workers;
use crate::{HleModule, hle_export, runtime};

/// `Sleep(ms)`: the return address is the place, and it is on the stack
/// only here, before any frame of ours.
#[unsafe(naked)]
extern "system" fn Sleep(_ms: u32) {
    core::arch::naked_asm!("mov rdx, [rsp]", "jmp {from}", from = sym sleep_from::<false>)
}

// Choose the entry point when registering imports. Regular Sleep calls
// have no audio bookkeeping, TLS lookups or extra timing checks.
#[unsafe(naked)]
extern "system" fn timed_Sleep(_ms: u32) {
    core::arch::naked_asm!("mov rdx, [rsp]", "jmp {from}", from = sym sleep_from::<true>)
}

/// `Sleep(ms)` called from `caller`.
extern "system" fn sleep_from<const TIMED: bool>(ms: u32, caller: usize) {
    // An offset past the image's end is a caller above the title, and
    // reads as one.
    let place = runtime::main_image()
        .and_then(|base| caller.checked_sub(base))
        .unwrap_or(0);
    if ms == 0 && skips_yield(place) {
        // `Sleep(0)` may return at once (nothing else ready); here it always does.
        return larp_gpu::framewaits::title_sleep(place, ms, || {});
    }
    // SAFETY: plain wait.
    let sleep = || unsafe { windows_sys::Win32::System::Threading::Sleep(ms) };
    larp_gpu::framewaits::title_sleep(place, ms, || {
        if TIMED {
            workers::timed_sleep(place, ms, sleep);
        } else {
            sleep();
        }
    });
}

/// The title's yield points (`Sleep(0)` behind its "yield once" guard at
/// title+0x11fa20) on the frame's recording paths: on a full CPU each yield
/// came back ~2.3 ms later (log 20261216-183254, card times).
const YIELD_POINTS: &[usize] = &[0x986b03, 0x32b59a8];

/// `LARP_SKIP_YIELDS` (opt-in): the places (offsets in the title's image,
/// hex) whose `Sleep(0)` returns at once. `1`/`on` = [`YIELD_POINTS`];
/// unset, empty, `0` or `off` = none.
fn parse_skip_yields(raw: Option<&str>) -> Vec<usize> {
    let Some(raw) = raw.map(str::trim) else { return Vec::new() };
    match raw.to_ascii_lowercase().as_str() {
        "" | "0" | "off" | "false" | "no" => Vec::new(),
        "1" | "on" | "true" | "yes" => YIELD_POINTS.to_vec(),
        list => list
            .split([',', ';', ' '])
            .map(|p| p.trim().trim_start_matches('+').trim_start_matches("0x"))
            .filter(|p| !p.is_empty())
            .filter_map(|p| usize::from_str_radix(p, 16).ok())
            .collect(),
    }
}

fn skip_yields() -> &'static [usize] {
    static PLACES: OnceLock<Vec<usize>> = OnceLock::new();
    PLACES.get_or_init(|| parse_skip_yields(std::env::var("LARP_SKIP_YIELDS").ok().as_deref()))
}

#[inline]
fn skips_yield(place: usize) -> bool {
    let places = skip_yields();
    !places.is_empty() && places.contains(&place)
}

/// Longest spin window taken from `LARP_WAIT_SPIN_US`.
const MAX_WAIT_SPIN_US: u32 = 200;

/// How often the object is polled inside the window.
const WAIT_POLL_INTERVAL: Duration = Duration::from_micros(1);

/// `LARP_WAIT_SPIN_US`: unset, empty, malformed or 0 is off.
fn parse_wait_spin_us(raw: Option<&str>) -> u32 {
    raw.and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(0).min(MAX_WAIT_SPIN_US)
}

/// The spin window, fixed before the title's imports are resolved.
fn wait_spin_us() -> u32 {
    static SPIN_US: OnceLock<u32> = OnceLock::new();
    *SPIN_US.get_or_init(|| parse_wait_spin_us(std::env::var("LARP_WAIT_SPIN_US").ok().as_deref()))
}

/// Polls with `wait(0)` for up to `spin_us`, then makes the wait asked for.
#[inline]
fn wait_with_spin(timeout_ms: u32, spin_us: u32, mut wait: impl FnMut(u32) -> u32) -> u32 {
    if timeout_ms == 0 || spin_us == 0 {
        return wait(timeout_ms);
    }
    let deadline = Instant::now() + Duration::from_micros(u64::from(spin_us));
    loop {
        let result = wait(0);
        if result != WAIT_TIMEOUT {
            return result;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let next_poll = (now + WAIT_POLL_INTERVAL).min(deadline);
        while Instant::now() < next_poll {
            spin_loop();
        }
    }
    wait(timeout_ms)
}

extern "system" fn WaitForSingleObject(handle: HANDLE, timeout_ms: u32) -> u32 {
    // SAFETY: the title's own handle and time-out, passed on as they are.
    wait_with_spin(timeout_ms, wait_spin_us(), |timeout| unsafe { host_wait_for_single_object(handle, timeout) })
}

extern "system" fn WaitForSingleObjectEx(handle: HANDLE, timeout_ms: u32, alertable: i32) -> u32 {
    // Alertable waits go straight through: APC delivery stays the host's.
    let spin = if alertable != 0 { 0 } else { wait_spin_us() };
    // SAFETY: the title's own arguments, passed on as they are.
    wait_with_spin(timeout_ms, spin, |timeout| unsafe { host_wait_for_single_object_ex(handle, timeout, alertable) })
}

pub(crate) fn module() -> HleModule {
    let mut export = hle_export!(Sleep);
    if workers::timing_enabled() {
        export.address = timed_Sleep as *const () as usize;
    }
    let mut exports = vec![export];
    if !skip_yields().is_empty() {
        let places: Vec<String> = skip_yields().iter().map(|p| format!("+{p:#x}")).collect();
        tracing::info!(places = %places.join(","), "waits: the title's Sleep(0) at these places returns at once (LARP_SKIP_YIELDS)");
    }
    if wait_spin_us() != 0 {
        tracing::info!(spin_us = wait_spin_us(), "waits: the title's single-object waits poll before they block (LARP_WAIT_SPIN_US)");
        exports.push(hle_export!(WaitForSingleObject));
        exports.push(hle_export!(WaitForSingleObjectEx));
    }
    HleModule {
        name: "waits",
        dlls: &["kernel32.dll", "kernelbase.dll", "api-ms-win-core-synch-*"],
        exports,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;

    #[test]
    fn spin_setting_is_opt_in_and_bounded() {
        assert_eq!(parse_wait_spin_us(None), 0);
        assert_eq!(parse_wait_spin_us(Some("")), 0);
        assert_eq!(parse_wait_spin_us(Some("0")), 0);
        assert_eq!(parse_wait_spin_us(Some(" 50 ")), 50);
        assert_eq!(parse_wait_spin_us(Some("201")), MAX_WAIT_SPIN_US);
        assert_eq!(parse_wait_spin_us(Some("not-a-number")), 0);
    }

    #[test]
    fn skip_yields_is_opt_in() {
        assert!(parse_skip_yields(None).is_empty());
        assert!(parse_skip_yields(Some(" off ")).is_empty());
        assert_eq!(parse_skip_yields(Some("1")), YIELD_POINTS);
        assert_eq!(parse_skip_yields(Some("+0x986b03, 32b59a8;zz")), vec![0x986b03, 0x32b59a8]);
    }

    #[test]
    fn signalled_poll_returns_without_a_second_wait() {
        let mut calls = Vec::new();
        let result = wait_with_spin(100, 50, |t| {
            calls.push(t);
            WAIT_OBJECT_0
        });
        assert_eq!((result, calls), (WAIT_OBJECT_0, vec![0]));
    }

    #[test]
    fn zero_timeout_is_not_extended() {
        let mut calls = Vec::new();
        let result = wait_with_spin(0, 50, |t| {
            calls.push(t);
            WAIT_TIMEOUT
        });
        assert_eq!((result, calls), (WAIT_TIMEOUT, vec![0]));
    }

    #[test]
    fn unsignalled_wait_ends_with_the_full_wait() {
        let mut calls = Vec::new();
        let result = wait_with_spin(25, 1, |t| {
            calls.push(t);
            if t == 25 { WAIT_OBJECT_0 } else { WAIT_TIMEOUT }
        });
        assert_eq!(result, WAIT_OBJECT_0);
        assert_eq!(calls.last(), Some(&25));
        assert!(calls[..calls.len() - 1].iter().all(|&t| t == 0));
    }
}
