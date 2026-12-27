//! Issue #215: spawning surfaces via [`PipeTransport`] opens no `/dev/pts/`
//! kernel PTY fds.
//!
//! This lives in its own test binary on purpose. The assertion snapshots
//! process-wide `/dev/pts/` entries in `/proc/self/fd`. The `mux-core` lib
//! test binary still opens real PTYs in parallel (`real_pty_mux` in
//! `mux.rs`), so a sibling test holding or releasing those fds between the
//! before/after snapshots produced intermittent false failures — observed
//! on `ubuntu-24.04-arm` as `left: 0, right: 4` when another test closed
//! four `/dev/pts/` fds during the spawn. A dedicated binary has a clean
//! fd table and no concurrent PTY-opening tests.

#![cfg(target_os = "linux")]

use mux_core::{Mux, PipeTransport, SplitDir, SurfaceOptions};

/// Count `/dev/pts/` fds currently open in this process.
fn kernel_ptys() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .into_iter()
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .filter(|target| target.to_string_lossy().starts_with("/dev/pts/"))
        .count()
}

/// The point of [`PipeTransport`] (issue #215): spawning surfaces this way
/// opens no `/dev/pts` entry at all.
#[test]
fn pipe_surfaces_open_no_kernel_pty() {
    let pipes = PipeTransport::new();
    let mux = Mux::new("pipe-no-pty", pipes.options(SurfaceOptions::default()));
    let before = kernel_ptys();
    let first = mux.new_workspace(None, None).unwrap();
    let pane = mux.with_state(|s| s.pane_of(first.id).unwrap());
    mux.split(pane, SplitDir::Right, None).unwrap();
    mux.new_tab(Some(pane), None, None).unwrap();
    assert_eq!(pipes.surface_ids().len(), 3);
    assert_eq!(kernel_ptys(), before, "pipe surfaces must not hold /dev/pts fds");
}
