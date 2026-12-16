//! KNOBI fork marker: the commit this build of the fork was made from, so a
//! glance at the window caption or the performance overlay tells the fork
//! from an official build. `apps/larp` sets it first thing in `main` from
//! the `KNOBI_COMMIT` its build script embeds; a commit change then rebuilds
//! only that crate.

use std::sync::OnceLock;

static COMMIT: OnceLock<&'static str> = OnceLock::new();

/// Records the build's commit (`<short hash>` or `<short hash>+dirty`).
/// The first call wins.
pub fn set_commit(commit: &'static str) {
    let _ = COMMIT.set(commit);
}

/// The build's commit, `?` when nothing set it.
pub fn commit() -> &'static str {
    COMMIT.get().copied().unwrap_or("?")
}

/// The orange the fork's marks are drawn in.
pub const RGB: [u8; 3] = [255, 140, 0];
