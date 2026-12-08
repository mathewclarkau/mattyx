//! Session tree snapshots: capturing enough of `State` to reconstruct
//! workspace/screen/pane layout (and each tab's cwd) after a restart, and
//! replaying that reconstruction against a fresh [`crate::Mux`].
//!
//! Scope, deliberately: layout (split tree shape + ratios), names, cwd,
//! and active selections restore exactly. A tab's *command* does not —
//! every restored tab is the user's default shell, `cd`'d into its
//! recorded cwd (see [`crate::Mux::restore`]). Threading an arbitrary
//! command through `new_workspace`/`new_screen`/`split`'s spawn calls
//! would be a reasonable follow-up; this keeps the first version to what
//! the existing spawn APIs already support cleanly.
//!
//! Remote (`mtyxd-remote`) tabs are a partial exception: a workspace's
//! very first pane's first tab reattaches to the *same remote session*
//! (via `Mux::new_remote_workspace`, not the local-shell path at all) —
//! see `Mux::restore_workspace`. A remote tab anywhere else in the tree
//! (a second tab in a pane, or any pane created by a split) has no such
//! path today - `new_tab`/`split` only ever spawn local shells - so it's
//! captured faithfully but restored as an ordinary local tab, with a
//! `MuxEvent::Status` noting the downgrade rather than failing silently.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::{Node, Screen, State};
use crate::{PaneId, Rgb, SplitDir};

/// Issue #95: how many rename-aside recovery copies to retain per session.
/// Older ones are pruned on each new backup, so a session can never
/// accumulate unbounded copies of a snapshot that keeps failing to parse.
pub const BACKUP_KEEP: usize = 5;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum DirSnapshot {
    Right,
    Down,
}

impl From<SplitDir> for DirSnapshot {
    fn from(dir: SplitDir) -> Self {
        match dir {
            SplitDir::Right => DirSnapshot::Right,
            SplitDir::Down => DirSnapshot::Down,
        }
    }
}

impl From<DirSnapshot> for SplitDir {
    fn from(dir: DirSnapshot) -> Self {
        match dir {
            DirSnapshot::Right => SplitDir::Right,
            DirSnapshot::Down => SplitDir::Down,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
enum LayoutSnapshot {
    /// Index into the owning [`ScreenSnapshot::panes`].
    Leaf(usize),
    Split {
        dir: DirSnapshot,
        ratio: f32,
        a: Box<LayoutSnapshot>,
        b: Box<LayoutSnapshot>,
    },
}

/// Enough of a `RemoteSpec` to reattach the same `mtyxd-remote` session on
/// restore. `local_binary_path` is persisted too even though it's really
/// a cache artifact from `ssh_bootstrap` (a frontend concern, which
/// `persist.rs`/`Mux::restore_session` otherwise know nothing about) -
/// restore happens inside `mux-core`, with no Go toolchain access of its
/// own, so reusing the same cached path is the only option; if that file
/// is gone or stale, `open_remote_pty`'s upload step fails cleanly and
/// the user reconnects manually via `mtyx ssh <host>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RemoteTabSnapshot {
    host: String,
    slot: String,
    session_id: String,
    local_binary_path: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct TabSnapshot {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    remote: Option<RemoteTabSnapshot>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PaneSnapshot {
    #[serde(default)]
    name: Option<String>,
    tabs: Vec<TabSnapshot>,
    active_tab_index: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct ScreenSnapshot {
    #[serde(default)]
    name: Option<String>,
    layout: LayoutSnapshot,
    panes: Vec<PaneSnapshot>,
    active_pane_index: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct WorkspaceSnapshot {
    name: String,
    screens: Vec<ScreenSnapshot>,
    active_screen: usize,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    icon: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SessionSnapshot {
    workspaces: Vec<WorkspaceSnapshot>,
    active_workspace: usize,
}

impl SessionSnapshot {
    pub fn is_empty(&self) -> bool {
        self.workspaces.is_empty()
    }

    /// Issue #95: an unloadable snapshot is never overwritten in place.
    /// If the file EXISTS but cannot be read or parsed (truncated/torn
    /// write, schema drift), it is renamed aside into
    /// `session-backups/<session>.<unix-ts>.json` (keeping the last
    /// [`BACKUP_KEEP`]) and `None` is returned so the caller starts fresh.
    /// A missing file is the ordinary first-run case: nothing to do, and
    /// nothing on disk is touched.
    pub fn load(path: &Path) -> Option<Self> {
        // Issue #87: mirror the runtime-dir discipline on the sessions
        // dir at load time too, so a pre-existing (or concurrently
        // recreated) dir is tightened before we read a snapshot out of
        // it. Best-effort: an unwritable dir should not make an existing
        // snapshot unreadable.
        if let Some(dir) = path.parent() {
            let _ = crate::platform::restrict_directory(dir);
        }
        let contents = match std::fs::read_to_string(path) {
            Ok(contents) => contents,
            // Absent: the ordinary first-run case. Leave the filesystem
            // alone and report nothing to restore.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            // Present but unreadable (e.g. a torn write left invalid
            // UTF-8): preserve it rather than let the next save clobber
            // it, then start fresh.
            Err(_) => {
                backup_unloadable_snapshot(path);
                return None;
            }
        };
        match serde_json::from_str(&contents) {
            Ok(snapshot) => Some(snapshot),
            Err(_) => {
                backup_unloadable_snapshot(path);
                None
            }
        }
    }

    /// Writes atomically (write-to-temp then rename) so a crash or a
    /// concurrent read never observes a truncated file.
    ///
    /// Issue #87: snapshots name cwds, workspaces and remote SSH hosts,
    /// so the `sessions/` dir is `restrict_directory`d (0700) and the
    /// temp file `restrict_file`d (0600) before the rename lands it at
    /// the canonical name — the same discipline the runtime dir already
    /// uses. The rename preserves the temp file's mode, so the final
    /// snapshot is 0600 too.
    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
            crate::platform::restrict_directory(dir)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        crate::platform::restrict_file(&tmp)?;
        std::fs::rename(&tmp, path)
    }
}

/// Issue #95: the name of a session's snapshot without its extension
/// (the `<session>` half of `<session>.<ts>.json`). `None` for a path with
/// no UTF-8 file stem.
fn session_stem(path: &Path) -> Option<&str> {
    path.file_stem()?.to_str()
}

/// Issue #95: parse the unix-second timestamp out of a backup filename
/// (`<session>.<ts>.json`, or `<session>.<ts>-<n>.json` for a same-second
/// collision). Returns `None` for anything that is not this session's
/// backup, so pruning can never touch an unrelated file.
fn backup_timestamp(file_name: &str, session: &str) -> Option<u64> {
    let rest = file_name.strip_prefix(session)?.strip_prefix('.')?.strip_suffix(".json")?;
    let ts = rest.split('-').next()?;
    ts.parse().ok()
}

/// Issue #95: move an unloadable snapshot into the backup dir, never
/// deleting it, then prune that session's older copies. Returns the backup
/// path on success.
///
/// Best-effort by design: if the rename fails (e.g. a read-only state dir)
/// we return `None` and leave the original in place — the shutdown guard in
/// `Mux::write_snapshot_to` is what stops a later save from clobbering it.
pub fn backup_unloadable_snapshot(path: &Path) -> Option<PathBuf> {
    let session = session_stem(path)?;
    let dir = crate::platform::session_backup_dir_for(path);
    std::fs::create_dir_all(&dir).ok()?;
    // Issue #87 discipline, extended to the backup dir: it holds the same
    // cwds/hosts as the snapshot, so it is 0700 and each copy 0600.
    let _ = crate::platform::restrict_directory(&dir);

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // A same-second collision (two corrupt snapshots read back to back)
    // must not clobber the first backup; suffix a counter.
    let mut dest = dir.join(format!("{session}.{ts}.json"));
    let mut n = 1u32;
    while dest.exists() {
        dest = dir.join(format!("{session}.{ts}-{n}.json"));
        n += 1;
    }
    std::fs::rename(path, &dest).ok()?;
    let _ = crate::platform::restrict_file(&dest);
    prune_backups(&dir, session, BACKUP_KEEP);
    Some(dest)
}

/// Issue #95: retain the newest `keep` backups for `session`, removing
/// older ones. Only files that parse as this session's backups are ever
/// considered for removal.
pub fn prune_backups(backup_dir: &Path, session: &str, keep: usize) {
    let Ok(entries) = std::fs::read_dir(backup_dir) else { return };
    let mut backups: Vec<(u64, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some(ts) = backup_timestamp(name, session) {
            backups.push((ts, entry.path()));
        }
    }
    // Newest first; the path breaks ties deterministically for
    // same-second copies (`...-1`, `...-2`).
    backups.sort_by(|a, b| (b.0, &b.1).cmp(&(a.0, &a.1)));
    for (_, stale) in backups.into_iter().skip(keep) {
        let _ = std::fs::remove_file(stale);
    }
}

pub fn capture(state: &State) -> SessionSnapshot {
    SessionSnapshot {
        active_workspace: state.active_workspace,
        workspaces: state
            .workspaces
            .iter()
            .map(|ws| WorkspaceSnapshot {
                name: ws.name.clone(),
                active_screen: ws.active_screen,
                screens: ws.screens.iter().map(|screen| capture_screen(state, screen)).collect(),
                color: ws.color.map(|c| format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b)),
                icon: ws.icon.as_ref().map(|icon| icon.as_str().to_string()),
            })
            .collect(),
    }
}

fn capture_screen(state: &State, screen: &Screen) -> ScreenSnapshot {
    let mut pane_ids = Vec::new();
    screen.root.pane_ids(&mut pane_ids);
    pane_ids.retain(|pid| state.panes.contains_key(pid));
    // Issue #196: a leaf whose pane is gone has no index. Aliasing it
    // onto 0 (`unwrap_or(0)`) recorded two `Leaf(0)` nodes for a `panes`
    // vector shorter than the leaf count, and restore resolved the
    // second one to a stranger pane while a recorded pane's name/cwd
    // landed on the wrong live pane. `capture_node` drops such a leaf
    // instead; only the active-pane fallback (an index, not a leaf) may
    // default to 0.
    let index_of = |id: PaneId| pane_ids.iter().position(|&p| p == id);

    let panes = pane_ids
        .iter()
        .filter_map(|pid| state.panes.get(pid))
        .map(|pane| PaneSnapshot {
            name: pane.name.clone(),
            active_tab_index: pane.active_tab,
            tabs: pane
                .tabs
                .iter()
                .map(|sid| {
                    let surface = state.surfaces.get(sid);
                    let remote =
                        surface.and_then(|s| s.remote_spec()).map(|spec| RemoteTabSnapshot {
                            host: spec.host,
                            slot: spec.slot,
                            session_id: spec.session_id,
                            local_binary_path: spec
                                .local_binary_path
                                .to_string_lossy()
                                .into_owned(),
                        });
                    TabSnapshot {
                        name: surface.and_then(|s| s.name()),
                        cwd: surface.and_then(|s| s.cwd()),
                        remote,
                    }
                })
                .collect(),
        })
        .collect();

    ScreenSnapshot {
        name: screen.name.clone(),
        active_pane_index: index_of(screen.active_pane).unwrap_or(0),
        // A screen with no live leaf at all still records one leaf (the
        // schema has no empty layout), which restore rebuilds as a single
        // default pane.
        layout: capture_node(&screen.root, &index_of).unwrap_or(LayoutSnapshot::Leaf(0)),
        panes,
    }
}

/// The live shape of `node`: every leaf mapped to its snapshot index. A
/// subtree with no live leaf is left out entirely, so a split that lost
/// one side collapses to the other (what `Node::remove_leaf` does to the
/// live tree) and the recorded tree holds exactly one `Leaf(i)` per
/// `panes[i]`, in tree order. `None` when nothing under `node` survives.
fn capture_node(
    node: &Node,
    index_of: &impl Fn(PaneId) -> Option<usize>,
) -> Option<LayoutSnapshot> {
    match node {
        Node::Leaf(id) => index_of(*id).map(LayoutSnapshot::Leaf),
        Node::Split { dir, ratio, a, b } => {
            match (capture_node(a, index_of), capture_node(b, index_of)) {
                (Some(a), Some(b)) => Some(LayoutSnapshot::Split {
                    dir: (*dir).into(),
                    ratio: *ratio,
                    a: Box::new(a),
                    b: Box::new(b),
                }),
                (a_only, None) => a_only,
                (None, b_only) => b_only,
            }
        }
    }
}

/// Quotes a path as a single POSIX shell word.
pub(crate) fn shell_quote(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

pub(crate) struct RestoreWorkspace<'a> {
    pub name: &'a str,
    pub screens: Vec<RestoreScreen<'a>>,
    pub active_screen: usize,
    pub color: Option<Rgb>,
    pub icon: Option<crate::IconName>,
}

pub(crate) struct RestoreScreen<'a> {
    pub name: Option<&'a str>,
    pub layout: RestoreLayout,
    pub panes: Vec<RestorePane<'a>>,
    pub active_pane_index: usize,
}

pub(crate) enum RestoreLayout {
    Leaf(usize),
    Split { dir: SplitDir, ratio: f32, a: Box<RestoreLayout>, b: Box<RestoreLayout> },
}

pub(crate) struct RestorePane<'a> {
    pub name: Option<&'a str>,
    pub tabs: Vec<RestoreTab<'a>>,
    pub active_tab_index: usize,
}

pub(crate) struct RestoreTab<'a> {
    pub name: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub remote: Option<crate::remote_pty::RemoteSpec>,
}

/// Borrowed, engine-agnostic view of a snapshot for `Mux::restore` to
/// replay — keeps the (de)serialization types above private to this
/// module.
pub(crate) fn workspaces(snapshot: &SessionSnapshot) -> (Vec<RestoreWorkspace<'_>>, usize) {
    let workspaces = snapshot
        .workspaces
        .iter()
        .map(|ws| RestoreWorkspace {
            name: &ws.name,
            active_screen: ws.active_screen,
            color: ws.color.as_deref().and_then(|s| crate::server::parse_hex_color(s).ok()),
            icon: ws.icon.as_deref().and_then(|s| crate::server::parse_workspace_icon(s).ok()),
            screens: ws
                .screens
                .iter()
                .map(|screen| RestoreScreen {
                    name: screen.name.as_deref(),
                    active_pane_index: screen.active_pane_index,
                    layout: restore_layout(&screen.layout),
                    panes: screen
                        .panes
                        .iter()
                        .map(|pane| RestorePane {
                            name: pane.name.as_deref(),
                            active_tab_index: pane.active_tab_index,
                            tabs: pane
                                .tabs
                                .iter()
                                .map(|tab| RestoreTab {
                                    name: tab.name.as_deref(),
                                    cwd: tab.cwd.as_deref(),
                                    remote: tab.remote.as_ref().map(|r| {
                                        crate::remote_pty::RemoteSpec {
                                            host: r.host.clone(),
                                            slot: r.slot.clone(),
                                            session_id: r.session_id.clone(),
                                            local_binary_path: r.local_binary_path.clone().into(),
                                        }
                                    }),
                                })
                                .collect(),
                        })
                        .collect(),
                })
                .collect(),
        })
        .collect();
    (workspaces, snapshot.active_workspace)
}

fn restore_layout(layout: &LayoutSnapshot) -> RestoreLayout {
    match layout {
        LayoutSnapshot::Leaf(i) => RestoreLayout::Leaf(*i),
        LayoutSnapshot::Split { dir, ratio, a, b } => RestoreLayout::Split {
            dir: (*dir).into(),
            ratio: *ratio,
            a: Box::new(restore_layout(a)),
            b: Box::new(restore_layout(b)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn scratch_dir(label: &str) -> PathBuf {
        let n = DIR_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "mtyx_persist_test_{}_{}_{}",
            std::process::id(),
            n,
            label
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    #[test]
    fn shell_quote_handles_spaces_and_single_quotes() {
        assert_eq!(
            shell_quote("/home/matc/Projects/mtyx-linux"),
            "'/home/matc/Projects/mtyx-linux'"
        );
        assert_eq!(shell_quote("/tmp/a b"), "'/tmp/a b'");
        assert_eq!(shell_quote("/tmp/it's"), "'/tmp/it'\\''s'");
    }

    #[test]
    fn round_trips_through_json() {
        let snapshot = SessionSnapshot {
            active_workspace: 0,
            workspaces: vec![WorkspaceSnapshot {
                name: "work".into(),
                active_screen: 0,
                color: None,
                icon: None,
                screens: vec![ScreenSnapshot {
                    name: None,
                    active_pane_index: 1,
                    layout: LayoutSnapshot::Split {
                        dir: DirSnapshot::Right,
                        ratio: 0.5,
                        a: Box::new(LayoutSnapshot::Leaf(0)),
                        b: Box::new(LayoutSnapshot::Leaf(1)),
                    },
                    panes: vec![
                        PaneSnapshot {
                            name: None,
                            active_tab_index: 0,
                            tabs: vec![TabSnapshot {
                                name: None,
                                cwd: Some("/a".into()),
                                remote: None,
                            }],
                        },
                        PaneSnapshot {
                            name: Some("logs".into()),
                            active_tab_index: 0,
                            tabs: vec![TabSnapshot {
                                name: None,
                                cwd: Some("/b".into()),
                                remote: None,
                            }],
                        },
                    ],
                }],
            }],
        };

        let json = serde_json::to_string_pretty(&snapshot).unwrap();
        let restored: SessionSnapshot = serde_json::from_str(&json).unwrap();
        let (workspaces, active_workspace) = self::workspaces(&restored);
        assert_eq!(active_workspace, 0);
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].name, "work");
        assert_eq!(workspaces[0].screens[0].panes.len(), 2);
        assert_eq!(workspaces[0].screens[0].panes[1].name, Some("logs"));
        assert!(matches!(workspaces[0].screens[0].layout, RestoreLayout::Split { .. }));
    }

    /// Issue #95: an unloadable snapshot is renamed aside, not deleted,
    /// and the caller sees a fresh start.
    #[test]
    fn unloadable_snapshot_is_renamed_aside_not_deleted() {
        let dir = scratch_dir("rename_aside");
        let sessions = dir.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let path = sessions.join("main.json");
        std::fs::write(&path, b"{\"workspaces\": [ truncated").unwrap();

        assert!(SessionSnapshot::load(&path).is_none(), "corrupt snapshot must not load");
        assert!(!path.exists(), "corrupt snapshot must be moved, not left to be overwritten");

        let backups: Vec<_> = std::fs::read_dir(dir.join("session-backups"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(backups.len(), 1, "exactly one backup expected, got {backups:?}");
        assert!(backups[0].starts_with("main."), "named <session>.<ts>.json: {backups:?}");
        assert!(backups[0].ends_with(".json"));
    }

    /// Issue #95: a missing file is the ordinary first-run case — no
    /// backup dir is created and nothing is touched.
    #[test]
    fn missing_snapshot_is_not_backed_up() {
        let dir = scratch_dir("missing");
        let path = dir.join("sessions").join("main.json");
        assert!(SessionSnapshot::load(&path).is_none());
        assert!(!dir.join("session-backups").exists());
    }

    /// Issue #95: pruning keeps only the newest `keep` copies and never
    /// removes a same-named file belonging to a different session.
    #[test]
    fn pruning_retains_newest_and_ignores_other_sessions() {
        let dir = scratch_dir("prune");
        let backups = dir.join("session-backups");
        std::fs::create_dir_all(&backups).unwrap();
        for ts in 1..=8u64 {
            std::fs::write(backups.join(format!("main.{ts}.json")), b"x").unwrap();
        }
        // A sibling session's backup and an unrelated file must survive.
        std::fs::write(backups.join("work.1.json"), b"x").unwrap();
        std::fs::write(backups.join("notes.txt"), b"x").unwrap();

        prune_backups(&backups, "main", 5);

        let mut remaining: Vec<u64> = std::fs::read_dir(&backups)
            .unwrap()
            .flatten()
            .filter_map(|e| backup_timestamp(&e.file_name().to_string_lossy(), "main"))
            .collect();
        remaining.sort_unstable();
        assert_eq!(remaining, vec![4, 5, 6, 7, 8], "newest five retained");
        assert!(backups.join("work.1.json").exists(), "other session untouched");
        assert!(backups.join("notes.txt").exists(), "unrelated file untouched");
    }

    /// Issue #144: historical session snapshot fixtures from shipped 0.x
    /// releases (including early pre-color/pre-icon/pre-remote snapshots and
    /// later remote-workspace snapshots) must load cleanly on 1.x without
    /// triggering the corrupt-snapshot backup path.
    #[test]
    fn historical_0x_session_snapshots_load_and_migrate_cleanly() {
        let dir = scratch_dir("migration_snapshots");
        let sessions = dir.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

        // v0.5.0-era snapshot: no `color`, `icon`, or `remote` keys in JSON
        let v05_json = r#"{
            "workspaces": [
                {
                    "name": "main",
                    "active_screen": 0,
                    "screens": [
                        {
                            "active_pane_index": 0,
                            "layout": { "Leaf": 0 },
                            "panes": [
                                {
                                    "active_tab_index": 0,
                                    "tabs": [
                                        { "cwd": "/home/dev/repo" }
                                    ]
                                }
                            ]
                        }
                    ]
                }
            ],
            "active_workspace": 0
        }"#;
        let v05_path = sessions.join("v05.json");
        std::fs::write(&v05_path, v05_json).unwrap();
        let snap05 = SessionSnapshot::load(&v05_path).expect("v0.5 snapshot must load");
        let (ws05, active05) = self::workspaces(&snap05);
        assert_eq!(active05, 0);
        assert_eq!(ws05.len(), 1);
        assert_eq!(ws05[0].name, "main");
        assert_eq!(ws05[0].screens[0].panes[0].tabs[0].cwd, Some("/home/dev/repo"));

        // v0.17.0-era snapshot: workspace color/icon + remote SSH tab + split tree
        let v17_json = r##"{
            "workspaces": [
                {
                    "name": "remote-prod",
                    "active_screen": 0,
                    "color": "#7aa2f7",
                    "icon": "robot",
                    "screens": [
                        {
                            "name": "primary",
                            "active_pane_index": 1,
                            "layout": {
                                "Split": {
                                    "dir": "Right",
                                    "ratio": 0.6,
                                    "a": { "Leaf": 0 },
                                    "b": { "Leaf": 1 }
                                }
                            },
                            "panes": [
                                {
                                    "name": "ssh-pane",
                                    "active_tab_index": 0,
                                    "tabs": [
                                        {
                                            "name": "prod-box",
                                            "cwd": "/srv/app",
                                            "remote": {
                                                "host": "ops@prod.example.com",
                                                "slot": "mtyx",
                                                "session_id": "mtyx-1700000000",
                                                "local_binary_path": "/home/ops/.cache/mattyx/mtyxd-remote-linux-amd64"
                                            }
                                        }
                                    ]
                                },
                                {
                                    "name": "local-logs",
                                    "active_tab_index": 0,
                                    "tabs": [
                                        { "name": "tail", "cwd": "/var/log" }
                                    ]
                                }
                            ]
                        }
                    ]
                }
            ],
            "active_workspace": 0
        }"##;
        let v17_path = sessions.join("v17.json");
        std::fs::write(&v17_path, v17_json).unwrap();
        let snap17 = SessionSnapshot::load(&v17_path).expect("v0.17 snapshot must load");
        let (ws17, _) = self::workspaces(&snap17);
        assert_eq!(ws17[0].name, "remote-prod");
        assert!(ws17[0].icon.is_some());
        assert!(ws17[0].screens[0].panes[0].tabs[0].remote.is_some());

        // Extracted per-tag fixtures (scripts/extract-migration-fixtures.sh,
        // issue #144 review F1): every era snapshot shape dropped into
        // tests/fixtures/ must load and migrate cleanly on current main.
        // The committed set covers the representative eras pinned above
        // (v0.5/v0.10/v0.17/v0.22/v0.27); the extractor produces the
        // remaining tags mechanically (deferred operator work). Only
        // `*-session.json` files are ours -- the fixtures dir is shared
        // with the agent-state screen captures. Fixtures are staged into
        // the scratch dir first so `SessionSnapshot::load`'s
        // directory-tightening side effect never touches the repo tree.
        let fixtures_dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        if fixtures_dir.is_dir() {
            let mut entries: Vec<_> = std::fs::read_dir(&fixtures_dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.file_name().unwrap().to_string_lossy().ends_with("-session.json")
                })
                .collect();
            entries.sort();
            assert!(
                !entries.is_empty(),
                "no *-session.json fixtures found; run scripts/extract-migration-fixtures.sh"
            );
            for path in entries {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                let staged = sessions.join(&name);
                std::fs::copy(&path, &staged).unwrap();
                let snapshot = SessionSnapshot::load(&staged).unwrap_or_else(|| {
                    panic!("{name}: extracted snapshot must load on current main")
                });
                let (ws, _) = self::workspaces(&snapshot);
                assert!(!ws.is_empty(), "{name}: workspaces must survive migration");
            }
        }
        assert!(!dir.join("session-backups").exists(), "no backups should be created for valid 0.x snapshots");
    }

    fn test_pane(id: PaneId, name: &str) -> crate::model::Pane {
        crate::model::Pane {
            id,
            name: Some(name.into()),
            tabs: vec![],
            active_tab: 0,
            active_at: 0,
            worktrees: vec![],
        }
    }

    /// Leaf indices of a recorded layout, in tree order.
    fn leaf_indices(layout: &LayoutSnapshot) -> Vec<usize> {
        fn walk(node: &LayoutSnapshot, out: &mut Vec<usize>) {
            match node {
                LayoutSnapshot::Leaf(i) => out.push(*i),
                LayoutSnapshot::Split { a, b, .. } => {
                    walk(a, out);
                    walk(b, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(layout, &mut out);
        out
    }

    fn test_screen(root: Node, active_pane: PaneId) -> State {
        use crate::model::{Screen, Workspace};
        use std::collections::HashMap;
        State {
            workspaces: vec![Workspace {
                id: 10,
                name: "w".into(),
                screens: vec![Screen { id: 20, name: None, root, active_pane, zoomed: None }],
                active_screen: 0,
                color: None,
                icon: None,
            }],
            active_workspace: 0,
            panes: HashMap::new(),
            surfaces: HashMap::new(),
        }
    }

    #[test]
    fn capture_screen_tolerates_stale_active_pane_and_missing_leaf() {
        let mut state = test_screen(
            Node::Split {
                dir: SplitDir::Right,
                ratio: 0.5,
                a: Box::new(Node::Leaf(1)),
                // Leaf 2 is missing from `state.panes`.
                b: Box::new(Node::Leaf(2)),
            },
            // Active pane 999 is not present in `root`.
            999,
        );
        state.panes.insert(1, test_pane(1, "p1"));

        let snapshot = capture(&state);
        let screen = &snapshot.workspaces[0].screens[0];
        assert_eq!(screen.active_pane_index, 0);
        assert_eq!(screen.panes.len(), 1);
        assert_eq!(screen.panes[0].name.as_deref(), Some("p1"));
        // Issue #196: the split lost its "b" side, so it collapses to
        // the one surviving leaf - never a second `Leaf(0)` beside it.
        assert_eq!(leaf_indices(&screen.layout), vec![0]);
    }

    /// Issue #196: 2 live + 1 stale pane. The stale leaf is dropped from
    /// the recorded layout and its split collapsed, so the layout holds
    /// exactly one `Leaf(i)` per `panes[i]` and restore replays the two
    /// live panes with the surviving split's geometry. (The old
    /// `unwrap_or(0)` recorded `Leaf(0)` twice here.)
    #[test]
    fn capture_screen_drops_a_stale_leaf_instead_of_aliasing_it_onto_index_0() {
        let mut state = test_screen(
            Node::Split {
                dir: SplitDir::Right,
                ratio: 0.4,
                a: Box::new(Node::Leaf(1)),
                b: Box::new(Node::Split {
                    dir: SplitDir::Down,
                    ratio: 0.3,
                    // Leaf 2 is missing from `state.panes`.
                    a: Box::new(Node::Leaf(2)),
                    b: Box::new(Node::Leaf(3)),
                }),
            },
            3,
        );
        state.panes.insert(1, test_pane(1, "p1"));
        state.panes.insert(3, test_pane(3, "p3"));

        let snapshot = capture(&state);
        let screen = &snapshot.workspaces[0].screens[0];
        assert_eq!(screen.active_pane_index, 1);
        assert_eq!(screen.panes.len(), 2);
        assert_eq!(screen.panes[0].name.as_deref(), Some("p1"));
        assert_eq!(screen.panes[1].name.as_deref(), Some("p3"));
        assert_eq!(leaf_indices(&screen.layout), vec![0, 1]);
        match &screen.layout {
            // The inner split lost its "a" side and collapses to Leaf(3)'s
            // index; the outer split keeps its own ratio.
            LayoutSnapshot::Split { dir, ratio, a, b } => {
                assert!(matches!(dir, DirSnapshot::Right));
                assert!((ratio - 0.4).abs() < 1e-6);
                assert!(matches!(**a, LayoutSnapshot::Leaf(0)));
                assert!(matches!(**b, LayoutSnapshot::Leaf(1)));
            }
            LayoutSnapshot::Leaf(i) => panic!("expected the surviving split, got Leaf({i})"),
        }
    }

    /// Issue #196: the degenerate case - no leaf of the screen is live -
    /// records a single leaf with no panes, which restore rebuilds as one
    /// default pane rather than a tree of `Leaf(0)` strangers.
    #[test]
    fn capture_screen_with_no_live_leaf_records_a_single_leaf() {
        let state = test_screen(
            Node::Split {
                dir: SplitDir::Right,
                ratio: 0.5,
                a: Box::new(Node::Leaf(1)),
                b: Box::new(Node::Leaf(2)),
            },
            1,
        );

        let snapshot = capture(&state);
        let screen = &snapshot.workspaces[0].screens[0];
        assert!(screen.panes.is_empty());
        assert_eq!(screen.active_pane_index, 0);
        assert_eq!(leaf_indices(&screen.layout), vec![0]);
    }
}
