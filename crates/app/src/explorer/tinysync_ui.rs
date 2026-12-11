//! TinySync inline 26 px decision bar and native Arke dialogs:
//! - Hydrating or opening an online-only `.tinysync-placeholder` (with optional `KeepOnDevice` and
//!   optional background daemon startup when TinySync is not running).
//! - Guarding copy/move operations that would carry raw `.tinysync-placeholder` files outside their
//!   synced folder.
//! - Reviewing withheld local deletions (`ConfirmDeletes`: delete from remote or restore locally).
//! - Previewing a sync plan after rule edits or a safety pause.
//! - Resolving `KeepBoth` conflict copies without leaving Arke.

use std::path::PathBuf;
use std::sync::Arc;

use arke_core::format::format_size;
use arke_core::tinysync::{
    ConflictSummaryItem, PendingDeleteGroup, PlaceholderMeta, RpcConflictResolution, RpcPreviewDto,
    RpcRequest, parse_stub_bytes, strip_stub_suffix,
};
use gpui::{AnyElement, App, ClickEvent, Context, FocusHandle, Window, div, prelude::*, svg};
use rust_i18n::t;

use super::ops::OpFollowUp;
use super::{Explorer, spawn_thread};
use crate::assets::Icon;
use crate::components::{
    Button, ButtonVariant, Checkbox, Dialog, DialogButtons, DialogWidth, error_line,
};
use crate::shell::FileOp;
use crate::theme;
use crate::tinysync_store::{
    DecisionBanner, DecisionKind, TinySyncState, download_items, request_preview,
    resolve_conflicts, run_quiet_rpc, run_tracked_rpc,
};

/// Active TinySync modal dialog in one [`Explorer`] pane.
pub(crate) enum ActiveDialog {
    /// Notice for a reverse `DeviceOnly` placeholder whose real content sits on another machine.
    RemoteOnly {
        name: String,
        size: u64,
        machine: String,
        content_path: String,
    },
    /// Prompt before downloading an online-only placeholder.
    Hydrate {
        pair_id: String,
        rel_path: String,
        real_target_path: PathBuf,
        meta: PlaceholderMeta,
        keep_on_device: bool,
        start_daemon: bool,
        offer_daemon: bool,
    },
    /// Prompt when copying or moving unhydrated placeholders outside their TinySync pair.
    CopyGuard {
        pair_id: String,
        stub_rels: Vec<(PathBuf, String)>,
        op: FileOp,
        follow: Option<Box<OpFollowUp>>,
        has_real_siblings: bool,
    },
    /// Review and confirm or restore withheld local deletions.
    PendingDeletes {
        pair_id: String,
        pair_name: String,
        groups: Vec<PendingDeleteGroup>,
        checked: Vec<bool>,
    },
    /// Sync plan preview (after rule edits or a safety pause).
    PlanPreview {
        pair_id: String,
        pair_name: String,
        loading: bool,
        preview: Option<Result<RpcPreviewDto, String>>,
    },
    /// Review and resolve `KeepBoth` conflict copies.
    Conflicts {
        pair_id: String,
        items: Vec<ConflictSummaryItem>,
    },
}

/// Per-pane state for TinySync's dialogs.
pub(crate) struct TinySyncUi {
    focus: FocusHandle,
    open: Option<ActiveDialog>,
}

impl TinySyncUi {
    pub(crate) fn new(cx: &mut App) -> Self {
        Self {
            focus: cx.focus_handle(),
            open: None,
        }
    }
}

impl Explorer {
    /// Closes any active TinySync dialog and returns focus to the file list.
    pub(super) fn close_tinysync_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tinysync_ui.open.take().is_some() {
            window.focus(&self.list_focus, cx);
            cx.notify();
        }
    }

    /// Opens the hydration prompt for a `.tinysync-placeholder` at `stub_path`.
    pub(super) fn ask_tinysync_hydrate(&mut self, stub_path: PathBuf, cx: &mut Context<Self>) {
        let fs = Arc::clone(&self.services.fs);
        let (tx, rx) = flume::bounded(1);
        let read_path = stub_path;
        spawn_thread("tinysync-read-stub", move || {
            let disk_name = read_path
                .file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned());
            let meta = fs
                .read(&read_path, 32 * 1024)
                .ok()
                .and_then(|b| parse_stub_bytes(&b, &disk_name));
            let _ = tx.send((read_path, meta));
        });
        cx.spawn(async move |this, cx| {
            let Ok((path, Some(meta))) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let state = TinySyncState::get(cx);
                let parent = path.parent();
                let ctx = parent.and_then(|dir| state.pair_at(dir));
                let Some(ctx) = ctx else {
                    this.tinysync_ui.open = Some(ActiveDialog::RemoteOnly {
                        name: meta.target_name.to_string(),
                        size: meta.real_size,
                        machine: meta.machine.to_string(),
                        content_path: meta.content_path.to_string(),
                    });
                    cx.notify();
                    return;
                };
                if meta.is_remote_device_marker(&ctx.pair.id_key()) {
                    let machine = if meta.machine.is_empty() {
                        t!("tinysync.other_device").into_owned()
                    } else {
                        meta.machine.to_string()
                    };
                    this.tinysync_ui.open = Some(ActiveDialog::RemoteOnly {
                        name: meta.target_name.to_string(),
                        size: meta.real_size,
                        machine,
                        content_path: meta.content_path.to_string(),
                    });
                    cx.notify();
                    return;
                }
                let rel_path = ctx.child_rel(&meta.target_name);
                let real_target_path = ctx.pair.left.join(&rel_path);
                let offer_daemon = !state.daemon_online && state.app_available;
                this.tinysync_ui.open = Some(ActiveDialog::Hydrate {
                    pair_id: ctx.pair.id,
                    rel_path,
                    real_target_path,
                    meta,
                    keep_on_device: false,
                    start_daemon: false,
                    offer_daemon,
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// Intercepts `FileOp::Copy` or cross-pair `FileOp::Move` when `sources` contain unhydrated
    /// `.tinysync-placeholder` stubs so raw JSON stubs are never copied out as fake files.
    /// Returns `None` when intercepted by a dialog, or `Some((op, follow))` to proceed immediately.
    pub(super) fn maybe_guard_tinysync_transfer(
        &mut self,
        op: FileOp,
        follow: OpFollowUp,
        cx: &mut Context<Self>,
    ) -> Option<(FileOp, OpFollowUp)> {
        let (sources, dest, is_move) = match &op {
            FileOp::Copy { sources, dest } => (sources, dest, false),
            FileOp::Move { sources, dest } => (sources, dest, true),
            _ => return Some((op, follow)),
        };
        let stub_paths: Vec<PathBuf> = sources
            .iter()
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| strip_stub_suffix(&n.to_string_lossy()).is_some())
            })
            .cloned()
            .collect();
        if stub_paths.is_empty() {
            return Some((op, follow));
        }

        let state = TinySyncState::get(cx);
        let dest_pair = state
            .config
            .pair_for_left_path(dest)
            .map(|(p, _)| p.id_key());

        // Moving placeholders within the SAME TwoWay pair is TinySync §13.6 zero-download remote move!
        if is_move && let Some(dest_id) = &dest_pair {
            let all_same_pair = stub_paths.iter().all(|src| {
                state
                    .config
                    .pair_for_left_path(src)
                    .is_some_and(|(p, _)| p.id_key() == *dest_id)
            });
            if all_same_pair {
                return Some((op, follow));
            }
        }

        // Collect pair id and relative paths for hydration if the user chooses "Download then copy".
        let mut pair_id = String::new();
        let mut stub_rels = Vec::with_capacity(stub_paths.len());
        for src in &stub_paths {
            if let Some((pair, rel_stub)) = state.config.pair_for_left_path(src) {
                if pair_id.is_empty() {
                    pair_id.clone_from(&pair.id);
                }
                let logical_rel = strip_stub_suffix(&rel_stub)
                    .unwrap_or(&rel_stub)
                    .to_owned();
                stub_rels.push((src.clone(), logical_rel));
            }
        }
        if pair_id.is_empty() {
            return Some((op, follow));
        }
        let has_real_siblings = sources.len() > stub_paths.len();
        self.tinysync_ui.open = Some(ActiveDialog::CopyGuard {
            pair_id,
            stub_rels,
            op,
            follow: Some(Box::new(follow)),
            has_real_siblings,
        });
        cx.notify();
        None
    }

    /// Opens the pending-deletions review dialog for the current folder's pair.
    pub(super) fn open_tinysync_deletes_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.current_path() else {
            return;
        };
        let Some(ctx) = TinySyncState::get(cx).pair_at(dir) else {
            return;
        };
        let groups = ctx
            .summary
            .map_or_default(|s| s.pending_delete_groups);
        if groups.is_empty() {
            return;
        }
        let checked = vec![true; groups.len()];
        self.tinysync_ui.open = Some(ActiveDialog::PendingDeletes {
            pair_id: ctx.pair.id,
            pair_name: ctx.pair.name,
            groups,
            checked,
        });
        cx.notify();
    }

    /// Opens the sync plan preview dialog and begins `AnalyzeAsync` in the background.
    pub(super) fn open_tinysync_preview_dialog(
        &mut self,
        pair_id: String,
        pair_name: String,
        cx: &mut Context<Self>,
    ) {
        self.tinysync_ui.open = Some(ActiveDialog::PlanPreview {
            pair_id: pair_id.clone(),
            pair_name,
            loading: true,
            preview: None,
        });
        cx.notify();

        let weak = cx.weak_entity();
        let expected_id = pair_id.clone();
        request_preview(cx, &pair_id, move |res, cx| {
            let _ = weak.update(cx, |this, cx| {
                if let Some(ActiveDialog::PlanPreview {
                    pair_id: cur_id,
                    loading,
                    preview,
                    ..
                }) = this.tinysync_ui.open.as_mut()
                    && *cur_id == expected_id
                {
                    *loading = false;
                    *preview = Some(res);
                    cx.notify();
                }
            });
        });
    }

    /// Opens the conflict-resolution dialog for the current folder's pair.
    pub(super) fn open_tinysync_conflicts_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.current_path() else {
            return;
        };
        let Some(ctx) = TinySyncState::get(cx).pair_at(dir) else {
            return;
        };
        let items = ctx.summary.map_or_default(|s| s.conflicts);
        if items.is_empty() {
            return;
        }
        self.tinysync_ui.open = Some(ActiveDialog::Conflicts {
            pair_id: ctx.pair.id,
            items,
        });
        cx.notify();
    }

    /// Renders the 26 px on-demand decision bar above the list header when a decision is pending.
    #[expect(
        clippy::too_many_lines,
        reason = "builds the four decision bar states and their action buttons together"
    )]
    pub(super) fn render_tinysync_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.search.mode || self.failed.is_some() {
            return None;
        }
        let dir = self.current_path()?;
        let banner: DecisionBanner = TinySyncState::get(cx).decision_banner(dir)?;
        let danger = matches!(banner.kind, DecisionKind::SafetyPaused { .. });

        let (icon, icon_color, text) = match &banner.kind {
            DecisionKind::RulesPaused => (
                Icon::CloudSyncing,
                theme::text_muted(),
                t!("tinysync.bar_rules_paused").into_owned(),
            ),
            DecisionKind::PendingDeletes { count } => (
                Icon::CloudSyncing,
                theme::text_muted(),
                t!("tinysync.bar_pending_deletes", count = count).into_owned(),
            ),
            DecisionKind::Conflicts { count } => (
                Icon::CloudError,
                theme::danger(),
                t!("tinysync.bar_conflicts", count = count).into_owned(),
            ),
            DecisionKind::SafetyPaused {
                count,
                identity_missing,
                ..
            } => (
                Icon::CloudError,
                theme::danger(),
                if *identity_missing {
                    t!("tinysync.bar_identity_missing").into_owned()
                } else {
                    t!("tinysync.bar_safety_paused", count = count).into_owned()
                },
            ),
        };

        let mut actions: Vec<AnyElement> = Vec::new();
        match banner.kind {
            DecisionKind::RulesPaused => {
                let pid_prev = banner.pair_id.clone();
                let pname_prev = banner.pair_name.clone();
                actions.push(
                    Button::new("ts-bar-preview", t!("tinysync.btn_preview"))
                        .variant(ButtonVariant::Quiet)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.open_tinysync_preview_dialog(
                                pid_prev.clone(),
                                pname_prev.clone(),
                                cx,
                            );
                        }))
                        .into_any_element(),
                );
                let pid_resume = banner.pair_id.clone();
                actions.push(
                    Button::new("ts-bar-resume", t!("tinysync.btn_resume_auto"))
                        .variant(ButtonVariant::Quiet)
                        .on_click(move |_, _, cx| {
                            let req = RpcRequest {
                                id: "resume".to_owned(),
                                cmd: "resume_auto_sync".to_owned(),
                                pair_id: Some(pid_resume.clone()),
                                ..RpcRequest::default()
                            };
                            run_quiet_rpc(cx, req, |_, _| {});
                        })
                        .into_any_element(),
                );
                let pid_sync = banner.pair_id;
                let pname_sync = banner.pair_name;
                actions.push(
                    Button::new("ts-bar-sync", t!("tinysync.sync_now"))
                        .variant(ButtonVariant::Primary)
                        .on_click(move |_, _, cx| {
                            let req = RpcRequest {
                                id: "sync-now".to_owned(),
                                cmd: "sync".to_owned(),
                                pair_id: Some(pid_sync.clone()),
                                ..RpcRequest::default()
                            };
                            run_tracked_rpc(
                                cx,
                                "op.sync",
                                Some((pname_sync.clone(), 1)),
                                req,
                                false,
                                None,
                            );
                        })
                        .into_any_element(),
                );
            }
            DecisionKind::PendingDeletes { .. } => {
                actions.push(
                    Button::new("ts-bar-deletes", t!("tinysync.btn_review_deletes"))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_tinysync_deletes_dialog(cx);
                        }))
                        .into_any_element(),
                );
            }
            DecisionKind::Conflicts { .. } => {
                actions.push(
                    Button::new("ts-bar-conflicts", t!("tinysync.btn_resolve_conflicts"))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.open_tinysync_conflicts_dialog(cx);
                        }))
                        .into_any_element(),
                );
            }
            DecisionKind::SafetyPaused {
                identity_missing, ..
            } => {
                if identity_missing {
                    let pid = banner.pair_id;
                    let pname = banner.pair_name;
                    actions.push(
                        Button::new("ts-bar-adopt", t!("tinysync.btn_adopt_sync"))
                            .on_click(move |_, _, cx| {
                                let req = RpcRequest {
                                    id: "adopt".to_owned(),
                                    cmd: "sync".to_owned(),
                                    pair_id: Some(pid.clone()),
                                    adopt_roots: true,
                                    ..RpcRequest::default()
                                };
                                run_tracked_rpc(
                                    cx,
                                    "op.sync",
                                    Some((pname.clone(), 1)),
                                    req,
                                    false,
                                    None,
                                );
                            })
                            .into_any_element(),
                    );
                } else {
                    let pid = banner.pair_id;
                    let pname = banner.pair_name;
                    actions.push(
                        Button::new("ts-bar-brake-review", t!("tinysync.btn_preview"))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.open_tinysync_preview_dialog(pid.clone(), pname.clone(), cx);
                            }))
                            .into_any_element(),
                    );
                }
            }
        }

        Some(
            div()
                .id("tinysync-decision-bar")
                .flex_none()
                .mx(theme::list_inset())
                .mb(theme::s_4())
                .px(theme::s_12())
                .py(theme::s_4())
                .min_h(theme::h_ctl_sm())
                .rounded(theme::r_8())
                .border_1()
                .border_color(if danger {
                    theme::danger_line()
                } else {
                    theme::line()
                })
                .bg(if danger {
                    theme::danger_surface()
                } else {
                    theme::card()
                })
                .flex()
                .items_center()
                .gap(theme::s_8())
                .text_size(theme::fs_12())
                .child(
                    svg()
                        .path(icon.path())
                        .flex_none()
                        .size(theme::icon())
                        .text_color(icon_color),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme::text())
                        .child(text),
                )
                .children(actions)
                .into_any_element(),
        )
    }

    /// Renders the active TinySync modal dialog, if any.
    #[expect(clippy::too_many_lines, reason = "dispatches the five cohesive TinySync dialogs")]
    pub(super) fn render_tinysync_dialog(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let active = self.tinysync_ui.open.as_ref()?;
        let scope = self.tinysync_ui.focus.clone();

        match active {
            ActiveDialog::RemoteOnly {
                name,
                size,
                machine,
                content_path,
            } => {
                let msg = format!(
                    "{} · {}\n{}",
                    format_size(*size),
                    t!("cloud.remote_device", machine = machine.as_str()),
                    content_path
                );
                Some(
                    Dialog::new("tinysync-remote-only", name.clone())
                        .message(msg)
                        .focus_scope(&scope)
                        .on_dismiss(cx.listener(|this, _, window, cx| {
                            this.close_tinysync_dialog(window, cx);
                        }))
                        .buttons(DialogButtons::new(
                            Button::new("ts-remote-cancel", t!("dialog.cancel")).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.close_tinysync_dialog(window, cx);
                                }),
                            ),
                            Button::new("ts-remote-close", t!("dialog.close")).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.close_tinysync_dialog(window, cx);
                                }),
                            ),
                        ))
                        .into_any_element(),
                )
            }

            ActiveDialog::Hydrate {
                pair_id,
                rel_path,
                real_target_path,
                meta,
                keep_on_device,
                start_daemon,
                offer_daemon,
            } => {
                let title = t!("tinysync.prompt_title", name = meta.target_name.as_ref());
                let msg = format!(
                    "{} · {}",
                    format_size(meta.real_size),
                    t!("tinysync.stored_at", path = meta.content_path.as_ref())
                );
                let keep = *keep_on_device;
                let daemon = *start_daemon;
                let show_daemon = *offer_daemon;
                let pid1 = pair_id.clone();
                let rel1 = rel_path.clone();
                let sub1 = meta.target_name.to_string();

                let pid2 = pair_id.clone();
                let rel2 = rel_path.clone();
                let sub2 = meta.target_name.to_string();
                let open_path = real_target_path.clone();
                let shell = Arc::clone(&self.services.shell);

                let view_keep = cx.entity();
                let mut dlg = Dialog::new("tinysync-hydrate", title)
                    .message(msg)
                    .focus_scope(&scope)
                    .on_dismiss(cx.listener(|this, _, window, cx| {
                        this.close_tinysync_dialog(window, cx);
                    }))
                    .child(
                        Checkbox::new("ts-hydrate-keep", t!("menu.keep_on_device"), keep)
                            .key_stop()
                            .on_toggle(move |next, _, cx| {
                                view_keep.update(cx, |this, cx| {
                                    if let Some(ActiveDialog::Hydrate { keep_on_device, .. }) =
                                        this.tinysync_ui.open.as_mut()
                                    {
                                        *keep_on_device = next;
                                        cx.notify();
                                    }
                                });
                            }),
                    );
                if show_daemon {
                    let view_daemon = cx.entity();
                    dlg = dlg.child(
                        Checkbox::new("ts-hydrate-daemon", t!("tinysync.also_start_daemon"), daemon)
                            .key_stop()
                            .on_toggle(move |next, _, cx| {
                                view_daemon.update(cx, |this, cx| {
                                    if let Some(ActiveDialog::Hydrate { start_daemon, .. }) =
                                        this.tinysync_ui.open.as_mut()
                                    {
                                        *start_daemon = next;
                                        cx.notify();
                                    }
                                });
                            }),
                    );
                }

                let btns = DialogButtons::new(
                    Button::new("ts-hydrate-cancel", t!("dialog.cancel")).on_click(cx.listener(
                        |this, _, window, cx| {
                            this.close_tinysync_dialog(window, cx);
                        },
                    )),
                    Button::new("ts-hydrate-open", t!("tinysync.download_and_open")).on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.close_tinysync_dialog(window, cx);
                            download_items(
                                cx,
                                &pid2,
                                sub2.clone(),
                                vec![rel2.clone()],
                                keep,
                                daemon,
                                Some((open_path.clone(), Arc::clone(&shell))),
                            );
                        }),
                    ),
                )
                .child(
                    Button::new("ts-hydrate-only", t!("tinysync.download_only"))
                        .size(crate::components::ButtonSize::Regular)
                        .key_stop()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_tinysync_dialog(window, cx);
                            download_items(
                                cx,
                                &pid1,
                                sub1.clone(),
                                vec![rel1.clone()],
                                keep,
                                daemon,
                                None,
                            );
                        })),
                );
                Some(dlg.buttons(btns).into_any_element())
            }

            ActiveDialog::CopyGuard {
                pair_id,
                stub_rels,
                op,
                has_real_siblings,
                ..
            } => {
                let count = stub_rels.len();
                let pid = pair_id.clone();
                let stubs = stub_rels.clone();
                let op_for_dl = op.clone();
                let op_for_skip = op.clone();
                let stub_set: Vec<PathBuf> = stubs.iter().map(|(p, _)| p.clone()).collect();
                let can_skip = *has_real_siblings;

                let mut btns = DialogButtons::new(
                    Button::new("ts-guard-cancel", t!("dialog.cancel")).on_click(cx.listener(
                        |this, _, window, cx| {
                            this.close_tinysync_dialog(window, cx);
                        },
                    )),
                    Button::new("ts-guard-download", t!("tinysync.download_then_copy")).on_click(
                        cx.listener(move |this, _, window, cx| {
                            let taken_follow = match this.tinysync_ui.open.as_mut() {
                                Some(ActiveDialog::CopyGuard { follow, .. }) => follow.take(),
                                _ => None,
                            };
                            this.close_tinysync_dialog(window, cx);
                            let Some(next_follow) = taken_follow else {
                                return;
                            };
                            let rels: Vec<String> =
                                stubs.iter().map(|(_, r)| r.clone()).collect();
                            let weak = cx.weak_entity();
                            let stubs_map = stubs.clone();
                            let next_op = op_for_dl.clone();
                            let req = RpcRequest {
                                id: "guard-dl".to_owned(),
                                cmd: "sync".to_owned(),
                                pair_id: Some(pid.clone()),
                                download: Some(rels.clone()),
                                ..RpcRequest::default()
                            };
                            run_tracked_rpc(
                                cx,
                                "op.download",
                                Some((rels[0].clone(), rels.len())),
                                req,
                                false,
                                Some(Box::new(move |res, cx| {
                                    if !res.is_ok_and(|e| e.ok) {
                                        return;
                                    }
                                    let _ = weak.update(cx, |this, cx| {
                                        let rewritten = rewrite_hydrated_op(&next_op, &stubs_map);
                                        this.run_op_now(rewritten, *next_follow, cx);
                                    });
                                })),
                            );
                        }),
                    ),
                );
                if can_skip {
                    btns = btns.child(
                        Button::new("ts-guard-skip", t!("tinysync.skip_online_only"))
                            .size(crate::components::ButtonSize::Regular)
                            .key_stop()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let taken_follow = match this.tinysync_ui.open.as_mut() {
                                    Some(ActiveDialog::CopyGuard { follow, .. }) => follow.take(),
                                    _ => None,
                                };
                                this.close_tinysync_dialog(window, cx);
                                if let (Some(filtered), Some(next_follow)) =
                                    (without_stub_sources(&op_for_skip, &stub_set), taken_follow)
                                {
                                    this.run_op_now(filtered, *next_follow, cx);
                                }
                            })),
                    );
                }

                Some(
                    Dialog::new("tinysync-copy-guard", t!("tinysync.copy_guard_title"))
                        .message(t!("tinysync.copy_guard_msg", count = count))
                        .focus_scope(&scope)
                        .on_dismiss(cx.listener(|this, _, window, cx| {
                            this.close_tinysync_dialog(window, cx);
                        }))
                        .buttons(btns)
                        .into_any_element(),
                )
            }

            ActiveDialog::PendingDeletes {
                pair_id,
                pair_name,
                groups,
                checked,
            } => {
                let selected_paths: Vec<String> = groups
                    .iter()
                    .zip(checked.iter())
                    .filter(|&(_, &on)| on)
                    .map(|(g, _)| g.rel_path.clone())
                    .collect();
                let none_selected = selected_paths.is_empty();

                let list_rows: Vec<AnyElement> = groups
                    .iter()
                    .enumerate()
                    .map(|(ix, g)| {
                        let is_on = checked.get(ix).copied().unwrap_or(true);
                        let label = format!("{} ({})", g.rel_path, format_size(g.bytes));
                        let view_del = cx.entity();
                        Checkbox::new(("ts-del-row", ix), label, is_on)
                            .key_stop()
                            .on_toggle(move |next, _, cx| {
                                view_del.update(cx, |this, cx| {
                                    if let Some(ActiveDialog::PendingDeletes { checked, .. }) =
                                        this.tinysync_ui.open.as_mut()
                                        && let Some(slot) = checked.get_mut(ix)
                                    {
                                        *slot = next;
                                        cx.notify();
                                    }
                                });
                            })
                            .into_any_element()
                    })
                    .collect();

                let pid_del = pair_id.clone();
                let pname_del = pair_name.clone();
                let paths_del = selected_paths.clone();

                let pid_res = pair_id.clone();
                let pname_res = pair_name.clone();
                let paths_res = selected_paths;

                let btns = DialogButtons::new(
                    Button::new("ts-del-later", t!("tinysync.decide_later")).on_click(cx.listener(
                        |this, _, window, cx| {
                            this.close_tinysync_dialog(window, cx);
                        },
                    )),
                    Button::new("ts-del-confirm", t!("tinysync.delete_from_remote"))
                        .disabled(none_selected)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_tinysync_dialog(window, cx);
                            let req = RpcRequest {
                                id: "del-confirm".to_owned(),
                                cmd: "sync".to_owned(),
                                pair_id: Some(pid_del.clone()),
                                confirm_deletes: Some(paths_del.clone()),
                                ..RpcRequest::default()
                            };
                            run_tracked_rpc(
                                cx,
                                "op.sync",
                                Some((pname_del.clone(), paths_del.len().max(1))),
                                req,
                                false,
                                None,
                            );
                        })),
                )
                .danger(true)
                .child(
                    Button::new("ts-del-restore", t!("tinysync.restore_local"))
                        .size(crate::components::ButtonSize::Regular)
                        .disabled(none_selected)
                        .key_stop()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_tinysync_dialog(window, cx);
                            let req = RpcRequest {
                                id: "del-restore".to_owned(),
                                cmd: "sync".to_owned(),
                                pair_id: Some(pid_res.clone()),
                                restore_deletes: Some(paths_res.clone()),
                                ..RpcRequest::default()
                            };
                            run_tracked_rpc(
                                cx,
                                "op.sync",
                                Some((pname_res.clone(), paths_res.len().max(1))),
                                req,
                                false,
                                None,
                            );
                        })),
                );

                Some(
                    Dialog::new(
                        "tinysync-deletes",
                        t!("tinysync.deletes_title", count = groups.len()),
                    )
                    .width(DialogWidth::Form)
                    .alert(true)
                    .message(t!("tinysync.deletes_msg"))
                    .focus_scope(&scope)
                    .on_dismiss(cx.listener(|this, _, window, cx| {
                        this.close_tinysync_dialog(window, cx);
                    }))
                    .child(
                        div()
                            .id("ts-deletes-scroll")
                            .max_h(theme::scaled_px(240.))
                            .overflow_y_scroll()
                            .p(theme::s_8())
                            .rounded(theme::r_8())
                            .border_1()
                            .border_color(theme::line())
                            .bg(theme::card())
                            .flex()
                            .flex_col()
                            .gap(theme::s_6())
                            .children(list_rows),
                    )
                    .buttons(btns)
                    .into_any_element(),
                )
            }

            ActiveDialog::PlanPreview {
                pair_id,
                pair_name,
                loading,
                preview,
            } => {
                let is_loading = *loading;
                let force = preview
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .is_some_and(|p| p.brake_tripped);
                let body: AnyElement = if is_loading {
                    div()
                        .py(theme::s_12())
                        .text_size(theme::fs_12())
                        .text_color(theme::text_muted())
                        .child(t!("tinysync.preview_loading").into_owned())
                        .into_any_element()
                } else {
                    match preview {
                        Some(Ok(plan)) => render_plan_body(plan),
                        Some(Err(err)) => error_line(err.clone()).into_any_element(),
                        None => div().into_any_element(),
                    }
                };

                let pid = pair_id.clone();
                let pname = pair_name.clone();
                Some(
                    Dialog::new("tinysync-preview", t!("tinysync.preview_title"))
                        .width(DialogWidth::Form)
                        .focus_scope(&scope)
                        .on_dismiss(cx.listener(|this, _, window, cx| {
                            this.close_tinysync_dialog(window, cx);
                        }))
                        .child(body)
                        .buttons(
                            DialogButtons::new(
                                Button::new("ts-prev-cancel", t!("dialog.cancel")).on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.close_tinysync_dialog(window, cx);
                                    }),
                                ),
                                Button::new("ts-prev-run", t!("tinysync.sync_now"))
                                    .disabled(is_loading)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.close_tinysync_dialog(window, cx);
                                        let req = RpcRequest {
                                            id: "prev-sync".to_owned(),
                                            cmd: "sync".to_owned(),
                                            pair_id: Some(pid.clone()),
                                            force,
                                            ..RpcRequest::default()
                                        };
                                        run_tracked_rpc(
                                            cx,
                                            "op.sync",
                                            Some((pname.clone(), 1)),
                                            req,
                                            false,
                                            None,
                                        );
                                    })),
                            )
                            .danger(force),
                        )
                        .into_any_element(),
                )
            }

            ActiveDialog::Conflicts { pair_id, items } => {
                let pid_bulk = pair_id.clone();
                let bulk_resolutions: Vec<RpcConflictResolution> = items
                    .iter()
                    .map(|c| {
                        let keep_copy = c
                            .original_mtime_utc_ticks
                            .is_none_or(|orig| c.conflict_mtime_utc_ticks > orig);
                        RpcConflictResolution {
                            conflict_rel_path: c.conflict_rel_path.clone(),
                            choice: if keep_copy {
                                "KeepConflictCopy".to_owned()
                            } else {
                                "KeepCurrent".to_owned()
                            },
                        }
                    })
                    .collect();

                let cards: Vec<AnyElement> = items
                    .iter()
                    .enumerate()
                    .map(|(ix, item)| render_conflict_row(ix, pair_id, item, cx))
                    .collect();

                Some(
                    Dialog::new(
                        "tinysync-conflicts",
                        t!("tinysync.conflicts_title", count = items.len()),
                    )
                    .width(DialogWidth::Form)
                    .message(t!("tinysync.conflicts_msg"))
                    .focus_scope(&scope)
                    .on_dismiss(cx.listener(|this, _, window, cx| {
                        this.close_tinysync_dialog(window, cx);
                    }))
                    .child(
                        div()
                            .id("ts-conflicts-scroll")
                            .max_h(theme::scaled_px(260.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(theme::s_8())
                            .children(cards),
                    )
                    .buttons(
                        DialogButtons::new(
                            Button::new("ts-conf-cancel", t!("dialog.cancel")).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.close_tinysync_dialog(window, cx);
                                }),
                            ),
                            Button::new("ts-conf-newer", t!("tinysync.keep_all_newer")).on_click(
                                cx.listener(move |this, _, window, cx| {
                                    this.close_tinysync_dialog(window, cx);
                                    resolve_conflicts(cx, &pid_bulk, bulk_resolutions.clone());
                                }),
                            ),
                        ),
                    )
                    .into_any_element(),
                )
            }
        }
    }
}

fn render_plan_body(plan: &RpcPreviewDto) -> AnyElement {
    let summary = t!(
        "tinysync.preview_summary",
        down = format_size(plan.bytes_to_left),
        up = format_size(plan.bytes_to_right),
        count = plan.actions.len()
    )
    .into_owned();
    let rows: Vec<AnyElement> = plan
        .actions
        .iter()
        .take(200)
        .map(|a| {
            let line = if a.size > 0 {
                format!("{} · {} ({})", a.kind, a.rel_path, format_size(a.size))
            } else {
                format!("{} · {}", a.kind, a.rel_path)
            };
            div()
                .text_size(theme::fs_12())
                .text_color(theme::text_muted())
                .truncate()
                .child(line)
                .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .gap(theme::s_8())
        .child(
            div()
                .text_size(theme::fs_13())
                .text_color(theme::text())
                .child(summary),
        )
        .when(plan.brake_tripped, |d| {
            d.child(error_line(plan.brake_reasons.join(" ")))
        })
        .when(!rows.is_empty(), |d| {
            d.child(
                div()
                    .id("ts-preview-list")
                    .max_h(theme::scaled_px(220.))
                    .overflow_y_scroll()
                    .p(theme::s_8())
                    .rounded(theme::r_8())
                    .border_1()
                    .border_color(theme::line())
                    .bg(theme::card())
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .children(rows),
            )
        })
        .into_any_element()
}

fn render_conflict_row(
    ix: usize,
    pair_id: &str,
    item: &ConflictSummaryItem,
    cx: &mut Context<Explorer>,
) -> AnyElement {
    let detail = format!(
        "{} ({}) · {} ({})",
        item.machine,
        format_size(item.conflict_size),
        t!("tinysync.current_copy"),
        format_size(item.original_size.unwrap_or(0))
    );
    let make_choice = |choice: &'static str, pair: &str, rel: &str| {
        let pid = pair.to_owned();
        let crel = rel.to_owned();
        cx.listener(move |this, _: &ClickEvent, window, cx| {
            resolve_conflicts(
                cx,
                &pid,
                vec![RpcConflictResolution {
                    conflict_rel_path: crel.clone(),
                    choice: choice.to_owned(),
                }],
            );
            if let Some(ActiveDialog::Conflicts { items, .. }) = this.tinysync_ui.open.as_mut() {
                items.retain(|x| x.conflict_rel_path != crel);
                if items.is_empty() {
                    this.close_tinysync_dialog(window, cx);
                } else {
                    cx.notify();
                }
            }
        })
    };

    div()
        .p(theme::s_8())
        .rounded(theme::r_8())
        .border_1()
        .border_color(theme::line())
        .bg(theme::card())
        .flex()
        .flex_col()
        .gap(theme::s_6())
        .child(
            div()
                .text_size(theme::fs_13())
                .text_color(theme::text())
                .truncate()
                .child(item.original_rel_path.clone()),
        )
        .child(
            div()
                .text_size(theme::fs_12())
                .text_color(theme::text_muted())
                .truncate()
                .child(detail),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(theme::s_6())
                .child(
                    Button::new(("ts-conf-cur", ix), t!("tinysync.keep_current")).on_click(
                        make_choice("KeepCurrent", pair_id, &item.conflict_rel_path),
                    ),
                )
                .child(
                    Button::new(("ts-conf-copy", ix), t!("tinysync.keep_conflict_copy")).on_click(
                        make_choice("KeepConflictCopy", pair_id, &item.conflict_rel_path),
                    ),
                )
                .child(
                    Button::new(("ts-conf-both", ix), t!("tinysync.keep_both")).on_click(
                        make_choice("KeepBoth", pair_id, &item.conflict_rel_path),
                    ),
                ),
        )
        .into_any_element()
}

fn rewrite_hydrated_op(op: &FileOp, stubs: &[(PathBuf, String)]) -> FileOp {
    let map_path = |p: &PathBuf| -> PathBuf {
        if stubs.iter().any(|(stub_p, _)| stub_p == p)
            && let Some(name) = p.file_name()
            && let Some(stem) = strip_stub_suffix(&name.to_string_lossy())
        {
            return p.with_file_name(stem);
        }
        p.clone()
    };
    match op {
        FileOp::Copy { sources, dest } => FileOp::Copy {
            sources: sources.iter().map(map_path).collect(),
            dest: dest.clone(),
        },
        FileOp::Move { sources, dest } => FileOp::Move {
            sources: sources.iter().map(map_path).collect(),
            dest: dest.clone(),
        },
        other => other.clone(),
    }
}

fn without_stub_sources(op: &FileOp, stubs: &[PathBuf]) -> Option<FileOp> {
    match op {
        FileOp::Copy { sources, dest } => {
            let kept: Vec<PathBuf> = sources
                .iter()
                .filter(|p| !stubs.contains(p))
                .cloned()
                .collect();
            (!kept.is_empty()).then(|| FileOp::Copy {
                sources: kept,
                dest: dest.clone(),
            })
        }
        FileOp::Move { sources, dest } => {
            let kept: Vec<PathBuf> = sources
                .iter()
                .filter(|p| !stubs.contains(p))
                .cloned()
                .collect();
            (!kept.is_empty()).then(|| FileOp::Move {
                sources: kept,
                dest: dest.clone(),
            })
        }
        _ => None,
    }
}
