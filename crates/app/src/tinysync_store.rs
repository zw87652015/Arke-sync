//! App-wide reactive state and RPC job runner for TinySync folders.
//!
//! - Lives as a GPUI [`Global`] ([`TinySyncState`]) observed through [`crate::redraw::Stores::TINYSYNC`].
//! - Never auto-launches `TinySync.App`: when `%APPDATA%\TinySync` is absent, does nothing at all;
//!   when `TinySync.App` is closed, reads `config.json` and `<pairId>.summary.json` directly from
//!   disk and stays passive until the user explicitly triggers an action.
//! - Active operations register with [`crate::op_center::OpCenter`] so the existing top-bar
//!   progress ring displays byte progress, throughput and cancellation.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use arke_core::Fs as _;
use arke_core::entry::{CloudSync, Entry};
use arke_core::tinysync::{
    AppConfig, PairConfig, PairStatusSummary, Placement, RpcConflictResolution, RpcEnvelope,
    RpcPreviewDto, RpcRequest, SyncMode, SyncRuleChoice, ZoneMap, logical_file_name,
};
use gpui::{App, BorrowAppContext as _, Global};
use rust_i18n::t;

use crate::op_center::OpCenter;
use crate::platform::{paths, spawn_thread, sys};
use crate::shell::OpOutcome;

/// What kind of user decision a folder currently waits on (drives the 26 px inline action bar).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DecisionKind {
    /// Placeholder rules were edited; automatic sync for this pair is paused until applied/resumed.
    RulesPaused,
    /// Local deletions are withheld until confirmed or restored (`ConfirmDeletes`).
    PendingDeletes { count: usize },
    /// Unresolved `KeepBoth` conflict copies exist in this pair.
    Conflicts { count: usize },
    /// Safety brake or missing folder identity marker paused automatic sync.
    SafetyPaused {
        count: usize,
        identity_missing: bool,
        message: String,
    },
}

/// Banner model for the 26 px on-demand decision strip above the file list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DecisionBanner {
    pub(crate) pair_id: String,
    pub(crate) pair_name: String,
    pub(crate) kind: DecisionKind,
}

/// Cached background probe result for a subfolder inside a TinySync pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubtreePresence {
    /// Contains at least one downloaded real file on local disk.
    HasLocalFiles,
    /// Contains only `.tinysync-placeholder` stubs (zero real files).
    OnlyPlaceholders,
    /// Empty folder tree (no user files or placeholders).
    Empty,
}

/// Snapshot of one TinySync pair scoped to a folder currently shown in a pane.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent live flags from the daemon and summary snapshot"
)]
#[derive(Clone)]
pub(crate) struct PairFolderContext {
    pub(crate) pair: PairConfig,
    /// Relative backslash path of the viewed folder inside `pair.left` (`""` at root).
    pub(crate) rel_dir: String,
    pub(crate) zones: ZoneMap,
    pub(crate) summary: Option<PairStatusSummary>,
    pub(crate) folder_presence: Arc<HashMap<PathBuf, SubtreePresence>>,
    pub(crate) running: bool,
    pub(crate) queued: bool,
    pub(crate) auto_held: bool,
    pub(crate) daemon_online: bool,
}

impl PairFolderContext {
    /// Relative path inside `pair.left` for a child `logical_name` (`"sub\a.txt"` or `"a.txt"`).
    pub(crate) fn child_rel(&self, logical_name: &str) -> String {
        let clean = logical_name.trim_matches(['\\', '/']);
        if self.rel_dir.is_empty() {
            clean.to_owned()
        } else if clean.is_empty() {
            self.rel_dir.clone()
        } else {
            format!("{}\\{clean}", self.rel_dir)
        }
    }

    /// Computes the single 16 px badge override and localized tooltip for `entry` in this folder.
    #[expect(
        clippy::too_many_lines,
        reason = "maps all TinySync live, rule and placeholder states to a single badge"
    )]
    pub(crate) fn item_badge(&self, entry: &Entry) -> (Option<CloudSync>, Option<String>) {
        let logical = logical_file_name(&entry.name);
        let rel = self.child_rel(logical);
        let pair_id = self.pair.id_key();

        // 1. Reverse DeviceOnly placeholder from another PC.
        if let Some(meta) = &entry.placeholder
            && meta.is_remote_device_marker(&pair_id)
        {
            let machine = if meta.machine.is_empty() {
                t!("tinysync.other_device").into_owned()
            } else {
                meta.machine.to_string()
            };
            return (
                Some(CloudSync::RemoteDeviceOnly),
                Some(t!("cloud.remote_device", machine = machine).into_owned()),
            );
        }

        // 2. Explicit failure or unresolved conflict recorded in the latest summary.
        if let Some(sum) = &self.summary {
            if let Some(failed) = sum
                .failed_items
                .iter()
                .find(|f| f.rel_path.eq_ignore_ascii_case(&rel))
            {
                return (
                    Some(CloudSync::NotSynced),
                    Some(t!("cloud.sync_failed", reason = failed.message.as_str()).into_owned()),
                );
            }
            let is_conflict = sum.conflicts.iter().any(|c| {
                c.conflict_rel_path.eq_ignore_ascii_case(&rel)
                    || c.original_rel_path.eq_ignore_ascii_case(&rel)
            });
            if is_conflict {
                return (
                    Some(CloudSync::NotSynced),
                    Some(t!("cloud.conflict").into_owned()),
                );
            }
        }

        let effective = self.zones.effective_choice(&rel);
        let explicit = self.zones.explicit_choice(&rel) != SyncRuleChoice::Inherit;

        // 3. Local-only (`Upload = DeviceOnly`): never uploaded to the remote folder.
        if effective == SyncRuleChoice::LocalOnly {
            return (
                Some(CloudSync::LocalOnly),
                Some(with_rule_line(
                    &t!("cloud.local_only"),
                    explicit,
                    &t!("cloud.rule_local_only"),
                )),
            );
        }

        // 4. Folder badge: reflects both the folder's rule and whether real local files remain inside.
        if entry.is_dir_like() {
            return self.dir_badge(&rel, effective, explicit);
        }

        // 5. Unhydrated placeholder file on disk.
        if entry.is_tinysync_stub() {
            let show_rule = explicit && effective == SyncRuleChoice::OnDemand;
            return (
                Some(CloudSync::OnlineOnly),
                Some(with_rule_line(
                    &t!("tinysync.tip_online_file"),
                    show_rule,
                    &t!("cloud.rule_online"),
                )),
            );
        }

        // 6. Real file on disk: detect unsynced local modifications since LastSuccessUtc.
        let modified_after_sync = self
            .summary
            .as_ref()
            .and_then(PairStatusSummary::last_success_time)
            .zip(entry.modified)
            .is_some_and(|(last_ok, mtime)| {
                let tol = Duration::from_secs_f64(self.pair.time_tolerance_seconds.max(0.0));
                mtime > last_ok + tol
            });

        if modified_after_sync {
            if self.running || (self.daemon_online && !self.auto_held) {
                return (
                    Some(CloudSync::Syncing),
                    Some(t!("cloud.syncing").into_owned()),
                );
            }
            return (
                Some(CloudSync::LocalDirty),
                Some(t!("cloud.local_dirty").into_owned()),
            );
        }

        // 7. Clean real file on disk:
        //    - One-way modes (Mirror / Backup): hollow green check (`Local`).
        //    - Two-way `OnDemand` (downloaded temporarily, can free up space): hollow green check (`Local`).
        //    - Two-way `KeepLocal` (always kept on this device): solid green check (`Pinned`).
        if self.pair.mode != SyncMode::TwoWay {
            return (Some(CloudSync::Local), Some(t!("cloud.local").into_owned()));
        }
        if effective == SyncRuleChoice::OnDemand {
            (
                Some(CloudSync::Local),
                Some(with_rule_line(
                    &t!("tinysync.tip_hydrated_file"),
                    explicit,
                    &t!("cloud.rule_online"),
                )),
            )
        } else {
            (
                Some(CloudSync::Pinned),
                Some(with_rule_line(
                    &t!("tinysync.tip_pinned"),
                    explicit,
                    &t!("cloud.rule_keep"),
                )),
            )
        }
    }

    fn dir_badge(
        &self,
        rel: &str,
        effective: SyncRuleChoice,
        explicit: bool,
    ) -> (Option<CloudSync>, Option<String>) {
        if self.pair.mode != SyncMode::TwoWay {
            return (Some(CloudSync::Local), Some(t!("cloud.local").into_owned()));
        }
        let full_dir = self.pair.left.join(rel);
        let presence = self.folder_presence.get(&full_dir).copied();
        match effective {
            SyncRuleChoice::OnDemand => {
                if presence == Some(SubtreePresence::HasLocalFiles) {
                    let mut tip = t!("tinysync.tip_hydrated_folder").into_owned();
                    if explicit {
                        tip.push('\n');
                        tip.push_str(&t!("cloud.rule_online"));
                    }
                    (Some(CloudSync::Local), Some(tip))
                } else {
                    let mut tip = t!("tinysync.tip_online_folder").into_owned();
                    if explicit {
                        tip.push('\n');
                        tip.push_str(&t!("cloud.rule_online"));
                    }
                    (Some(CloudSync::OnlineOnly), Some(tip))
                }
            }
            _ => {
                if presence == Some(SubtreePresence::OnlyPlaceholders) {
                    let mut tip = t!("tinysync.tip_online_folder").into_owned();
                    if explicit {
                        tip.push('\n');
                        tip.push_str(&t!("cloud.rule_keep"));
                    }
                    (Some(CloudSync::OnlineOnly), Some(tip))
                } else {
                    let mut tip = t!("tinysync.tip_pinned").into_owned();
                    if explicit {
                        tip.push('\n');
                        tip.push_str(&t!("cloud.rule_keep"));
                    }
                    (Some(CloudSync::Pinned), Some(tip))
                }
            }
        }
    }

    /// Short localized name of the parent folder's effective rule for `Follow parent folder (current: ...)`.
    pub(crate) fn parent_rule_label(&self, rel: &str) -> String {
        match self.zones.effective_choice(parent_rel(rel)) {
            SyncRuleChoice::KeepLocal | SyncRuleChoice::Inherit => {
                t!("tinysync.mode_keep_local").into_owned()
            }
            SyncRuleChoice::OnDemand => t!("tinysync.mode_on_demand").into_owned(),
            SyncRuleChoice::LocalOnly => t!("tinysync.mode_local_only").into_owned(),
        }
    }

    /// Whether `rel` is eligible for "Free up space" (TwoWay `OnDemand`, and for folders not already freed).
    pub(crate) fn can_free_up(&self, rel: &str, is_dir: bool) -> bool {
        if self.pair.mode != SyncMode::TwoWay
            || self.zones.placement_for(rel) != Placement::OnlineOnly
        {
            return false;
        }
        if is_dir {
            let full_dir = self.pair.left.join(rel);
            !matches!(
                self.folder_presence.get(&full_dir),
                Some(SubtreePresence::OnlyPlaceholders | SubtreePresence::Empty)
            )
        } else {
            true
        }
    }
}

fn parent_rel(rel: &str) -> &str {
    match rel.rfind(['\\', '/']) {
        Some(ix) => &rel[..ix],
        None => "",
    }
}

fn with_rule_line(base: &str, explicit: bool, rule: &str) -> String {
    if explicit {
        format!("{base}\n{rule}")
    } else {
        base.to_owned()
    }
}

/// Shared reactive snapshot of TinySync's configuration, summaries and live IPC state.
#[derive(Clone, Default)]
pub(crate) struct TinySyncState {
    pub(crate) rev: u64,
    pub(crate) config: Arc<AppConfig>,
    pub(crate) zones: Arc<HashMap<String, ZoneMap>>,
    pub(crate) summaries: Arc<HashMap<String, PairStatusSummary>>,
    pub(crate) live: Arc<HashMap<String, arke_core::tinysync::RpcPairLiveStateDto>>,
    pub(crate) folder_presence: Arc<HashMap<PathBuf, SubtreePresence>>,
    pub(crate) in_flight: Arc<parking_lot::Mutex<HashSet<(u64, PathBuf)>>>,
    pub(crate) daemon_online: bool,
    pub(crate) app_available: bool,
    pub(crate) pipe: Arc<str>,
}

impl Global for TinySyncState {}

impl TinySyncState {
    /// Current snapshot (empty default if TinySync isn't configured or in isolated tests).
    pub(crate) fn get(cx: &App) -> Self {
        cx.try_global::<Self>().cloned().unwrap_or_default()
    }

    /// Starts background file/IPC watching when `%APPDATA%\TinySync` exists. Never starts TinySync.
    pub(crate) fn init(cx: &mut App) {
        if cfg!(test) {
            return;
        }
        let Some(cfg_file) = paths::tinysync_config_file() else {
            return;
        };
        let Some(cfg_dir) = cfg_file.parent().map(Path::to_path_buf) else {
            return;
        };
        if !cfg_dir.is_dir() {
            return;
        }

        let pipe: Arc<str> = Arc::from(sys::tinysync_pipe_path(sys::current_user_sid().as_deref()));
        let (tx, rx) = flume::unbounded::<Self>();

        cx.spawn(async move |cx| {
            while let Ok(mut next) = rx.recv_async().await {
                cx.update(|cx| {
                    next.rev = Self::get(cx).rev.wrapping_add(1);
                    cx.set_global(next);
                });
            }
        })
        .detach();

        let state_dir = paths::tinysync_state_dir();
        spawn_thread("tinysync-bridge", move || {
            run_bridge_worker(&cfg_file, &cfg_dir, state_dir.as_deref(), &pipe, &tx);
        });
    }

    /// Finds the TinySync pair context covering `dir`, if `dir` is inside a pair's `Left` folder
    /// (and not inside `.tinysync` internal metadata).
    pub(crate) fn pair_at(&self, dir: &Path) -> Option<PairFolderContext> {
        if self.config.pairs.is_empty() {
            return None;
        }
        let (pair, rel_dir) = self.config.pair_for_left_path(dir)?;
        if rel_dir
            .split('\\')
            .next()
            .is_some_and(|first| first.eq_ignore_ascii_case(arke_core::tinysync::META_DIR))
        {
            return None;
        }
        let id = pair.id_key();
        let zones = self
            .zones
            .get(&id)
            .cloned()
            .unwrap_or_else(|| ZoneMap::new(pair));
        let summary = self.summaries.get(&id).cloned();
        let live = self.live.get(&id);
        let running = live.is_some_and(|l| l.running);
        let queued = live.is_some_and(|l| l.queued);
        let auto_held = live.map_or_else(
            || summary.as_ref().is_some_and(|s| s.auto_held),
            |l| l.auto_held,
        );
        Some(PairFolderContext {
            pair: pair.clone(),
            rel_dir,
            zones,
            summary,
            folder_presence: Arc::clone(&self.folder_presence),
            running,
            queued,
            auto_held,
            daemon_online: self.daemon_online,
        })
    }

    /// Quiet status suffix for the bottom status row (`status_chip.rs`), never adding height.
    pub(crate) fn folder_status_text(&self, dir: &Path) -> Option<String> {
        let ctx = self.pair_at(dir)?;
        if ctx.running || ctx.queued {
            return Some(t!("tinysync.status_syncing").into_owned());
        }
        let status = self
            .live
            .get(&ctx.pair.id_key())
            .and_then(|l| l.last_status.as_deref())
            .or_else(|| ctx.summary.as_ref().map(|s| s.last_status.as_str()))
            .unwrap_or("");
        if status.eq_ignore_ascii_case("Offline") {
            return Some(t!("tinysync.status_offline").into_owned());
        }
        if !self.daemon_online {
            return Some(t!("tinysync.status_stopped").into_owned());
        }
        if status.eq_ignore_ascii_case("UpToDate") {
            return Some(t!("tinysync.status_synced").into_owned());
        }
        None
    }

    /// Returns a 26 px decision banner model only when user confirmation/action is needed.
    pub(crate) fn decision_banner(&self, dir: &Path) -> Option<DecisionBanner> {
        let ctx = self.pair_at(dir)?;
        let pair_id = ctx.pair.id.clone();
        let pair_name = ctx.pair.name.clone();
        if let Some(sum) = &ctx.summary {
            if sum.last_status.eq_ignore_ascii_case("SafetyBrake") {
                let count = sum
                    .safety_brake
                    .as_ref()
                    .map_or(0, |b| b.planned_deletes_left + b.planned_deletes_right);
                return Some(DecisionBanner {
                    pair_id,
                    pair_name,
                    kind: DecisionKind::SafetyPaused {
                        count,
                        identity_missing: false,
                        message: sum.last_message.clone(),
                    },
                });
            }
            if sum.last_status.eq_ignore_ascii_case("NeedsAttention")
                && sum.last_message.to_ascii_lowercase().contains("marker")
            {
                return Some(DecisionBanner {
                    pair_id,
                    pair_name,
                    kind: DecisionKind::SafetyPaused {
                        count: 0,
                        identity_missing: true,
                        message: sum.last_message.clone(),
                    },
                });
            }
            if !sum.pending_delete_groups.is_empty() {
                return Some(DecisionBanner {
                    pair_id,
                    pair_name,
                    kind: DecisionKind::PendingDeletes {
                        count: sum
                            .pending_deletes
                            .len()
                            .max(sum.pending_delete_groups.len()),
                    },
                });
            }
            if !sum.conflicts.is_empty() {
                return Some(DecisionBanner {
                    pair_id,
                    pair_name,
                    kind: DecisionKind::Conflicts {
                        count: sum.conflicts.len(),
                    },
                });
            }
        }
        if ctx.auto_held {
            return Some(DecisionBanner {
                pair_id,
                pair_name,
                kind: DecisionKind::RulesPaused,
            });
        }
        None
    }

    /// Reloads disk snapshot once (called right after an RPC finishes so UI reflects new summaries immediately).
    pub(crate) fn reload_from_disk(cx: &mut App) {
        if cfg!(test) {
            return;
        }
        let Some(cfg_file) = paths::tinysync_config_file() else {
            return;
        };
        let state_dir = paths::tinysync_state_dir();
        let prev = Self::get(cx);
        let pipe = if prev.pipe.is_empty() {
            Arc::from(sys::tinysync_pipe_path(sys::current_user_sid().as_deref()))
        } else {
            Arc::clone(&prev.pipe)
        };
        let (tx, rx) = flume::bounded(1);
        spawn_thread("tinysync-reload", move || {
            let mut snap = load_disk_snapshot(&cfg_file, state_dir.as_deref(), &pipe);
            snap.live = prev.live;
            let _ = tx.send(snap);
        });
        cx.spawn(async move |cx| {
            if let Ok(mut next) = rx.recv_async().await {
                cx.update(|cx| {
                    next.rev = Self::get(cx).rev.wrapping_add(1);
                    cx.set_global(next);
                });
            }
        })
        .detach();
    }
}

// ───────────────────────── Background RPC & OpCenter Runner ─────────────────────────

/// Completion callback invoked on the UI thread when a tracked TinySync RPC finishes.
pub(crate) type RpcCallback = Box<dyn FnOnce(Result<RpcEnvelope, String>, &mut App) + 'static>;

/// Runs a TinySync `sync` / `download` / `free_up` / `confirm_deletes` / `restore_deletes` request
/// tracked inside [`OpCenter`], optionally launching the background tray daemon when `start_daemon`
/// is true, and invoking `on_done` on the UI thread when finished.
pub(crate) fn run_tracked_rpc(
    cx: &mut App,
    verb: &'static str,
    subject: Option<(String, usize)>,
    req: RpcRequest,
    start_daemon: bool,
    on_done: Option<RpcCallback>,
) {
    let pipe = {
        let cur = TinySyncState::get(cx);
        if cur.pipe.is_empty() {
            sys::tinysync_pipe_path(sys::current_user_sid().as_deref())
        } else {
            cur.pipe.to_string()
        }
    };

    let (job_id, op_progress) = OpCenter::begin(cx, verb, subject);
    let progress_for_thread = Arc::clone(&op_progress);
    let (tx, rx) = flume::bounded::<Result<RpcEnvelope, String>>(1);

    spawn_thread("tinysync-rpc", move || {
        if start_daemon {
            let _ = sys::tinysync_start_daemon();
            // Brief grace period so the tray daemon's named pipe can come online.
            let deadline = std::time::Instant::now() + Duration::from_millis(800);
            while std::time::Instant::now() < deadline && !sys::tinysync_daemon_running(&pipe) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_mirror = Arc::clone(&cancel);
        let op_watch = Arc::clone(&progress_for_thread);
        let done_flag = Arc::new(AtomicBool::new(false));
        let done_watch = Arc::clone(&done_flag);
        spawn_thread("tinysync-cancel-bridge", move || {
            while !done_watch.load(Ordering::Relaxed) {
                if op_watch.cancel.load(Ordering::Relaxed) {
                    cancel_mirror.store(true, Ordering::Relaxed);
                    return;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
        });

        let outcome = sys::tinysync_call_rpc(&pipe, &req, &cancel, |prog| {
            if prog.total_bytes > 0 {
                progress_for_thread
                    .work_in_bytes
                    .store(true, Ordering::Relaxed);
                progress_for_thread
                    .work_total
                    .store(prog.total_bytes, Ordering::Relaxed);
                progress_for_thread
                    .work_done
                    .store(prog.done_bytes, Ordering::Relaxed);
                progress_for_thread
                    .bytes_total
                    .store(prog.total_bytes, Ordering::Relaxed);
                progress_for_thread
                    .bytes
                    .store(prog.done_bytes, Ordering::Relaxed);
            } else if prog.total_actions > 0 {
                progress_for_thread
                    .work_in_bytes
                    .store(false, Ordering::Relaxed);
                progress_for_thread
                    .work_total
                    .store(prog.total_actions as u64, Ordering::Relaxed);
                progress_for_thread
                    .work_done
                    .store(prog.done_actions as u64, Ordering::Relaxed);
            }
            progress_for_thread
                .done
                .store(prog.done_actions as u64, Ordering::Relaxed);
        });
        done_flag.store(true, Ordering::Relaxed);

        let mapped = match outcome {
            Ok(env) => Ok(env),
            Err(err) => Err(err.to_string()),
        };
        let _ = tx.send(mapped);
    });

    cx.spawn(async move |cx| {
        let Ok(res) = rx.recv_async().await else {
            return;
        };
        cx.update(|cx| {
            let op_res: Result<OpOutcome, String> = match &res {
                Ok(_) if op_progress.cancel.load(Ordering::Relaxed) => Ok(OpOutcome::Cancelled),
                Ok(env) if env.status.as_deref() == Some("Cancelled") => Ok(OpOutcome::Cancelled),
                Ok(env) if env.ok => Ok(OpOutcome::Done),
                Ok(env) => Err(env
                    .error
                    .clone()
                    .or_else(|| env.message.clone().filter(|m| !m.is_empty()))
                    .or_else(|| env.status.clone())
                    .unwrap_or_else(|| "Sync reported issues".to_owned())),
                Err(err) => Err(err.clone()),
            };
            OpCenter::finish(cx, job_id, verb, &op_res);
            TinySyncState::reload_from_disk(cx);
            if let Some(cb) = on_done {
                cb(res, cx);
            }
        });
    })
    .detach();
}

/// Runs a lightweight non-transfer RPC (`set_rule`, `resume_auto_sync`, `preview`, `resolve_conflict`)
/// without adding an `OpCenter` transfer entry.
pub(crate) fn run_quiet_rpc(
    cx: &mut App,
    req: RpcRequest,
    on_done: impl FnOnce(Result<RpcEnvelope, String>, &mut App) + 'static,
) {
    let pipe = {
        let cur = TinySyncState::get(cx);
        if cur.pipe.is_empty() {
            sys::tinysync_pipe_path(sys::current_user_sid().as_deref())
        } else {
            cur.pipe.to_string()
        }
    };
    let (tx, rx) = flume::bounded::<Result<RpcEnvelope, String>>(1);
    spawn_thread("tinysync-quiet-rpc", move || {
        let cancel = Arc::new(AtomicBool::new(false));
        let res = sys::tinysync_call_rpc(&pipe, &req, &cancel, |_| {}).map_err(|e| e.to_string());
        let _ = tx.send(res);
    });
    cx.spawn(async move |cx| {
        if let Ok(res) = rx.recv_async().await {
            cx.update(|cx| {
                TinySyncState::reload_from_disk(cx);
                on_done(res, cx);
            });
        }
    })
    .detach();
}

/// Convenience helper: downloads `rel_paths` of `pair_id`, optionally pinning them as `KeepOnDevice`,
/// optionally starting `TinySync.exe --minimized`, and optionally opening `open_after` once on disk.
pub(crate) fn download_items(
    cx: &mut App,
    pair_id: &str,
    subject_name: String,
    rel_paths: Vec<String>,
    keep_on_device: bool,
    start_daemon: bool,
    open_after: Option<(PathBuf, Arc<dyn crate::shell::Shell>)>,
) {
    let count = rel_paths.len().max(1);
    let keep = keep_on_device.then(|| rel_paths.clone());
    let req = RpcRequest {
        id: format!("dl-{}", next_req_seq()),
        cmd: "sync".to_owned(),
        pair_id: Some(pair_id.to_owned()),
        download: Some(rel_paths),
        keep_on_device: keep,
        ..RpcRequest::default()
    };
    run_tracked_rpc(
        cx,
        "op.download",
        Some((subject_name, count)),
        req,
        start_daemon,
        open_after.map(|(target_path, shell)| -> RpcCallback {
            Box::new(move |res, _| {
                if res.is_ok_and(|e| e.ok) && target_path.exists() {
                    spawn_thread("tinysync-open-hydrated", move || {
                        let _ = shell.open(&target_path, None);
                    });
                }
            })
        }),
    );
}

/// Helper: requests a plan preview (`AnalyzeAsync`) for `pair_id`.
pub(crate) fn request_preview(
    cx: &mut App,
    pair_id: &str,
    on_done: impl FnOnce(Result<RpcPreviewDto, String>, &mut App) + 'static,
) {
    let req = RpcRequest {
        id: format!("prev-{}", next_req_seq()),
        cmd: "preview".to_owned(),
        pair_id: Some(pair_id.to_owned()),
        ..RpcRequest::default()
    };
    run_quiet_rpc(cx, req, move |res, cx| {
        let mapped = match res {
            Ok(env) => env.preview.ok_or_else(|| {
                env.error
                    .or(env.message)
                    .unwrap_or_else(|| "No preview".to_owned())
            }),
            Err(err) => Err(err),
        };
        on_done(mapped, cx);
    });
}

/// Helper: resolves conflicts on `pair_id` and syncs the outcome.
pub(crate) fn resolve_conflicts(
    cx: &mut App,
    pair_id: &str,
    resolutions: Vec<RpcConflictResolution>,
) {
    let req = RpcRequest {
        id: format!("conf-{}", next_req_seq()),
        cmd: "resolve_conflict".to_owned(),
        pair_id: Some(pair_id.to_owned()),
        resolutions: Some(resolutions),
        sync_after: true,
        ..RpcRequest::default()
    };
    run_quiet_rpc(cx, req, |_, _| {});
}

/// Applies one unified [`SyncRuleChoice`] across `rel_paths` sequentially on a single background
/// thread so `config.json` keeps both axes clean without race conditions.
pub(crate) fn apply_sync_rule(
    cx: &mut App,
    pair_id: &str,
    parent_upload_device_only: bool,
    rel_paths: Vec<String>,
    choice: SyncRuleChoice,
    on_error: impl FnOnce(String) + Send + 'static,
) {
    let pipe = {
        let cur = TinySyncState::get(cx);
        if cur.pipe.is_empty() {
            sys::tinysync_pipe_path(sys::current_user_sid().as_deref())
        } else {
            cur.pipe.to_string()
        }
    };
    let (on_dev_val, upload_val) = match choice {
        SyncRuleChoice::KeepLocal => (
            "keep",
            if parent_upload_device_only {
                "upload"
            } else {
                "inherit"
            },
        ),
        SyncRuleChoice::OnDemand => (
            "online_only",
            if parent_upload_device_only {
                "upload"
            } else {
                "inherit"
            },
        ),
        SyncRuleChoice::LocalOnly => ("inherit", "device_only"),
        SyncRuleChoice::Inherit => ("inherit", "inherit"),
    };
    let pid = pair_id.to_owned();
    let (tx, rx) = flume::bounded::<Result<(), String>>(1);
    spawn_thread("tinysync-set-rule", move || {
        let cancel = Arc::new(AtomicBool::new(false));
        for (axis, val) in [("upload", upload_val), ("on_device", on_dev_val)] {
            let req = RpcRequest {
                id: format!("rule-{axis}"),
                cmd: "set_rule".to_owned(),
                pair_id: Some(pid.clone()),
                rel_paths: Some(rel_paths.clone()),
                axis: Some(axis.to_owned()),
                value: Some(val.to_owned()),
                ..RpcRequest::default()
            };
            match sys::tinysync_call_rpc(&pipe, &req, &cancel, |_| {}) {
                Ok(env) if env.ok => {}
                Ok(env) => {
                    let _ = tx.send(Err(env
                        .error
                        .unwrap_or_else(|| "Rule update failed".to_owned())));
                    return;
                }
                Err(err) => {
                    let _ = tx.send(Err(err.to_string()));
                    return;
                }
            }
        }
        let _ = tx.send(Ok(()));
    });
    cx.spawn(async move |cx| {
        if let Ok(res) = rx.recv_async().await {
            cx.update(|cx| {
                TinySyncState::reload_from_disk(cx);
                if let Err(err) = res {
                    on_error(err);
                }
            });
        }
    })
    .detach();
}

/// Asynchronously checks visible subfolders in a TinySync pair to determine whether they hold any
/// downloaded real files or only `.tinysync-placeholder` stubs, updating [`TinySyncState`] off the
/// UI thread.
pub(crate) fn probe_visible_subfolders(
    dir: Option<&Path>,
    entries: &[Entry],
    range: std::ops::Range<usize>,
    cx: &mut App,
) {
    let Some(dir) = dir else {
        return;
    };
    let state = TinySyncState::get(cx);
    let Some(ctx) = state.pair_at(dir) else {
        return;
    };
    if ctx.pair.mode != SyncMode::TwoWay {
        return;
    }
    let end = range.end.min(entries.len());
    let slice = entries.get(range.start.min(end)..end).unwrap_or_default();
    let rev = state.rev;
    let mut todo = Vec::new();
    {
        let mut inflight = state.in_flight.lock();
        for e in slice {
            if !e.is_dir_like() {
                continue;
            }
            let full = dir.join(&*e.name);
            if !state.folder_presence.contains_key(&full) && inflight.insert((rev, full.clone())) {
                todo.push(full);
            }
        }
    }
    if todo.is_empty() {
        return;
    }
    let (tx, rx) = flume::bounded::<Vec<(PathBuf, SubtreePresence)>>(1);
    spawn_thread("tinysync-folder-probe", move || {
        let out = todo
            .into_iter()
            .map(|p| {
                let pres = scan_subtree_presence(&p);
                (p, pres)
            })
            .collect();
        let _ = tx.send(out);
    });
    cx.spawn(async move |cx| {
        let Ok(found) = rx.recv_async().await else {
            return;
        };
        cx.update(|cx| {
            if !cx.has_global::<TinySyncState>() {
                return;
            }
            cx.update_global::<TinySyncState, _>(|st, _| {
                if st.rev != rev {
                    return;
                }
                let map = Arc::make_mut(&mut st.folder_presence);
                for (path, pres) in found {
                    map.insert(path, pres);
                }
            });
        });
    })
    .detach();
}

fn scan_subtree_presence(root: &Path) -> SubtreePresence {
    let mut stack = vec![root.to_path_buf()];
    let mut saw_stub = false;
    let mut visited = 0usize;
    while let Some(cur) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&cur) else {
            continue;
        };
        for item in rd.flatten() {
            visited += 1;
            let name = item.file_name();
            let name_str = name.to_string_lossy();
            if name_str.eq_ignore_ascii_case(arke_core::tinysync::META_DIR) {
                continue;
            }
            let Ok(ft) = item.file_type() else {
                continue;
            };
            if ft.is_dir() {
                if stack.len() < 256 && visited < 4000 {
                    stack.push(item.path());
                }
            } else if arke_core::tinysync::is_stub_name(&name_str) {
                saw_stub = true;
            } else {
                return SubtreePresence::HasLocalFiles;
            }
            if visited >= 4000 {
                break;
            }
        }
        if visited >= 4000 {
            break;
        }
    }
    if saw_stub {
        SubtreePresence::OnlyPlaceholders
    } else {
        SubtreePresence::Empty
    }
}

fn next_req_seq() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(1, |d| d.as_nanos())
}

// ───────────────────────── Disk & Live Subscription Worker ─────────────────────────

fn load_disk_snapshot(cfg_file: &Path, state_dir: Option<&Path>, pipe: &Arc<str>) -> TinySyncState {
    let config = std::fs::read(cfg_file)
        .ok()
        .and_then(|b| AppConfig::from_json_bytes(&b))
        .unwrap_or_default();

    let mut zones = HashMap::with_capacity(config.pairs.len());
    let mut summaries = HashMap::with_capacity(config.pairs.len());
    for pair in &config.pairs {
        let id = pair.id_key();
        zones.insert(id.clone(), ZoneMap::new(pair));
        if let Some(dir) = state_dir {
            let sum_path = dir.join(format!("{}.summary.json", pair.id.trim()));
            if let Ok(bytes) = std::fs::read(&sum_path)
                && let Some(sum) = PairStatusSummary::from_json_bytes(&bytes)
            {
                summaries.insert(id, sum);
            }
        }
    }

    TinySyncState {
        rev: 0,
        config: Arc::new(config),
        zones: Arc::new(zones),
        summaries: Arc::new(summaries),
        live: Arc::new(HashMap::new()),
        folder_presence: Arc::new(HashMap::new()),
        in_flight: Arc::new(parking_lot::Mutex::new(HashSet::new())),
        daemon_online: sys::tinysync_daemon_running(pipe),
        app_available: sys::tinysync_app_available(),
        pipe: Arc::clone(pipe),
    }
}

fn run_bridge_worker(
    cfg_file: &Path,
    cfg_dir: &Path,
    state_dir: Option<&Path>,
    pipe: &Arc<str>,
    tx: &flume::Sender<TinySyncState>,
) {
    let (fs_tx, fs_rx) = flume::bounded::<()>(8);
    let real_fs = arke_core::RealFs;

    let notify_cfg = fs_tx.clone();
    let _cfg_guard = real_fs.watch_changes(
        cfg_dir,
        Box::new(move |_| {
            let _ = notify_cfg.try_send(());
        }),
    );

    let _state_guard = state_dir.filter(|d| d.is_dir()).map(|dir| {
        let notify_state = fs_tx.clone();
        real_fs.watch_changes(
            dir,
            Box::new(move |_| {
                let _ = notify_state.try_send(());
            }),
        )
    });

    let shared_live: Arc<
        parking_lot::Mutex<(
            bool,
            HashMap<String, arke_core::tinysync::RpcPairLiveStateDto>,
        )>,
    > = Arc::new(parking_lot::Mutex::new((false, HashMap::new())));

    // Live pipe subscriber thread: only connects when `daemon_running` is true; sleeps passively
    // when closed and never starts any process.
    let pipe_sub = Arc::clone(pipe);
    let live_sub = Arc::clone(&shared_live);
    let wake_sub = fs_tx.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_sub = Arc::clone(&stop);
    spawn_thread("tinysync-ipc-sub", move || {
        while !stop_sub.load(Ordering::Relaxed) {
            if !sys::tinysync_daemon_running(&pipe_sub) {
                let was_online = {
                    let mut g = live_sub.lock();
                    let prev = g.0;
                    g.0 = false;
                    g.1.clear();
                    prev
                };
                if was_online {
                    let _ = wake_sub.try_send(());
                }
                std::thread::sleep(Duration::from_secs(3));
                continue;
            }
            {
                live_sub.lock().0 = true;
            }
            let _ = wake_sub.try_send(());
            let _ = sys::tinysync_subscribe_live(&pipe_sub, &stop_sub, |env| {
                if let Some(pairs) = env.pairs {
                    let mut g = live_sub.lock();
                    g.0 = true;
                    g.1.clear();
                    for p in pairs {
                        g.1.insert(p.pair_id.trim().to_ascii_lowercase(), p);
                    }
                    drop(g);
                    let _ = wake_sub.try_send(());
                }
            });
            {
                let mut g = live_sub.lock();
                g.0 = false;
                g.1.clear();
            }
            let _ = wake_sub.try_send(());
            std::thread::sleep(Duration::from_secs(1));
        }
    });

    let emit = || -> bool {
        let mut snap = load_disk_snapshot(cfg_file, state_dir, pipe);
        let (online, live_map) = {
            let g = shared_live.lock();
            (g.0, g.1.clone())
        };
        snap.daemon_online = online || snap.daemon_online;
        snap.live = Arc::new(live_map);
        tx.send(snap).is_ok()
    };

    if !emit() {
        stop.store(true, Ordering::Relaxed);
        return;
    }

    while fs_rx.recv().is_ok() {
        // Coalesce burst writes (`config.json` temp-replace + `summary.json`).
        std::thread::sleep(Duration::from_millis(80));
        while fs_rx.try_recv().is_ok() {}
        if !emit() {
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
}
