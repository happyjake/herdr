use bytes::Bytes;

use crate::api::schema::{
    EventData, EventEnvelope, EventKind, PaneClearAgentAuthorityParams, PaneCloseParams,
    PaneCopyMotion, PaneCopyMotionParams, PaneCopySearchDirection, PaneCopySearchParams,
    PaneCurrentParams, PaneDirection, PaneEdgesParams, PaneEdgesResult, PaneEditScrollbackParams,
    PaneFocusDirectionParams, PaneFocusDirectionReason, PaneFocusDirectionResult, PaneInfo,
    PaneInputSetParams, PaneLayoutPane, PaneLayoutParams, PaneLayoutRect, PaneLayoutSnapshot,
    PaneLayoutSplit, PaneListParams, PaneMouseRouting, PaneMoveDestination, PaneMoveParams,
    PaneMoveReason, PaneMoveResult, PaneNeighborParams, PaneNeighborResult, PaneProcessInfo,
    PaneProcessInfoParams, PaneProcessInfoProcess, PaneReadParams, PaneReadResult,
    PaneReleaseAgentParams, PaneRenameParams, PaneReportAgentParams, PaneReportAgentSessionParams,
    PaneReportMetadataParams, PaneResizeParams, PaneResizeReason, PaneResizeResult,
    PaneScrollParams, PaneSelectionReadParams, PaneSendInputParams, PaneSendKeysParams,
    PaneSendMouseParams, PaneSendTextParams, PaneSetPinnedParams, PaneSplitParams, PaneSwapParams,
    PaneSwapReason, PaneSwapResult, PaneTarget, PaneTextPoint, PaneTextRange, PaneZoomMode,
    PaneZoomParams, PaneZoomReason, PaneZoomResult, ResponseResult,
};
#[cfg(test)]
use crate::api::schema::{ReadFormat, ReadSource};
use crate::app::actions::{PaneZoomCommand, PaneZoomNoopReason};
use crate::app::terminal_targets::{TerminalTarget, TerminalTargetError};
use crate::app::App;
#[cfg(test)]
use crate::app::Mode;
use crate::layout::{find_in_direction, NavDirection, PaneId};

use super::super::api_helpers::{
    detect_state_from_api, encode_api_keys, encode_api_text, normalize_metadata_source,
    normalize_metadata_tokens, normalize_metadata_ttl, normalize_reported_agent_label,
    split_image_path_chunks, MAX_METADATA_TOKEN_KEYS_PER_RESOURCE,
};
#[cfg(test)]
use super::super::api_helpers::{METADATA_SOURCE_MAX_CHARS, METADATA_TTL_MAX_MS};
use super::responses::{encode_error, encode_error_body, encode_success};

/// How long `pane.send_input` holds its keys behind its text. An agent TUI
/// that reads the text and an Enter in one chunk takes the Enter as part of
/// a paste instead of a submit.
pub(crate) const SEND_INPUT_TEXT_KEY_PACING: std::time::Duration =
    std::time::Duration::from_millis(30);
/// Anything written after an image-path paste — trailing prose chunks and
/// keys alike. Claude Code converts pasted image paths into attachments
/// asynchronously and DROPS (not defers) input that lands inside that
/// conversion window; 30ms sat inside it often enough to strand drafts
/// (observed ~40% with six ~130KB images), and drops were still seen at
/// 200ms. 1500ms cleared 6x1MiB images every run.
pub(crate) const SEND_INPUT_ATTACHMENT_KEY_PACING: std::time::Duration =
    std::time::Duration::from_millis(1500);

/// One write of a `pane.send_input`, and how long after the write before it
/// it must wait.
#[derive(Debug, PartialEq, Eq)]
struct SendInputSegment {
    bytes: Bytes,
    delay_before: std::time::Duration,
}

/// Lay a `pane.send_input` out as ordered writes. Image-path runs travel as
/// their own pastes wherever they sit in the draft (see
/// split_image_path_chunks for why), and anything written after a path run
/// waits out Claude Code's async image conversion, which DROPS (not defers)
/// input that lands inside it. Keys follow the text after
/// SEND_INPUT_TEXT_KEY_PACING, or the attachment pacing when the text ended
/// in a path run.
fn send_input_segments(
    chunks: impl IntoIterator<Item = (Vec<u8>, bool)>,
    keys: Vec<Vec<u8>>,
) -> Vec<SendInputSegment> {
    let pacing_after = |image_paths: bool, otherwise| {
        if image_paths {
            SEND_INPUT_ATTACHMENT_KEY_PACING
        } else {
            otherwise
        }
    };
    let mut segments = Vec::new();
    let mut after_image_paths = false;
    for (bytes, is_image_paths) in chunks {
        segments.push(SendInputSegment {
            bytes: Bytes::from(bytes),
            delay_before: pacing_after(after_image_paths, std::time::Duration::ZERO),
        });
        after_image_paths = is_image_paths;
    }
    if !keys.is_empty() {
        segments.push(SendInputSegment {
            bytes: Bytes::from(keys.concat()),
            delay_before: pacing_after(after_image_paths, SEND_INPUT_TEXT_KEY_PACING),
        });
    }
    segments
}

/// Write send_input segments in order. A delayed segment rides the pane's
/// ordered input submission with the write before it as its text, so its
/// delay runs from that write's completion; later writes to the pane wait
/// behind the submission. The caller's answer does not wait for delayed
/// segments to land.
fn write_send_input_segments(
    runtime: &crate::terminal::TerminalRuntime,
    segments: Vec<SendInputSegment>,
    preserve_activity: bool,
) -> Result<(), String> {
    // Admit the exact encoded bytes before any segment can reach the terminal.
    {
        let submission: Vec<u8> = segments
            .iter()
            .flat_map(|segment| segment.bytes.iter().copied())
            .collect();
        runtime
            .validate_input_submission(&submission)
            .map_err(|err| err.to_string())?;
    }
    let mut held: Option<Bytes> = None;
    for segment in segments {
        if segment.delay_before.is_zero() {
            if let Some(bytes) = held.replace(segment.bytes) {
                runtime
                    .try_send_bytes_with_activity(bytes, !preserve_activity)
                    .map_err(|err| err.to_string())?;
            }
        } else {
            runtime
                .queue_input_submission(
                    Bytes::new(),
                    held.take().unwrap_or_default(),
                    segment.bytes,
                    segment.delay_before,
                    None,
                    None,
                    !preserve_activity,
                )
                .map_err(|err| err.to_string())?;
        }
    }
    if let Some(bytes) = held {
        runtime
            .try_send_bytes_with_activity(bytes, !preserve_activity)
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

impl App {
    pub(super) fn handle_pane_split(&mut self, id: String, params: PaneSplitParams) -> String {
        let started_by =
            self.verified_pane_starter(params.caller_pane_id.as_deref(), params.peer.as_ref());
        let target = if let Some(target_pane_id) = params.target_pane_id.as_deref() {
            self.parse_pane_id(target_pane_id)
        } else if let Some(workspace_id) = params.workspace_id.as_deref() {
            self.parse_workspace_id(workspace_id).and_then(|ws_idx| {
                let pane_id = self.state.workspaces.get(ws_idx)?.focused_pane_id()?;
                Some((ws_idx, pane_id))
            })
        } else {
            self.request_active_workspace().and_then(|ws_idx| {
                let pane_id = self.state.workspaces.get(ws_idx)?.focused_pane_id()?;
                Some((ws_idx, pane_id))
            })
        };
        let Some((ws_idx, target_pane_id)) = target else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        if self.state.is_private(ws_idx) {
            return super::private_panes::refused(id);
        }
        let extra_env = match super::env::normalize_launch_env(params.env) {
            Ok(env) => env,
            Err((code, message)) => return encode_error(id, &code, message),
        };
        let direction = match params.direction {
            crate::api::schema::SplitDirection::Right => ratatui::layout::Direction::Horizontal,
            crate::api::schema::SplitDirection::Down => ratatui::layout::Direction::Vertical,
        };
        let (rows, cols) = self
            .state
            .new_pane_size(crate::ui::NewPanePlacement::Split {
                ws_idx,
                target: target_pane_id,
                direction,
                ratio: params.ratio.unwrap_or(0.5),
            });
        let split_cwd = params.cwd.map(std::path::PathBuf::from).or_else(|| {
            let follow_cwd = self.launch_cwd_for_pane_in_workspace(ws_idx, target_pane_id);
            Some(self.resolve_new_terminal_cwd(follow_cwd))
        });
        let default_shell = self.state.default_shell.clone();
        let scrollback_limit_bytes = self.state.pane_scrollback_limit_bytes;
        let host_terminal_theme = self.state.host_terminal_theme;
        let host_terminal_appearance = self.state.host_terminal_appearance;
        let previous_focus = self.state.current_pane_focus_target();
        let Some(ws) = self.state.workspaces.get_mut(ws_idx) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let shell_config = crate::pane::PaneShellConfig::new(&default_shell, self.state.shell_mode);
        let split_result = match params.ratio {
            Some(ratio) => ws.split_pane_with_ratio(
                target_pane_id,
                direction,
                ratio,
                rows,
                cols,
                split_cwd,
                scrollback_limit_bytes,
                host_terminal_theme,
                host_terminal_appearance,
                shell_config,
                extra_env,
                params.focus,
            ),
            None => ws.split_pane(
                target_pane_id,
                direction,
                rows,
                cols,
                split_cwd,
                scrollback_limit_bytes,
                host_terminal_theme,
                host_terminal_appearance,
                shell_config,
                extra_env,
                params.focus,
            ),
        };
        let (target_tab_idx, mut new_pane) = match split_result {
            Some(Ok(result)) => result,
            Some(Err(err)) => {
                return super::responses::encode_command_error(id, "pane_split_failed", err)
            }
            None => return encode_error(id, "pane_not_found", "pane not found"),
        };
        crate::app::started_by::StarterLink::attach(started_by, &mut new_pane.terminal);
        if let Some(pane) = self.state.workspaces[ws_idx].pane_state_mut(new_pane.pane_id) {
            pane.right_click_passthrough = matches!(
                params.right_click,
                crate::api::schema::PaneRightClickTarget::Pane
            );
        }
        if params.focus {
            self.state.switch_workspace_tab(ws_idx, target_tab_idx);
            self.state
                .record_pane_focus_change(previous_focus, ws_idx, new_pane.pane_id);
            self.state.mode = crate::app::Mode::Terminal;
        }
        self.terminal_runtimes
            .insert(new_pane.terminal.id.clone(), new_pane.runtime);
        self.state
            .remove_alias_shadowed_by_new_pane(new_pane.pane_id);
        self.state
            .terminals
            .insert(new_pane.terminal.id.clone(), new_pane.terminal);
        self.schedule_session_save();
        let pane = self.pane_info(ws_idx, new_pane.pane_id).unwrap();
        self.emit_event(EventEnvelope {
            event: EventKind::PaneCreated,
            data: EventData::PaneCreated { pane: pane.clone() },
        });
        self.emit_layout_updated_event(ws_idx, target_tab_idx);

        encode_success(id, ResponseResult::PaneInfo { pane })
    }

    pub(super) fn handle_pane_list(&mut self, id: String, params: PaneListParams) -> String {
        match self.collect_panes_for_workspace(params.workspace_id.as_deref()) {
            Ok(panes) => encode_success(id, ResponseResult::PaneList { panes }),
            Err((code, message)) => encode_error(id, &code, message),
        }
    }

    pub(super) fn handle_pane_current(&mut self, id: String, params: PaneCurrentParams) -> String {
        let placed = params
            .peer
            .as_ref()
            .and_then(|peer| self.verified_caller_pane(params.caller_pane_id.as_deref(), peer))
            .filter(|(ws_idx, _)| !self.state.is_private(*ws_idx));
        let target = if placed.is_some() {
            placed
        } else if let Some(mut hint) = params.caller_pane_id {
            if let Err(error) =
                crate::api::pane_refs::resolve_target(&mut hint, self.server_reach.as_ref())
            {
                return encode_error_body(id, error);
            }
            self.parse_pane_id(&hint)
        } else {
            self.resolve_optional_pane(None)
        };
        let Some((ws_idx, pane_id)) = target else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let Some(pane) = self.pane_info(ws_idx, pane_id) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };

        encode_success(
            id,
            ResponseResult::PaneCurrent {
                pane,
                caller_placed: placed.is_some(),
            },
        )
    }

    pub(super) fn handle_pane_get(&mut self, id: String, target: PaneTarget) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&target.pane_id) else {
            return pane_not_found(id, &target.pane_id);
        };
        let Some(pane) = self.pane_info(ws_idx, pane_id) else {
            return pane_not_found(id, &target.pane_id);
        };

        encode_success(id, ResponseResult::PaneInfo { pane })
    }

    pub(super) fn handle_pane_clear(&mut self, id: String, target: PaneTarget) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&target.pane_id) else {
            return pane_not_found(id, &target.pane_id);
        };
        let Some(runtime) =
            self.state
                .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)
        else {
            return pane_not_found(id, &target.pane_id);
        };
        match runtime.clear_screen() {
            Ok(()) => encode_success(id, ResponseResult::Ok {}),
            Err(err) => encode_error(id, "pane_clear_failed", err.to_string()),
        }
    }

    pub(super) fn handle_pane_scroll(&mut self, id: String, params: PaneScrollParams) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(runtime) =
            self.state
                .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)
        else {
            return pane_not_found(id, &params.pane_id);
        };
        runtime.set_scroll_offset_from_bottom(
            usize::try_from(params.offset_from_bottom).unwrap_or(usize::MAX),
        );
        let Some(pane) = self.pane_info(ws_idx, pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        encode_success(id, ResponseResult::PaneInfo { pane })
    }

    pub(super) fn handle_pane_edit_scrollback(
        &mut self,
        id: String,
        params: PaneEditScrollbackParams,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        if self.state.is_private(ws_idx) {
            return super::private_panes::refused(id);
        }
        let is_focused = self.request_active_workspace() == Some(ws_idx)
            && self
                .state
                .workspaces
                .get(ws_idx)
                .and_then(crate::workspace::Workspace::focused_pane_id)
                == Some(pane_id);
        if !is_focused {
            return encode_error(id, "stale_pane_target", "pane is no longer focused");
        }
        match self.open_focused_scrollback_in_editor(params.line) {
            Ok(()) => encode_success(id, ResponseResult::Ok {}),
            Err(err) => super::responses::encode_command_error(id, "scrollback_editor_failed", err),
        }
    }

    pub(crate) fn pane_selection_text(
        &self,
        params: &PaneSelectionReadParams,
    ) -> Result<String, (&'static str, String)> {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return Err((
                "pane_not_found",
                format!("pane not found: {}", params.pane_id),
            ));
        };
        let Some(runtime) =
            self.state
                .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)
        else {
            return Err((
                "pane_not_found",
                format!("pane not found: {}", params.pane_id),
            ));
        };
        let before = runtime.content_seq();
        if params
            .content_revision
            .is_some_and(|revision| revision != before || !before.is_multiple_of(2))
        {
            return Err(("stale_content", "pane content changed".to_owned()));
        }
        let selection = crate::selection::Selection::absolute_range(
            pane_id,
            (params.anchor.row, params.anchor.col),
            (params.cursor.row, params.cursor.col),
        );
        let Some(text) = runtime.extract_selection(&selection) else {
            return Err((
                "selection_unavailable",
                "selection text is unavailable".to_owned(),
            ));
        };
        if params.content_revision.is_some() && runtime.content_seq() != before {
            return Err(("stale_content", "pane content changed".to_owned()));
        }
        Ok(text)
    }

    pub(super) fn handle_pane_selection_read(
        &mut self,
        id: String,
        params: PaneSelectionReadParams,
    ) -> String {
        match self.pane_selection_text(&params) {
            Ok(text) => encode_success(
                id,
                ResponseResult::PaneSelection {
                    pane_id: params.pane_id,
                    text,
                },
            ),
            Err((code, message)) => encode_error(id, code, message),
        }
    }

    pub(super) fn handle_pane_copy_motion(
        &mut self,
        id: String,
        params: PaneCopyMotionParams,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(runtime) =
            self.state
                .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)
        else {
            return pane_not_found(id, &params.pane_id);
        };
        let before = runtime.content_seq();
        if params
            .content_revision
            .is_some_and(|revision| revision != before || !before.is_multiple_of(2))
        {
            return encode_error(id, "stale_content", "pane content changed");
        }
        let target = match params.motion {
            PaneCopyMotion::LineEnd | PaneCopyMotion::FirstNonBlank => {
                let width = runtime
                    .terminal_dimensions()
                    .map_or(1, |(cols, _)| cols.max(1));
                let selection = crate::selection::Selection::absolute_range(
                    pane_id,
                    (params.cursor.row, 0),
                    (params.cursor.row, width.saturating_sub(1)),
                );
                let Some(text) = runtime.extract_selection(&selection) else {
                    return encode_error(
                        id,
                        "copy_motion_unavailable",
                        "terminal row is unavailable",
                    );
                };
                let col = match params.motion {
                    PaneCopyMotion::LineEnd => {
                        crate::copy_mode::last_character_col(&text).unwrap_or(0)
                    }
                    PaneCopyMotion::FirstNonBlank => {
                        crate::copy_mode::first_non_blank_col(&text).unwrap_or(0)
                    }
                    _ => unreachable!(),
                };
                crate::pane::TerminalTextPoint {
                    row: params.cursor.row,
                    col: col.min(width.saturating_sub(1)),
                }
            }
            PaneCopyMotion::NextWordStart
            | PaneCopyMotion::PreviousWordStart
            | PaneCopyMotion::NextWordEnd
            | PaneCopyMotion::NextBigWordStart
            | PaneCopyMotion::PreviousBigWordStart
            | PaneCopyMotion::NextBigWordEnd => {
                let motion = match params.motion {
                    PaneCopyMotion::NextWordStart => crate::pane::TerminalWordMotion::NextStart,
                    PaneCopyMotion::PreviousWordStart => {
                        crate::pane::TerminalWordMotion::PreviousStart
                    }
                    PaneCopyMotion::NextWordEnd => crate::pane::TerminalWordMotion::NextEnd,
                    PaneCopyMotion::NextBigWordStart => {
                        crate::pane::TerminalWordMotion::NextBigStart
                    }
                    PaneCopyMotion::PreviousBigWordStart => {
                        crate::pane::TerminalWordMotion::PreviousBigStart
                    }
                    PaneCopyMotion::NextBigWordEnd => crate::pane::TerminalWordMotion::NextBigEnd,
                    _ => unreachable!(),
                };
                runtime
                    .word_motion_target(params.cursor.row, params.cursor.col, motion)
                    .unwrap_or(crate::pane::TerminalTextPoint {
                        row: params.cursor.row,
                        col: params.cursor.col,
                    })
            }
            PaneCopyMotion::PreviousParagraph | PaneCopyMotion::NextParagraph => runtime
                .paragraph_motion_target(
                    params.cursor.row,
                    if params.motion == PaneCopyMotion::PreviousParagraph {
                        -1
                    } else {
                        1
                    },
                )
                .map(|target| crate::pane::TerminalTextPoint {
                    row: target.row,
                    col: params.cursor.col,
                })
                .unwrap_or(crate::pane::TerminalTextPoint {
                    row: params.cursor.row,
                    col: params.cursor.col,
                }),
        };
        let after = runtime.content_seq();
        if params.content_revision.is_some() && after != before {
            return encode_error(id, "stale_content", "pane content changed");
        }
        encode_success(
            id,
            ResponseResult::PaneCopyMotion {
                pane_id: params.pane_id,
                cursor: crate::api::schema::PaneTextPoint {
                    row: target.row,
                    col: target.col,
                },
                content_revision: after,
            },
        )
    }

    pub(super) fn handle_pane_copy_search(
        &mut self,
        id: String,
        params: PaneCopySearchParams,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(runtime) =
            self.state
                .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)
        else {
            return pane_not_found(id, &params.pane_id);
        };
        const MAX_QUERY_BYTES: usize = 4096;
        const MAX_RETURNED_MATCHES: usize = 1024;
        if params.query.len() > MAX_QUERY_BYTES {
            return encode_error(id, "query_too_large", "copy search query is too large");
        }
        let before = runtime.content_seq();
        if before != params.content_revision || !before.is_multiple_of(2) {
            return encode_error(id, "stale_content", "pane content changed");
        }
        let cursor = crate::pane::TerminalTextPoint {
            row: params.cursor.row,
            col: params.cursor.col,
        };
        let previous = params.previous.map(|previous| {
            (
                crate::pane::TerminalTextPoint {
                    row: previous.start.row,
                    col: previous.start.col,
                },
                crate::pane::TerminalTextPoint {
                    row: previous.end.row,
                    col: previous.end.col,
                },
            )
        });
        let direction = match params.direction {
            PaneCopySearchDirection::Forward => crate::pane::TerminalSearchDirection::Forward,
            PaneCopySearchDirection::Backward => crate::pane::TerminalSearchDirection::Backward,
        };
        let result = runtime.search_text_window(
            &params.query,
            params.query.chars().any(char::is_uppercase),
            direction,
            cursor,
            previous,
            MAX_RETURNED_MATCHES,
        );
        let after = runtime.content_seq();
        if after != before || !after.is_multiple_of(2) {
            return encode_error(id, "stale_content", "pane content changed");
        }
        let matches = result
            .matches
            .into_iter()
            .map(|text_match| PaneTextRange {
                start: PaneTextPoint {
                    row: text_match.start.row,
                    col: text_match.start.col,
                },
                end: PaneTextPoint {
                    row: text_match.end.row,
                    col: text_match.end.col,
                },
            })
            .collect();
        encode_success(
            id,
            ResponseResult::PaneCopySearch {
                pane_id: params.pane_id,
                content_revision: after,
                matches,
                total: u64::try_from(result.total).unwrap_or(u64::MAX),
                current: result.current.and_then(|index| u32::try_from(index).ok()),
                current_global: result
                    .current_global
                    .and_then(|index| u64::try_from(index).ok()),
            },
        )
    }

    pub(super) fn handle_pane_focus(&mut self, id: String, target: PaneTarget) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&target.pane_id) else {
            return pane_not_found(id, &target.pane_id);
        };
        let Some(_tab_idx) = self.state.workspaces[ws_idx].find_tab_index_for_pane(pane_id) else {
            return pane_not_found(id, &target.pane_id);
        };

        self.state.focus_pane_in_workspace(ws_idx, pane_id);
        self.state.mark_active_tab_seen();
        self.state.mode = crate::app::Mode::Terminal;

        let Some(pane) = self.pane_info(ws_idx, pane_id) else {
            return pane_not_found(id, &target.pane_id);
        };
        encode_success(id, ResponseResult::PaneInfo { pane })
    }

    pub(super) fn handle_pane_layout(&mut self, id: String, params: PaneLayoutParams) -> String {
        let Some((ws_idx, pane_id)) = self.resolve_optional_pane(params.pane_id.as_deref()) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let Some(tab_idx) = self.state.workspaces[ws_idx].find_tab_index_for_pane(pane_id) else {
            return pane_not_found(
                id,
                &self.public_pane_id(ws_idx, pane_id).unwrap_or_default(),
            );
        };
        let Some(layout) = self.pane_layout_snapshot(ws_idx, tab_idx) else {
            return encode_error(id, "pane_layout_unavailable", "pane layout unavailable");
        };

        encode_success(id, ResponseResult::PaneLayout { layout })
    }

    pub(super) fn handle_pane_process_info(
        &mut self,
        id: String,
        params: PaneProcessInfoParams,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.resolve_optional_pane(params.pane_id.as_deref()) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let Some((runtime, _workspace_id)) = self.lookup_runtime(ws_idx, pane_id) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let Some(public_pane_id) = self.public_pane_id(ws_idx, pane_id) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let shell_pid = runtime.child_pid();
        let foreground_job = shell_pid.and_then(crate::detect::foreground_job);
        let foreground_process_group_id = foreground_job.as_ref().map(|job| job.process_group_id);
        let foreground_processes = foreground_job
            .map(|job| {
                job.processes
                    .into_iter()
                    .map(|process| PaneProcessInfoProcess {
                        pid: process.pid,
                        name: process.name,
                        argv0: process.argv0,
                        argv: process.argv,
                        cmdline: process.cmdline,
                        cwd: crate::platform::process_cwd(process.pid)
                            .map(|cwd| cwd.display().to_string()),
                    })
                    .collect()
            })
            .unwrap_or_default();

        encode_success(
            id,
            ResponseResult::PaneProcessInfo {
                process_info: PaneProcessInfo {
                    pane_id: public_pane_id,
                    shell_pid,
                    foreground_process_group_id,
                    tty: None,
                    foreground_processes,
                },
            },
        )
    }

    pub(super) fn handle_pane_neighbor(
        &mut self,
        id: String,
        params: PaneNeighborParams,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.resolve_optional_pane(params.pane_id.as_deref()) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let Some(tab_idx) = self.state.workspaces[ws_idx].find_tab_index_for_pane(pane_id) else {
            return pane_not_found(
                id,
                &self.public_pane_id(ws_idx, pane_id).unwrap_or_default(),
            );
        };
        let Some(source_public_id) = self.public_pane_id(ws_idx, pane_id) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let neighbor_pane_id = self
            .directional_pane_target(ws_idx, tab_idx, pane_id, params.direction)
            .and_then(|pane_id| self.public_pane_id(ws_idx, pane_id));
        let Some(layout) = self.pane_layout_snapshot(ws_idx, tab_idx) else {
            return encode_error(id, "pane_layout_unavailable", "pane layout unavailable");
        };

        encode_success(
            id,
            ResponseResult::PaneNeighbor {
                neighbor: PaneNeighborResult {
                    pane_id: source_public_id,
                    direction: params.direction,
                    neighbor_pane_id,
                    layout,
                },
            },
        )
    }

    pub(super) fn handle_pane_edges(&mut self, id: String, params: PaneEdgesParams) -> String {
        let Some((ws_idx, pane_id)) = self.resolve_optional_pane(params.pane_id.as_deref()) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let Some(tab_idx) = self.state.workspaces[ws_idx].find_tab_index_for_pane(pane_id) else {
            return pane_not_found(
                id,
                &self.public_pane_id(ws_idx, pane_id).unwrap_or_default(),
            );
        };
        let Some(tab) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.tabs.get(tab_idx))
        else {
            return encode_error(id, "pane_layout_unavailable", "pane layout unavailable");
        };
        let area = self.state.view.terminal_area;
        let Some(info) = tab
            .layout
            .panes(area)
            .into_iter()
            .find(|info| info.id == pane_id)
        else {
            return pane_not_found(
                id,
                &self.public_pane_id(ws_idx, pane_id).unwrap_or_default(),
            );
        };
        let Some(pane_public_id) = self.public_pane_id(ws_idx, pane_id) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let Some(layout) = self.pane_layout_snapshot(ws_idx, tab_idx) else {
            return encode_error(id, "pane_layout_unavailable", "pane layout unavailable");
        };

        encode_success(
            id,
            ResponseResult::PaneEdges {
                edges: PaneEdgesResult {
                    pane_id: pane_public_id,
                    left: info.rect.x <= area.x,
                    right: info.rect.x + info.rect.width >= area.x + area.width,
                    up: info.rect.y <= area.y,
                    down: info.rect.y + info.rect.height >= area.y + area.height,
                    layout,
                },
            },
        )
    }

    pub(super) fn handle_pane_focus_direction(
        &mut self,
        id: String,
        params: PaneFocusDirectionParams,
    ) -> String {
        let Some((ws_idx, source_pane_id)) = self.resolve_optional_pane(params.pane_id.as_deref())
        else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let Some(tab_idx) = self.state.workspaces[ws_idx].find_tab_index_for_pane(source_pane_id)
        else {
            return pane_not_found(
                id,
                &self
                    .public_pane_id(ws_idx, source_pane_id)
                    .unwrap_or_default(),
            );
        };
        let Some(source_public_id) = self.public_pane_id(ws_idx, source_pane_id) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let target =
            self.directional_pane_target(ws_idx, tab_idx, source_pane_id, params.direction);
        let reason = target
            .is_none()
            .then_some(PaneFocusDirectionReason::NoNeighbor);

        let keep_desk = self.keeps_private_desk_focus(ws_idx);
        if let Some(target_pane_id) = target {
            if keep_desk {
                self.state
                    .focus_pane_inside_workspace(ws_idx, target_pane_id);
            } else {
                self.state.focus_pane_in_workspace(ws_idx, target_pane_id);
                self.state.switch_workspace_tab(ws_idx, tab_idx);
                self.state.mode = crate::app::Mode::Terminal;
            }
        }
        let focused_pane_id = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.tabs.get(tab_idx))
            .map(|tab| tab.layout.focused())
            .and_then(|pane_id| self.public_pane_id(ws_idx, pane_id));
        let Some(layout) = self.pane_layout_snapshot(ws_idx, tab_idx) else {
            return encode_error(id, "pane_layout_unavailable", "pane layout unavailable");
        };

        encode_success(
            id,
            ResponseResult::PaneFocusDirection {
                focus: PaneFocusDirectionResult {
                    changed: target.is_some(),
                    reason,
                    source_pane_id: source_public_id,
                    focused_pane_id,
                    layout,
                },
            },
        )
    }

    pub(super) fn handle_pane_resize(&mut self, id: String, params: PaneResizeParams) -> String {
        let Some((ws_idx, pane_id)) = self.resolve_optional_pane(params.pane_id.as_deref()) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let Some(tab_idx) = self.state.workspaces[ws_idx].find_tab_index_for_pane(pane_id) else {
            return pane_not_found(
                id,
                &self.public_pane_id(ws_idx, pane_id).unwrap_or_default(),
            );
        };
        let Some(pane_public_id) = self.public_pane_id(ws_idx, pane_id) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };

        let amount = params
            .amount
            .filter(|amount| amount.is_finite())
            .unwrap_or(0.05)
            .abs()
            .min(0.5);
        let direction: NavDirection = params.direction.into();
        let area = self.state.view.terminal_area;
        let changed = self
            .state
            .workspaces
            .get_mut(ws_idx)
            .and_then(|ws| ws.tabs.get_mut(tab_idx))
            .is_some_and(|tab| tab.layout.resize_pane(pane_id, direction, amount, area));
        if changed {
            self.schedule_session_save();
        }

        let Some(layout) = self.pane_layout_snapshot(ws_idx, tab_idx) else {
            return encode_error(id, "pane_layout_unavailable", "pane layout unavailable");
        };
        let focused_pane_id = layout.focused_pane_id.clone();
        if changed {
            self.emit_layout_updated_snapshot(layout.clone());
        }

        encode_success(
            id,
            ResponseResult::PaneResize {
                resize: PaneResizeResult {
                    changed,
                    reason: (!changed).then_some(PaneResizeReason::Unchanged),
                    pane_id: pane_public_id,
                    focused_pane_id,
                    layout,
                },
            },
        )
    }

    pub(super) fn handle_pane_swap(&mut self, id: String, params: PaneSwapParams) -> String {
        let directional = params.direction.is_some();
        let explicit = params.source_pane_id.is_some() || params.target_pane_id.is_some();
        if directional == explicit {
            return encode_error(
                id,
                "invalid_pane_swap",
                "provide either direction with optional pane_id, or source_pane_id and target_pane_id",
            );
        }

        let (ws_idx, tab_idx, source_pane_id, target_pane_id, reason) = if let Some(direction) =
            params.direction
        {
            let Some((ws_idx, source_pane_id)) =
                self.resolve_swap_source(params.pane_id.as_deref())
            else {
                return encode_error(id, "pane_not_found", "source pane not found");
            };
            let Some(tab_idx) =
                self.state.workspaces[ws_idx].find_tab_index_for_pane(source_pane_id)
            else {
                return pane_not_found(
                    id,
                    &self
                        .public_pane_id(ws_idx, source_pane_id)
                        .unwrap_or_default(),
                );
            };
            let target = self.directional_pane_target(ws_idx, tab_idx, source_pane_id, direction);
            match target {
                Some(target_pane_id) => {
                    (ws_idx, tab_idx, source_pane_id, Some(target_pane_id), None)
                }
                None => (
                    ws_idx,
                    tab_idx,
                    source_pane_id,
                    None,
                    Some(PaneSwapReason::NoNeighbor),
                ),
            }
        } else {
            let Some(source_raw) = params.source_pane_id.as_deref() else {
                return encode_error(id, "invalid_pane_swap", "missing source_pane_id");
            };
            let Some(target_raw) = params.target_pane_id.as_deref() else {
                return encode_error(id, "invalid_pane_swap", "missing target_pane_id");
            };
            let source = self
                .parse_pane_id(source_raw)
                .and_then(|(ws_idx, pane_id)| {
                    let tab_idx = self.state.workspaces[ws_idx].find_tab_index_for_pane(pane_id)?;
                    Some((ws_idx, tab_idx, pane_id))
                });
            let target = self
                .parse_pane_id(target_raw)
                .and_then(|(ws_idx, pane_id)| {
                    let tab_idx = self.state.workspaces[ws_idx].find_tab_index_for_pane(pane_id)?;
                    Some((ws_idx, tab_idx, pane_id))
                });
            let response_context = source
                .map(|(ws_idx, tab_idx, _)| (ws_idx, tab_idx))
                .or_else(|| target.map(|(ws_idx, tab_idx, _)| (ws_idx, tab_idx)))
                .or_else(|| {
                    let ws_idx = self.request_active_workspace()?;
                    let tab_idx = self.state.workspaces.get(ws_idx)?.active_tab_index();
                    Some((ws_idx, tab_idx))
                });
            let Some((ws_idx, tab_idx)) = response_context else {
                return encode_error(id, "pane_layout_unavailable", "pane layout unavailable");
            };
            let source_pane_id = source
                .map(|(_, _, pane_id)| pane_id)
                .or_else(|| {
                    self.state
                        .workspaces
                        .get(ws_idx)?
                        .tabs
                        .get(tab_idx)
                        .map(|tab| tab.layout.focused())
                })
                .unwrap_or(PaneId::from_raw(0));
            let target_pane_id = target.map(|(_, _, pane_id)| pane_id);
            let reason = match (source, target) {
                (None, _) | (_, None) => Some(PaneSwapReason::NotFound),
                (Some((_, _, source)), Some((_, _, target))) if source == target => {
                    Some(PaneSwapReason::SamePane)
                }
                (Some((source_ws, source_tab, _)), Some((target_ws, target_tab, _)))
                    if source_ws != target_ws || source_tab != target_tab =>
                {
                    Some(PaneSwapReason::CrossTab)
                }
                _ => None,
            };
            (ws_idx, tab_idx, source_pane_id, target_pane_id, reason)
        };

        let keep_desk = self.keeps_private_desk_focus(ws_idx);
        let mut changed = false;
        if reason.is_none() {
            if let Some(target_pane_id) = target_pane_id {
                let previous_focus = self.state.current_pane_focus_target();
                if let Some(tab) = self
                    .state
                    .workspaces
                    .get_mut(ws_idx)
                    .and_then(|ws| ws.tabs.get_mut(tab_idx))
                {
                    changed = tab.layout.swap_panes(source_pane_id, target_pane_id);
                    tab.layout.focus_pane(source_pane_id);
                    if changed {
                        if keep_desk {
                            if let Some(ws) = self.state.workspaces.get_mut(ws_idx) {
                                ws.switch_tab(tab_idx);
                            }
                        } else {
                            self.state.switch_workspace_tab(ws_idx, tab_idx);
                            self.state.record_pane_focus_change(
                                previous_focus,
                                ws_idx,
                                source_pane_id,
                            );
                        }
                        self.state.mark_session_dirty();
                        self.schedule_session_save();
                    }
                }
            }
        }

        let source_public_id = match params.source_pane_id {
            Some(raw) => self
                .parse_pane_id(&raw)
                .and_then(|(idx, pane_id)| {
                    self.state
                        .workspaces
                        .get(idx)?
                        .find_tab_index_for_pane(pane_id)?;
                    self.public_pane_id(idx, pane_id)
                })
                .unwrap_or(raw),
            None => self
                .public_pane_id(ws_idx, source_pane_id)
                .unwrap_or_default(),
        };
        let target_public_id = match params.target_pane_id {
            Some(raw) => self
                .parse_pane_id(&raw)
                .and_then(|(idx, pane_id)| {
                    self.state
                        .workspaces
                        .get(idx)?
                        .find_tab_index_for_pane(pane_id)?;
                    self.public_pane_id(idx, pane_id)
                })
                .or(Some(raw)),
            None => target_pane_id.and_then(|pane_id| self.public_pane_id(ws_idx, pane_id)),
        };
        let Some(layout) = self.pane_layout_snapshot(ws_idx, tab_idx) else {
            return encode_error(id, "pane_layout_unavailable", "pane layout unavailable");
        };
        let focused_pane_id = layout.focused_pane_id.clone();
        if changed {
            self.emit_layout_updated_snapshot(layout.clone());
        }

        encode_success(
            id,
            ResponseResult::PaneSwap {
                swap: PaneSwapResult {
                    changed,
                    reason,
                    source_pane_id: source_public_id,
                    target_pane_id: target_public_id,
                    focused_pane_id,
                    layout,
                },
            },
        )
    }

    pub(super) fn handle_pane_move(&mut self, id: String, params: PaneMoveParams) -> String {
        let PaneMoveParams {
            pane_id,
            destination,
            focus,
        } = params;
        let Some((source_ws_idx, source_pane_id)) = self.parse_pane_id(&pane_id) else {
            return encode_error(id, "pane_not_found", "source pane not found");
        };
        let Some(source_tab_idx) =
            self.state.workspaces[source_ws_idx].find_tab_index_for_pane(source_pane_id)
        else {
            return encode_error(id, "pane_not_found", "source pane not found");
        };
        let target_ws = match &destination {
            PaneMoveDestination::Tab { tab_id, .. } => {
                self.parse_tab_id(tab_id).map(|(idx, _)| idx)
            }
            PaneMoveDestination::NewTab {
                workspace_id: Some(id),
                ..
            } => self.parse_workspace_id(id),
            _ => None,
        };
        if self.state.is_private(source_ws_idx)
            || target_ws.is_some_and(|idx| self.state.is_private(idx))
        {
            return super::private_panes::refused(id);
        }
        let previous_pane_id = self
            .public_pane_id(source_ws_idx, source_pane_id)
            .unwrap_or_else(|| pane_id.clone());
        let previous_workspace_id = self.public_workspace_id(source_ws_idx);
        let Some(previous_tab_id) = self.public_tab_id(source_ws_idx, source_tab_idx) else {
            return encode_error(id, "tab_not_found", "source tab not found");
        };
        let Some(source_terminal_id) = self
            .state
            .workspaces
            .get(source_ws_idx)
            .and_then(|ws| ws.tabs.get(source_tab_idx))
            .and_then(|tab| tab.terminal_id(source_pane_id))
            .cloned()
        else {
            return encode_error(id, "pane_not_found", "source pane not found");
        };
        let recovery_context = PaneMoveRecoveryContext {
            source_ws_idx,
            previous_workspace_id: previous_workspace_id.clone(),
            previous_workspace_label: self.state.workspaces[source_ws_idx].custom_name.clone(),
            previous_tab_label: self.state.workspaces[source_ws_idx].tabs[source_tab_idx]
                .custom_name
                .clone(),
            previous_worktree_space: self.state.workspaces[source_ws_idx].worktree_space.clone(),
            identity_cwd: self.state.workspaces[source_ws_idx].identity_cwd.clone(),
        };

        if self.state.workspaces[source_ws_idx].tabs[source_tab_idx].zoomed {
            let Some(layout) = self.pane_layout_snapshot(source_ws_idx, source_tab_idx) else {
                return encode_error(id, "pane_layout_unavailable", "pane layout unavailable");
            };
            let Some(pane) = self.pane_info(source_ws_idx, source_pane_id) else {
                return encode_error(id, "pane_not_found", "source pane not found");
            };
            return encode_unchanged_pane_move(
                id,
                PaneMoveReason::ZoomedTab,
                previous_pane_id,
                previous_workspace_id,
                previous_tab_id,
                pane,
                Some(layout.clone()),
                layout,
            );
        }

        let resolved = match destination {
            PaneMoveDestination::Tab {
                tab_id,
                target_pane_id,
                split,
                ratio,
            } => {
                let Some((target_ws_idx, target_tab_idx)) = self.parse_tab_id(&tab_id) else {
                    return encode_error(id, "tab_not_found", format!("tab {tab_id} not found"));
                };
                if source_ws_idx == target_ws_idx && source_tab_idx == target_tab_idx {
                    let Some(layout) = self.pane_layout_snapshot(source_ws_idx, source_tab_idx)
                    else {
                        return encode_error(
                            id,
                            "pane_layout_unavailable",
                            "pane layout unavailable",
                        );
                    };
                    let Some(pane) = self.pane_info(source_ws_idx, source_pane_id) else {
                        return encode_error(id, "pane_not_found", "source pane not found");
                    };
                    return encode_unchanged_pane_move(
                        id,
                        PaneMoveReason::SameTab,
                        previous_pane_id,
                        previous_workspace_id,
                        previous_tab_id,
                        pane,
                        Some(layout.clone()),
                        layout,
                    );
                }
                if self.state.workspaces[target_ws_idx].tabs[target_tab_idx].zoomed {
                    let Some(source_layout) =
                        self.pane_layout_snapshot(source_ws_idx, source_tab_idx)
                    else {
                        return encode_error(
                            id,
                            "pane_layout_unavailable",
                            "pane layout unavailable",
                        );
                    };
                    let Some(target_layout) =
                        self.pane_layout_snapshot(target_ws_idx, target_tab_idx)
                    else {
                        return encode_error(
                            id,
                            "pane_layout_unavailable",
                            "pane layout unavailable",
                        );
                    };
                    let Some(pane) = self.pane_info(source_ws_idx, source_pane_id) else {
                        return encode_error(id, "pane_not_found", "source pane not found");
                    };
                    return encode_unchanged_pane_move(
                        id,
                        PaneMoveReason::ZoomedTab,
                        previous_pane_id,
                        previous_workspace_id,
                        previous_tab_id,
                        pane,
                        Some(source_layout),
                        target_layout,
                    );
                }
                let target_pane_id = match target_pane_id {
                    Some(raw) => {
                        let Some((pane_ws_idx, pane_id)) = self.parse_pane_id(&raw) else {
                            return encode_error(
                                id,
                                "target_pane_not_found",
                                format!("target pane {raw} not found"),
                            );
                        };
                        let pane_tab_idx =
                            self.state.workspaces[pane_ws_idx].find_tab_index_for_pane(pane_id);
                        if pane_ws_idx != target_ws_idx || pane_tab_idx != Some(target_tab_idx) {
                            return encode_error(
                                id,
                                "target_pane_not_found",
                                format!("target pane {raw} is not in tab {tab_id}"),
                            );
                        }
                        pane_id
                    }
                    None => self.state.workspaces[target_ws_idx].tabs[target_tab_idx]
                        .layout
                        .focused(),
                };
                let Some(target_tab_id) = self.public_tab_id(target_ws_idx, target_tab_idx) else {
                    return encode_error(id, "tab_not_found", format!("tab {tab_id} not found"));
                };
                ResolvedPaneMoveDestination::ExistingTab {
                    tab_id: target_tab_id,
                    target_pane_id,
                    split,
                    ratio: ratio.unwrap_or(0.5),
                    cross_workspace: source_ws_idx != target_ws_idx,
                }
            }
            PaneMoveDestination::NewTab {
                workspace_id,
                label,
            } => {
                let target_workspace_id = if let Some(workspace_id) = workspace_id {
                    let Some(ws_idx) = self.parse_workspace_id(&workspace_id) else {
                        return encode_error(
                            id,
                            "workspace_not_found",
                            format!("workspace {workspace_id} not found"),
                        );
                    };
                    self.public_workspace_id(ws_idx)
                } else {
                    previous_workspace_id.clone()
                };
                ResolvedPaneMoveDestination::NewTab {
                    workspace_id: target_workspace_id,
                    label,
                }
            }
            PaneMoveDestination::NewWorkspace { label, tab_label } => {
                ResolvedPaneMoveDestination::NewWorkspace { label, tab_label }
            }
        };

        let previous_focus = self.state.current_pane_focus_target();
        let taken = match self
            .state
            .workspaces
            .get_mut(source_ws_idx)
            .and_then(|ws| ws.take_pane_for_move(source_pane_id))
        {
            Some(taken) => taken,
            None => return encode_error(id, "pane_move_failed", "source pane could not be moved"),
        };
        let source_removed_tab_id = taken.removed_tab_idx.map(|_| previous_tab_id.clone());
        let source_workspace_empty = taken.workspace_empty;
        let moved = taken.moved;
        let cross_workspace = match &resolved {
            ResolvedPaneMoveDestination::ExistingTab {
                cross_workspace, ..
            } => *cross_workspace,
            ResolvedPaneMoveDestination::NewTab { workspace_id, .. } => {
                workspace_id != &previous_workspace_id
            }
            ResolvedPaneMoveDestination::NewWorkspace { .. } => true,
        };
        if cross_workspace {
            if let Some(ws) = self.state.workspaces.get_mut(source_ws_idx) {
                ws.unregister_moved_pane(source_pane_id);
            }
            self.state
                .public_pane_id_aliases
                .insert(previous_pane_id.clone(), source_pane_id);
        }

        let mut closed_workspace_id = None;
        if source_workspace_empty && cross_workspace {
            self.state.workspaces.remove(source_ws_idx);
            closed_workspace_id = Some(previous_workspace_id.clone());
            if self.state.workspaces.is_empty() {
                self.state.active = None;
                self.state.selected = 0;
            } else {
                if let Some(active) = self.state.active {
                    if active == source_ws_idx {
                        self.state.active =
                            Some(source_ws_idx.min(self.state.workspaces.len() - 1));
                    } else if active > source_ws_idx {
                        self.state.active = Some(active - 1);
                    }
                }
                if self.state.selected == source_ws_idx {
                    self.state.selected = source_ws_idx.min(self.state.workspaces.len() - 1);
                } else if self.state.selected > source_ws_idx {
                    self.state.selected -= 1;
                }
            }
        }

        let mut created_workspace = false;
        let mut created_tab = false;
        let (target_ws_idx, target_tab_idx, moved_pane_id) = match resolved {
            ResolvedPaneMoveDestination::ExistingTab {
                tab_id,
                target_pane_id,
                split,
                ratio,
                cross_workspace: _,
            } => {
                let Some((target_ws_idx, target_tab_idx)) = self.parse_tab_id(&tab_id) else {
                    self.recover_failed_pane_move(recovery_context, moved);
                    return encode_error(id, "pane_move_failed", "target tab disappeared");
                };
                let direction = split_direction_to_layout(split);
                let moved_pane_id = match self.state.workspaces[target_ws_idx]
                    .insert_moved_pane_into_tab(
                        target_tab_idx,
                        target_pane_id,
                        moved,
                        direction,
                        ratio,
                        focus,
                    ) {
                    Ok(pane_id) => pane_id,
                    Err((error, moved)) => {
                        self.recover_failed_pane_move(recovery_context, moved);
                        return super::responses::encode_command_error(
                            id,
                            "pane_move_failed",
                            error,
                        );
                    }
                };
                (target_ws_idx, target_tab_idx, moved_pane_id)
            }
            ResolvedPaneMoveDestination::NewTab {
                workspace_id,
                label,
            } => {
                let Some(target_ws_idx) = self.parse_workspace_id(&workspace_id) else {
                    self.recover_failed_pane_move(recovery_context, moved);
                    return encode_error(id, "pane_move_failed", "target workspace disappeared");
                };
                let moved_pane_id = moved.pane_id;
                let target_tab_idx = match self.state.workspaces[target_ws_idx]
                    .create_tab_from_existing_pane(
                        moved,
                        label,
                        self.event_tx.clone(),
                        self.render_notify.clone(),
                        self.render_dirty.clone(),
                    ) {
                    Ok(tab_idx) => tab_idx,
                    Err((error, moved)) => {
                        self.recover_failed_pane_move(recovery_context, moved);
                        return super::responses::encode_command_error(
                            id,
                            "pane_move_failed",
                            error,
                        );
                    }
                };
                created_tab = true;
                (target_ws_idx, target_tab_idx, moved_pane_id)
            }
            ResolvedPaneMoveDestination::NewWorkspace { label, tab_label } => {
                let identity_cwd = self
                    .state
                    .terminals
                    .get(&source_terminal_id)
                    .map(|terminal| terminal.cwd.clone())
                    .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| "/".into()));
                let moved_pane_id = moved.pane_id;
                let workspace = crate::workspace::Workspace::from_existing_pane(
                    label,
                    tab_label,
                    identity_cwd,
                    moved,
                    self.event_tx.clone(),
                    self.render_notify.clone(),
                    self.render_dirty.clone(),
                );
                self.state.workspaces.push(workspace);
                let target_ws_idx = self.state.workspaces.len() - 1;
                created_workspace = true;
                created_tab = true;
                (target_ws_idx, 0, moved_pane_id)
            }
        };

        if focus || self.state.active.is_none() {
            self.state
                .switch_workspace_tab(target_ws_idx, target_tab_idx);
            self.state
                .record_pane_focus_change(previous_focus, target_ws_idx, moved_pane_id);
            self.state.mode = crate::app::Mode::Terminal;
        }
        let created_workspace = created_workspace.then(|| self.workspace_info(target_ws_idx));
        let created_tab = if created_tab {
            self.tab_info(target_ws_idx, target_tab_idx)
        } else {
            None
        };

        self.state.remove_alias_shadowed_by_new_pane(moved_pane_id);
        self.state.mark_session_dirty();
        self.schedule_session_save();
        let Some(pane) = self.pane_info(target_ws_idx, moved_pane_id) else {
            return encode_error(id, "pane_move_failed", "moved pane is unavailable");
        };
        if cross_workspace {
            self.state
                .retarget_starter(&previous_pane_id, pane.pane_id.clone());
            if !pane.private {
                self.state
                    .enqueue_logbook_events([crate::persist::logbook::Event::PaneMoved {
                        pane: pane.pane_id.clone(),
                        terminal: source_terminal_id,
                        at: crate::persist::logbook::now_ms(),
                    }]);
                self.flush_logbook();
            }
        }
        let source_layout = if closed_workspace_id.is_none() {
            self.parse_tab_id(&previous_tab_id)
                .and_then(|(ws_idx, tab_idx)| self.pane_layout_snapshot(ws_idx, tab_idx))
        } else {
            None
        };
        let Some(target_layout) = self.pane_layout_snapshot(target_ws_idx, target_tab_idx) else {
            return encode_error(id, "pane_layout_unavailable", "pane layout unavailable");
        };
        let focused_pane_id = target_layout.focused_pane_id.clone();
        let move_result = PaneMoveResult {
            changed: true,
            reason: None,
            previous_pane_id: previous_pane_id.clone(),
            previous_workspace_id: previous_workspace_id.clone(),
            previous_tab_id: previous_tab_id.clone(),
            pane: Box::new(pane.clone()),
            source_layout: source_layout.clone().map(Box::new),
            target_layout: Box::new(target_layout),
            created_workspace: created_workspace.clone(),
            created_tab: created_tab.clone(),
            closed_workspace_id: closed_workspace_id.clone(),
            closed_tab_id: source_removed_tab_id.clone(),
            focused_pane_id,
        };
        if let Some(closed_tab_id) = &source_removed_tab_id {
            self.emit_event(EventEnvelope {
                event: EventKind::TabClosed,
                data: EventData::TabClosed {
                    privacy: Default::default(),
                    tab_id: closed_tab_id.clone(),
                    workspace_id: previous_workspace_id.clone(),
                },
            });
        }
        if let Some(closed_workspace_id) = &closed_workspace_id {
            self.emit_event(EventEnvelope {
                event: EventKind::WorkspaceClosed,
                data: EventData::WorkspaceClosed {
                    privacy: Default::default(),
                    workspace_id: closed_workspace_id.clone(),
                    workspace: None,
                },
            });
        }
        if let Some(workspace) = &created_workspace {
            self.emit_event(EventEnvelope {
                event: EventKind::WorkspaceCreated,
                data: EventData::WorkspaceCreated {
                    workspace: workspace.clone(),
                },
            });
        }
        if let Some(tab) = &created_tab {
            self.emit_event(EventEnvelope {
                event: EventKind::TabCreated,
                data: EventData::TabCreated { tab: tab.clone() },
            });
        }
        self.emit_event(EventEnvelope {
            event: EventKind::PaneMoved,
            data: EventData::PaneMoved {
                previous_pane_id,
                previous_workspace_id,
                previous_tab_id,
                pane: Box::new(pane),
                created_workspace,
                created_tab,
                closed_workspace_id,
                closed_tab_id: source_removed_tab_id,
            },
        });
        if let Some(source_layout) = source_layout {
            self.emit_layout_updated_snapshot(source_layout);
        }
        self.emit_layout_updated_snapshot((*move_result.target_layout).clone());

        encode_success(id, ResponseResult::PaneMove { move_result })
    }

    fn recover_failed_pane_move(
        &mut self,
        context: PaneMoveRecoveryContext,
        moved: crate::workspace::MovedPane,
    ) {
        let source_workspace = self.parse_workspace_id(&context.previous_workspace_id);
        let moved = if let Some(ws_idx) = source_workspace {
            match self.state.workspaces[ws_idx].create_tab_from_existing_pane(
                moved,
                context.previous_tab_label.clone(),
                self.event_tx.clone(),
                self.render_notify.clone(),
                self.render_dirty.clone(),
            ) {
                Ok(_) => {
                    self.state.mark_session_dirty();
                    self.schedule_session_save();
                    return;
                }
                Err((_, moved)) => moved,
            }
        } else {
            moved
        };
        {
            let mut workspace = crate::workspace::Workspace::from_existing_pane(
                context.previous_workspace_label,
                context.previous_tab_label,
                context.identity_cwd,
                moved,
                self.event_tx.clone(),
                self.render_notify.clone(),
                self.render_dirty.clone(),
            );
            if source_workspace.is_none() {
                workspace.id = context.previous_workspace_id;
            }
            workspace.worktree_space = context.previous_worktree_space;
            let insert_idx = context.source_ws_idx.min(self.state.workspaces.len());
            if let Some(active) = self.state.active {
                if active >= insert_idx {
                    self.state.active = Some(active + 1);
                }
            }
            if self.state.selected >= insert_idx && !self.state.workspaces.is_empty() {
                self.state.selected += 1;
            }
            self.state.workspaces.insert(insert_idx, workspace);
        }
        self.state.mark_session_dirty();
        self.schedule_session_save();
    }

    pub(super) fn handle_pane_zoom(&mut self, id: String, params: PaneZoomParams) -> String {
        let Some((ws_idx, pane_id)) = self.resolve_optional_pane(params.pane_id.as_deref()) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let Some(tab_idx) = self.state.workspaces[ws_idx].find_tab_index_for_pane(pane_id) else {
            return pane_not_found(
                id,
                &self.public_pane_id(ws_idx, pane_id).unwrap_or_default(),
            );
        };
        let Some(pane_public_id) = self.public_pane_id(ws_idx, pane_id) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let command = match params.mode {
            PaneZoomMode::Toggle => PaneZoomCommand::Toggle,
            PaneZoomMode::On => PaneZoomCommand::On,
            PaneZoomMode::Off => PaneZoomCommand::Off,
        };
        let keep_desk = self.keeps_private_desk_focus(ws_idx);
        let Some(outcome) = self
            .state
            .apply_pane_zoom_with_scope(ws_idx, pane_id, command, keep_desk)
        else {
            return pane_not_found(id, &pane_public_id);
        };
        if outcome.changed || outcome.focus_changed {
            self.schedule_session_save();
        }
        if !keep_desk {
            self.state.mode = crate::app::Mode::Terminal;
        }
        let Some(layout) = self.pane_layout_snapshot(ws_idx, tab_idx) else {
            return encode_error(id, "pane_layout_unavailable", "pane layout unavailable");
        };
        let focused_pane_id = layout.focused_pane_id.clone();
        if outcome.changed || outcome.focus_changed {
            self.emit_layout_updated_snapshot(layout.clone());
        }

        encode_success(
            id,
            ResponseResult::PaneZoom {
                zoom: PaneZoomResult {
                    changed: outcome.changed || outcome.focus_changed,
                    zoom_changed: outcome.changed,
                    focus_changed: outcome.focus_changed,
                    reason: outcome.reason.map(|reason| match reason {
                        PaneZoomNoopReason::SinglePane => PaneZoomReason::SinglePane,
                        PaneZoomNoopReason::AlreadyZoomed => PaneZoomReason::AlreadyZoomed,
                        PaneZoomNoopReason::AlreadyUnzoomed => PaneZoomReason::AlreadyUnzoomed,
                    }),
                    pane_id: pane_public_id,
                    focused_pane_id,
                    zoomed: outcome.zoomed,
                    layout,
                },
            },
        )
    }

    pub(super) fn handle_pane_input_set(
        &mut self,
        id: String,
        params: PaneInputSetParams,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(pane) = self
            .state
            .workspaces
            .get_mut(ws_idx)
            .and_then(|workspace| workspace.pane_state_mut(pane_id))
        else {
            return pane_not_found(id, &params.pane_id);
        };
        pane.right_click_passthrough = matches!(
            params.right_click,
            crate::api::schema::PaneRightClickTarget::Pane
        );
        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_pane_rename(&mut self, id: String, params: PaneRenameParams) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(terminal_id) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .cloned()
        else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(terminal) = self.state.terminals.get_mut(&terminal_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        if let Some(through) = params.kept_through.as_deref() {
            let Some(label) = params
                .label
                .as_deref()
                .filter(|label| terminal.manual_label.as_deref() == Some(*label))
            else {
                return encode_error(
                    id,
                    "label_mismatch",
                    "kept_through requires the unchanged standing label",
                );
            };
            let changed = match terminal.keep_manual_label_through(label, through) {
                Ok(changed) => changed,
                Err(message) => return encode_error(id, "invalid_request", message),
            };
            if changed {
                self.state.mark_session_dirty();
                self.emit_pane_kept_presentation_changed(ws_idx, pane_id);
            }
            let Some(pane) = self.pane_info(ws_idx, pane_id) else {
                return pane_not_found(id, &params.pane_id);
            };
            return encode_success(id, ResponseResult::PaneInfo { pane });
        }
        let before = (
            terminal.manual_label.clone(),
            terminal.label_source,
            terminal.label_at,
            terminal.name_kept_through.clone(),
        );
        match params.label.map(|label| label.trim().to_string()) {
            // A name committed again in the same words is still a name
            // committed: it restamps the time and takes the source, which
            // is how someone re-typing an automatic name makes it theirs.
            Some(label) if !label.is_empty() => {
                terminal.set_manual_label_from(label, params.source)
            }
            _ => terminal.clear_manual_label(),
        }
        let kept_changed = before
            != (
                terminal.manual_label.clone(),
                terminal.label_source,
                terminal.label_at,
                terminal.name_kept_through.clone(),
            );
        self.state.mark_session_dirty();
        if kept_changed {
            self.state.record_logbook_label(ws_idx, pane_id);
            self.flush_logbook();
            self.emit_pane_kept_presentation_changed(ws_idx, pane_id);
        }
        let pane = self.pane_info(ws_idx, pane_id).unwrap();

        encode_success(id, ResponseResult::PaneInfo { pane })
    }

    /// Set or clear the pane's pin. One method for both directions, resolved
    /// and answered exactly as a rename is, so the client that toggled it can
    /// fold the answer instead of waiting for its next snapshot.
    pub(super) fn handle_pane_set_pinned(
        &mut self,
        id: String,
        params: PaneSetPinnedParams,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(terminal_id) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .cloned()
        else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(terminal) = self.state.terminals.get_mut(&terminal_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let pinned_changed = terminal.pinned != params.pinned;
        terminal.set_pinned(params.pinned);
        self.state.mark_session_dirty();
        if pinned_changed {
            self.emit_pane_kept_presentation_changed(ws_idx, pane_id);
        }
        let Some(pane) = self.pane_info(ws_idx, pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };

        encode_success(id, ResponseResult::PaneInfo { pane })
    }

    pub(super) fn handle_pane_flag(
        &mut self,
        id: String,
        target: String,
        flag: Option<(Option<String>, Option<u64>)>,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&target) else {
            return pane_not_found(id, &target);
        };
        let Some(terminal_id) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .cloned()
        else {
            return pane_not_found(id, &target);
        };
        let Some(terminal) = self.state.terminals.get_mut(&terminal_id) else {
            return pane_not_found(id, &target);
        };
        let changed = match flag {
            Some((note, due_at)) => match terminal.set_flag(note, due_at) {
                Ok(changed) => changed,
                Err(message) => return encode_error(id, "invalid_params", message),
            },
            None => terminal.clear_flag(),
        };
        if changed {
            self.sync_flag_deadline();
            self.state.mark_session_dirty();
            self.emit_pane_kept_presentation_changed(ws_idx, pane_id);
        }
        let Some(pane) = self.pane_info(ws_idx, pane_id) else {
            return pane_not_found(id, &target);
        };
        encode_success(id, ResponseResult::PaneInfo { pane })
    }

    pub(crate) fn handle_pane_picture(
        &self,
        id: String,
        params: crate::api::schema::PanePictureParams,
        respond_to: std::sync::mpsc::Sender<String>,
    ) {
        let resolved = match self.resolve_pane_command_target(&id, &params.pane_id) {
            Ok(resolved) => resolved,
            Err(response) => {
                let _ = respond_to.send(response);
                return;
            }
        };
        let Some((pane, _)) = self.lookup_runtime(resolved.ws_idx, resolved.pane_id) else {
            let _ = respond_to.send(pane_not_found(id, &params.pane_id));
            return;
        };
        super::pictures::fetch(
            pane.picture_terminal(),
            self.state.is_private(resolved.ws_idx),
            id,
            params,
            respond_to,
        );
    }

    pub(super) fn handle_pane_read(&mut self, id: String, params: PaneReadParams) -> String {
        let resolved = match self.resolve_pane_command_target(&id, &params.pane_id) {
            Ok(resolved) => resolved,
            Err(response) => return response,
        };
        let ws_idx = resolved.ws_idx;
        let pane_id = resolved.pane_id;
        let Some(public_pane_id) = self.public_pane_id(ws_idx, pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some((pane, workspace_id)) = self.lookup_runtime(ws_idx, pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        // The alternate-screen fact and the window come from one content
        // state, so a client may trust the reply's own fact for its text.
        let (alternate_screen, revision, window) = pane.read_content_stable(|| {
            (
                pane.alternate_screen_active(),
                pane.content_seq(),
                super::pane_read_window(
                    pane,
                    params.source,
                    params.format,
                    params.lines,
                    params.offset_from_bottom,
                    params.span,
                    true,
                ),
            )
        });
        let super::PaneReadWindow {
            text,
            at_live_end,
            truncated,
            effective_offset,
            has_more,
            pictures,
        } = match window {
            Ok(window) => window,
            Err(message) => return encode_error(id, "invalid_request", message),
        };
        let cols = pane.current_size().1;
        let pictures = pictures.and_then(crate::pane::PictureReadSamples::finish);
        let continuity = if super::read_continuity::honored_for(params.format, params.source) {
            super::read_continuity::apply(text, params.continuity, params.continue_from.as_deref())
        } else {
            super::read_continuity::ContinuityReply {
                elided_text: String::new(),
                text,
                continuity: None,
                continued: None,
            }
        };

        let read = PaneReadResult {
            privacy: self.pane_event_privacy(ws_idx),
            pane_id: public_pane_id,
            workspace_id,
            tab_id: self.public_tab_id(ws_idx, resolved.tab_idx).unwrap(),
            cols: Some(cols),
            source: params.source,
            format: params.format,
            text: continuity.text,
            files: None,
            commits: None,
            folders: None,
            prompt_pictures: None,
            issue_base: None,
            revision: 0,
            truncated,
            effective_offset,
            has_more,
            alternate_screen: Some(alternate_screen),
            continuity: continuity.continuity,
            continued: continuity.continued,
            cell_px: pictures.as_ref().map(|pictures| pictures.cell_px),
            pictures: pictures.map(|pictures| pictures.entries),
        };
        if let Some(capture) = &params.named_files_capture {
            let reach = self.capture_pane_reach(ws_idx, pane_id, params.named_files);
            let session = (params.named_files && params.prompt_pictures)
                .then(|| self.written_session(pane_id));
            let table = self.named_file_panes.entry(pane_id).or_default();
            if let Some(session) = session {
                table.update_picture_session(session.as_ref());
            }
            // Only text reads may be rewritten by the headless server.
            // For named ANSI reads the connection can serialize the final
            // reply once, after adding every kind of mark.
            if params.named_files && params.format == crate::api::schema::ReadFormat::Ansi {
                capture.record(
                    at_live_end,
                    revision,
                    reach,
                    table,
                    Some((read, continuity.elided_text)),
                );
                return encode_success(id, ResponseResult::Ok {});
            }
            capture.record(at_live_end, revision, reach, table, None);
        }
        encode_success(id, ResponseResult::PaneRead { read })
    }

    pub(super) fn handle_pane_files_lookup(
        &mut self,
        id: String,
        pane: &str,
        capture: &crate::api::named_files::PaneFilesCapture,
    ) -> String {
        let target = match self.resolve_pane_command_target(&id, pane) {
            Ok(target) => target,
            Err(response) => return response,
        };
        let reach = self.capture_pane_reach(target.ws_idx, target.pane_id, true);
        let written = self.capture_written_family(target.pane_id, &reach.family);
        let table = self.named_file_panes.entry(target.pane_id).or_default();
        capture.record(reach, table, written);
        encode_success(id, ResponseResult::Ok {})
    }

    pub(crate) fn lookup_named_file(
        &self,
        pane: &str,
        file: &str,
    ) -> (Option<bool>, Option<crate::api::named_files::FileLookup>) {
        let Some(target) = self.unique_terminal_target(pane) else {
            return (None, None);
        };
        let table = self.named_file_panes.get(&target.pane_id);
        (
            Some(self.state.is_private(target.ws_idx)),
            table
                .and_then(|table| table.lookup_for_open(file))
                .map(|file| {
                    file.with_reach(self.capture_pane_reach(target.ws_idx, target.pane_id, true))
                }),
        )
    }

    pub(super) fn handle_pane_changes_lookup(
        &mut self,
        id: String,
        pane: &str,
        capture: &crate::api::named_files::PaneChangesCapture,
    ) -> String {
        let target = match self.resolve_pane_command_target(&id, pane) {
            Ok(target) => target,
            Err(response) => return response,
        };
        let reach = self.capture_pane_reach(target.ws_idx, target.pane_id, true);
        let written = self.capture_written_family(target.pane_id, &reach.family);
        let table = self.named_file_panes.entry(target.pane_id).or_default();
        capture.record(reach, table, written);
        encode_success(id, ResponseResult::Ok {})
    }

    fn written_session(
        &self,
        pane: crate::layout::PaneId,
    ) -> Option<crate::api::named_files::WrittenSession> {
        if !cfg!(unix) {
            return None;
        }
        let terminal = self.state.terminal_for_pane(pane)?;
        let session = crate::app::creation::terminal_agent_session_info(terminal)?;
        crate::api::named_files::WrittenSession::new(session)
    }

    pub(super) fn refresh_written_session(&self, pane: crate::layout::PaneId) {
        if let Some(table) = self.named_file_panes.get(&pane) {
            table.update_written_session(self.written_session(pane));
        }
    }

    fn capture_written_family(
        &mut self,
        pane: crate::layout::PaneId,
        family: &[crate::api::named_files::FamilyPane],
    ) -> crate::api::named_files::WrittenFamily {
        let mut members = Vec::new();
        for pane in std::iter::once(pane).chain(family.iter().map(|member| member.id)) {
            let session = self.written_session(pane);
            let table = if session.is_some() {
                Some(self.named_file_panes.entry(pane).or_default().clone())
            } else {
                self.named_file_panes.get(&pane).cloned()
            };
            if let Some(table) = table {
                members.push((table, session));
            }
        }
        crate::api::named_files::WrittenFamily::new(
            members
                .iter()
                .map(|(table, session)| (table, session.clone())),
        )
    }

    fn capture_pane_reach(
        &self,
        workspace: usize,
        pane: crate::layout::PaneId,
        include_family: bool,
    ) -> crate::api::named_files::PaneReach {
        let terminal = self.state.workspaces[workspace].terminal_id(pane);
        let cwd = terminal
            .and_then(|id| self.state.terminals.get(id))
            .map(|terminal| terminal.cwd.clone());
        let probe = terminal
            .and_then(|id| self.terminal_runtimes.get(id))
            .map(|runtime| runtime.folder_probe());
        crate::api::named_files::PaneReach::new(
            probe,
            cwd,
            if include_family {
                self.capture_work_family(workspace, pane)
            } else {
                Vec::new()
            },
        )
    }

    fn capture_work_family(
        &self,
        workspace: usize,
        target: crate::layout::PaneId,
    ) -> Vec<crate::api::named_files::FamilyPane> {
        use crate::api::named_files::FamilyPane;
        use crate::api::schema::WorkPane;
        use std::collections::HashMap;

        let Some(root) = self.public_pane_id(workspace, target) else {
            return Vec::new();
        };
        let open = self.visible_workspaces().flat_map(|(at, ws)| {
            ws.tabs.iter().flat_map(move |tab| {
                tab.panes
                    .iter()
                    .map(move |(&id, pane)| (at, id, &pane.attached_terminal_id))
            })
        });
        let mut children = HashMap::<_, Vec<_>>::new();
        for (at, id, terminal_id) in open.take(256) {
            if id == target {
                continue;
            }
            let Some(terminal) = self.state.terminals.get(terminal_id) else {
                continue;
            };
            let Some(parent) = terminal
                .started_by
                .as_ref()
                .and_then(crate::app::started_by::live_starter)
            else {
                continue;
            };
            if let Some(public) = self.public_pane_id(at, id) {
                children
                    .entry(parent)
                    .or_default()
                    .push((id, public, terminal_id, terminal));
            }
        }
        let mut pending = vec![root];
        let mut family = Vec::new();
        while let Some(parent) = pending.pop() {
            for (id, public, terminal_id, terminal) in
                children.remove(parent.as_str()).into_iter().flatten()
            {
                pending.push(public.clone());
                family.push(FamilyPane {
                    id,
                    pane: WorkPane {
                        id: public,
                        label: terminal.manual_label.clone(),
                    },
                    probe: self
                        .terminal_runtimes
                        .get(terminal_id)
                        .map(|runtime| runtime.folder_probe()),
                    cwd: terminal.cwd.clone(),
                    live: Default::default(),
                    order: id.raw(),
                });
            }
        }
        family.sort_unstable_by_key(|pane| std::cmp::Reverse(pane.order));
        family
    }

    /// Herdr's own integrations report the agent running in the pane, and
    /// every process that agent starts inherits the pane id. An agent started
    /// from inside it in another terminal (a detached multiplexer session,
    /// say) would report its own session into this pane and unseat the real
    /// one, so a built-in report from a process outside the pane is refused.
    /// A sender that cannot be placed is let through, as before.
    fn refuse_integration_report_from_outside_pane(
        &self,
        id: &str,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        source: &str,
        peer: Option<&crate::api::RequestPeer>,
    ) -> Option<String> {
        if !source.starts_with(BUILTIN_INTEGRATION_SOURCE_PREFIX) {
            return None;
        }
        let peer = peer?;
        let (runtime, _workspace_id) = self.lookup_runtime(ws_idx, pane_id)?;
        let shell_pid = runtime.child_pid()?;
        let pane_tty = crate::platform::process_tty(shell_pid).flatten();
        match peer.in_pane(shell_pid, pane_tty) {
            crate::api::PeerInPane::Outside => {}
            crate::api::PeerInPane::UnderSharedDaemon => {
                tracing::info!(
                    source,
                    peer_pid = peer.pid,
                    shell_pid,
                    daemon_pid = peer.placement.shared_daemon,
                    "refused an agent report from under a shared agent daemon"
                );
                return Some(encode_error(
                    id.to_string(),
                    "reporter_shared_daemon",
                    format!(
                        "{source} reports from under a shared agent daemon cannot be placed in a pane"
                    ),
                ));
            }
            crate::api::PeerInPane::Inside | crate::api::PeerInPane::Unknown => return None,
        }
        tracing::info!(
            source,
            peer_pid = peer.pid,
            shell_pid,
            "refused an agent report from a process outside its pane"
        );
        Some(encode_error(
            id.to_string(),
            "reporter_outside_pane",
            format!("{source} reports must come from a process running in the pane"),
        ))
    }

    pub(super) fn handle_pane_report_agent(
        &mut self,
        id: String,
        params: PaneReportAgentParams,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        if let Some(refusal) = self.refuse_integration_report_from_outside_pane(
            &id,
            ws_idx,
            pane_id,
            &params.source,
            params.peer.as_ref(),
        ) {
            return refusal;
        }
        let Some(agent_label) = normalize_reported_agent_label(&params.agent) else {
            return invalid_agent(id);
        };
        if let Err(message) = validate_optional_resume_argv(params.resume_argv.as_deref()) {
            return encode_error(id, "invalid_resume_argv", message);
        }
        let report_is_newer = self
            .pane_terminal(ws_idx, pane_id)
            .is_some_and(|terminal| terminal.hook_report_is_newer(&params.source, params.seq));
        let session_ref = crate::agent_resume::session_ref_from_report(
            &params.source,
            &agent_label,
            params.agent_session_id,
            params.agent_session_path,
        );
        self.handle_internal_event(crate::events::AppEvent::HookStateReported {
            pane_id,
            session_ref: session_ref.clone(),
            source: params.source.clone(),
            agent_label: agent_label.clone(),
            state: detect_state_from_api(params.state),
            message: params.message,
            seq: params.seq,
            cancelled: params.cancelled,
        });
        let applied =
            report_is_newer && self.session_report_applied(ws_idx, pane_id, session_ref.as_ref());
        self.report_agent_resume(
            id,
            ws_idx,
            pane_id,
            params.source,
            agent_label,
            params.seq.filter(|_| applied),
            applied.then_some(params.resume_argv).flatten(),
        )
    }

    pub(super) fn handle_pane_report_agent_session(
        &mut self,
        id: String,
        params: PaneReportAgentSessionParams,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        if let Some(refusal) = self.refuse_integration_report_from_outside_pane(
            &id,
            ws_idx,
            pane_id,
            &params.source,
            params.peer.as_ref(),
        ) {
            return refusal;
        }
        let Some(agent_label) = normalize_reported_agent_label(&params.agent) else {
            return invalid_agent(id);
        };
        if let Err(message) = validate_optional_resume_argv(params.resume_argv.as_deref()) {
            return encode_error(id, "invalid_resume_argv", message);
        }
        let report_is_newer = self
            .pane_terminal(ws_idx, pane_id)
            .is_some_and(|terminal| terminal.hook_report_is_newer(&params.source, params.seq));
        let session_ref = crate::agent_resume::session_ref_from_report(
            &params.source,
            &agent_label,
            params.agent_session_id,
            params.agent_session_path,
        );
        self.handle_internal_event(crate::events::AppEvent::AgentSessionReported {
            pane_id,
            session_ref: session_ref.clone(),
            source: params.source.clone(),
            agent_label: agent_label.clone(),
            seq: params.seq,
            session_start_source: crate::agent_resume::normalize_session_start_source(
                params.session_start_source,
            ),
        });
        self.refresh_written_session(pane_id);
        let applied =
            report_is_newer && self.session_report_applied(ws_idx, pane_id, session_ref.as_ref());
        self.report_agent_resume(
            id,
            ws_idx,
            pane_id,
            params.source,
            agent_label,
            params.seq.filter(|_| applied),
            applied.then_some(params.resume_argv).flatten(),
        )
    }

    /// A resume command belongs to the session it was reported with, so it is
    /// kept only when Herdr accepted that session.
    fn session_report_applied(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        session_ref: Option<&crate::agent_resume::AgentSessionRef>,
    ) -> bool {
        session_ref.is_none_or(|session_ref| {
            self.pane_terminal(ws_idx, pane_id)
                .is_some_and(|terminal| terminal.session_ref_is_current(session_ref))
        })
    }

    fn pane_terminal(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) -> Option<&crate::terminal::TerminalState> {
        let pane = self.state.workspaces.get(ws_idx)?.pane_state(pane_id)?;
        self.state.terminals.get(&pane.attached_terminal_id)
    }

    fn report_agent_resume(
        &mut self,
        id: String,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        source: String,
        agent_label: String,
        seq: Option<u64>,
        resume_argv: Option<Vec<String>>,
    ) -> String {
        let Some(argv) = resume_argv else {
            return encode_success(id, ResponseResult::Ok {});
        };
        let can_record = self
            .pane_terminal(ws_idx, pane_id)
            .is_some_and(|terminal| terminal.can_record_reported_resume(&source, &agent_label));
        if !can_record {
            return encode_error(
                id,
                "resume_not_accepted",
                "resume_argv requires the reporter to hold the pane; report its state with pane.report_agent first",
            );
        }
        self.handle_internal_event(crate::events::AppEvent::AgentResumeReported {
            pane_id,
            source,
            agent_label,
            seq,
            argv,
        });
        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_pane_report_metadata(
        &mut self,
        id: String,
        params: PaneReportMetadataParams,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let agent_label = match params.agent.as_deref() {
            Some(agent) => match normalize_reported_agent_label(agent) {
                Some(agent_label) => Some(agent_label),
                None => return invalid_agent(id),
            },
            None => None,
        };
        let source = match normalize_metadata_source(params.source) {
            Ok(source) => source,
            Err(message) => return encode_error(id, "invalid_metadata_source", message),
        };
        let raw_title_set = params.title.is_some();
        let raw_display_agent_set = params.display_agent.is_some();
        let raw_state_labels_set = !params.state_labels.is_empty();
        let tokens = if params.tokens.is_empty() {
            None
        } else {
            match normalize_metadata_tokens(params.tokens) {
                Ok(tokens) => Some(tokens),
                Err(message) => return encode_error(id, "invalid_metadata_token", message),
            }
        };
        let ttl = match normalize_metadata_ttl(params.ttl_ms) {
            Ok(ttl) => ttl,
            Err(message) => return encode_error(id, "invalid_metadata_ttl", message),
        };
        let title = normalize_presentation_text(params.title);
        let display_agent = normalize_presentation_text(params.display_agent);
        let applies_to_source = match params.applies_to_source {
            Some(applies_to_source) => match normalize_metadata_source(applies_to_source) {
                Ok(applies_to_source) => Some(applies_to_source),
                Err(message) => return encode_error(id, "invalid_metadata_source", message),
            },
            None => None,
        };
        let state_labels = match normalize_state_labels(params.state_labels) {
            Ok(labels) => labels,
            Err(status) => {
                return encode_error(
                    id,
                    "invalid_state_label",
                    format!("unknown state label: {status}"),
                );
            }
        };
        if raw_title_set && params.clear_title
            || raw_display_agent_set && params.clear_display_agent
            || raw_state_labels_set && params.clear_state_labels
        {
            return encode_error(
                id,
                "invalid_metadata_request",
                "cannot set and clear the same metadata field",
            );
        }
        if title.is_none()
            && display_agent.is_none()
            && state_labels.is_empty()
            && tokens.is_none()
            && !params.clear_title
            && !params.clear_display_agent
            && !params.clear_state_labels
        {
            return encode_error(
                id,
                "invalid_metadata_request",
                "missing metadata field to set or clear",
            );
        }
        let presentation_requested = title.is_some()
            || display_agent.is_some()
            || !state_labels.is_empty()
            || params.clear_title
            || params.clear_display_agent
            || params.clear_state_labels;
        let Some(terminal_id) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|workspace| workspace.pane_state(pane_id))
            .map(|pane| pane.attached_terminal_id.clone())
        else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(terminal) = self.state.terminals.get_mut(&terminal_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        if terminal.metadata_report_blocked_by_process_exit(
            &source,
            agent_label.as_deref(),
            applies_to_source.as_deref(),
        ) {
            return encode_success(id, ResponseResult::Ok {});
        }
        if !terminal.metadata_report_sequence_is_fresh(&source, params.seq) {
            return encode_success(id, ResponseResult::Ok {});
        }
        let metadata_agent = crate::terminal::TerminalState::metadata_report_agent(
            &source,
            agent_label.as_deref(),
            applies_to_source.as_deref(),
        );
        if let Some(tokens) = tokens.as_ref() {
            if terminal.metadata_tokens.key_count_after_patch(tokens)
                > MAX_METADATA_TOKEN_KEYS_PER_RESOURCE
            {
                return encode_error(
                    id,
                    "metadata_token_limit",
                    format!(
                        "pane metadata may contain at most {MAX_METADATA_TOKEN_KEYS_PER_RESOURCE} tokens"
                    ),
                );
            }
        }
        match terminal.accept_metadata_report(&source, params.seq, tokens.is_some(), metadata_agent)
        {
            Ok(true) => {}
            Ok(false) => return encode_success(id, ResponseResult::Ok {}),
            Err(()) => {
                return encode_error(
                    id,
                    "metadata_sequence_source_limit",
                    format!(
                        "pane metadata may track at most {} sequenced sources",
                        crate::metadata_tokens::MAX_SEQUENCE_SOURCES
                    ),
                );
            }
        }
        let token_changed = tokens.is_some_and(|tokens| {
            let changed = terminal
                .metadata_tokens
                .patch(tokens, ttl, std::time::Instant::now());
            if changed {
                terminal.revision = terminal.revision.saturating_add(1);
            }
            changed
        });

        if presentation_requested {
            self.handle_internal_event(crate::events::AppEvent::HookMetadataReported {
                pane_id,
                source,
                agent_label,
                applies_to_source,
                title,
                display_agent,
                state_labels,
                clear_title: params.clear_title,
                clear_display_agent: params.clear_display_agent,
                clear_state_labels: params.clear_state_labels,
                seq: None,
                ttl,
            });
        }
        if token_changed {
            self.sync_agent_metadata_deadline();
            self.emit_pane_updated(ws_idx, pane_id);
        }

        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_pane_clear_agent_authority(
        &mut self,
        id: String,
        params: PaneClearAgentAuthorityParams,
    ) -> String {
        let Some((_ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        self.handle_internal_event(crate::events::AppEvent::HookAuthorityCleared {
            pane_id,
            source: params.source,
            seq: params.seq,
        });

        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_pane_release_agent(
        &mut self,
        id: String,
        params: PaneReleaseAgentParams,
    ) -> String {
        let Some((_ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(agent_label) = normalize_reported_agent_label(&params.agent) else {
            return invalid_agent(id);
        };
        self.handle_internal_event(crate::events::AppEvent::HookAgentReleased {
            pane_id,
            source: params.source,
            known_agent: crate::detect::parse_agent_label(&agent_label),
            agent_label,
            seq: params.seq,
        });

        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_pane_send_text(
        &mut self,
        id: String,
        params: PaneSendTextParams,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        if let Err(err) = runtime
            .try_send_bytes_with_activity(Bytes::from(params.text), !params.preserve_activity)
        {
            return encode_error(id, "pane_send_failed", err.to_string());
        }

        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_pane_send_input(
        &mut self,
        id: String,
        params: PaneSendInputParams,
    ) -> String {
        if let Some(send_id) = params.send_id.as_deref() {
            // A re-issued send the server already applied: acknowledge the
            // affirmation without writing again — even if the pane has since
            // closed, "applied" is the truthful answer.
            if self.applied_send_ids.contains(send_id)
                || !self.public_request && self.applied_private_send_ids.contains(send_id)
            {
                return encode_success(id, ResponseResult::Ok {});
            }
        }
        let resolved = match self.resolve_pane_command_target(&id, &params.pane_id) {
            Ok(resolved) => resolved,
            Err(response) => return response,
        };
        let ws_idx = resolved.ws_idx;
        let pane_id = resolved.pane_id;
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let encoded_keys = match encode_api_keys(runtime, &params.keys) {
            Ok(keys) => keys,
            Err(key) => return encode_error(id, "invalid_key", format!("unsupported key {key}")),
        };
        if params.text.is_empty() {
            if let Err(err) = runtime.validate_input_submission(&encoded_keys.concat()) {
                return encode_error(id, "pane_send_failed", err.to_string());
            }
            for bytes in encoded_keys {
                if let Err(err) = runtime
                    .try_send_bytes_with_activity(Bytes::from(bytes), !params.preserve_activity)
                {
                    return encode_error(id, "pane_send_failed", err.to_string());
                }
            }
        } else {
            let chunks = split_image_path_chunks(&params.text)
                .into_iter()
                .map(|chunk| (encode_api_text(runtime, chunk.text), chunk.is_image_paths));
            let segments = send_input_segments(chunks, encoded_keys);
            if let Err(err) = write_send_input_segments(runtime, segments, params.preserve_activity)
            {
                return encode_error(id, "pane_send_failed", err);
            }
        }

        if let Some(send_id) = params.send_id {
            if self.state.is_private(ws_idx) {
                self.applied_private_send_ids.record(send_id);
            } else {
                self.applied_send_ids.record(send_id);
            }
        }

        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_pane_send_mouse(
        &mut self,
        id: String,
        params: PaneSendMouseParams,
    ) -> String {
        use crate::api::schema::PaneMouseAction;

        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let (rows, cols) = runtime.current_size();
        let row = params.row.min(u32::from(rows.saturating_sub(1))) as u16;
        let col = params.col.min(u32::from(cols.saturating_sub(1))) as u16;
        let scroll_repeats = usize::from(params.lines.unwrap_or(1).max(1));
        let route_scroll = |kind| {
            let (routing, bytes) =
                runtime.route_mouse_wheel(kind, col, row, crossterm::event::KeyModifiers::empty());
            (pane_mouse_routing(routing), bytes, scroll_repeats)
        };
        let (routing, bytes, repeats) = match params.action {
            PaneMouseAction::Click => {
                let bytes = runtime.encode_mouse_click(col, row);
                if bytes.is_some() {
                    runtime.scroll_reset();
                }
                (PaneMouseRouting::MouseReport, bytes, 1)
            }
            PaneMouseAction::ScrollUp => route_scroll(crossterm::event::MouseEventKind::ScrollUp),
            PaneMouseAction::ScrollDown => {
                route_scroll(crossterm::event::MouseEventKind::ScrollDown)
            }
        };
        let Some(bytes) = bytes else {
            return encode_success(
                id,
                ResponseResult::PaneSendMouse {
                    delivered: false,
                    routing,
                },
            );
        };

        if let Err(err) = runtime.try_send_bytes(Bytes::from(bytes.repeat(repeats))) {
            return encode_error(id, "pane_send_failed", err.to_string());
        }
        encode_success(
            id,
            ResponseResult::PaneSendMouse {
                delivered: true,
                routing,
            },
        )
    }

    pub(super) fn handle_pane_close(&mut self, id: String, params: PaneCloseParams) -> String {
        match self.close_pane(id.clone(), &params) {
            Ok(()) => encode_success(id, ResponseResult::Ok {}),
            Err(response) => response,
        }
    }

    /// Close a pane; `Err` carries the encoded error response.
    pub(super) fn close_pane(
        &mut self,
        id: String,
        params: &PaneCloseParams,
    ) -> Result<(), String> {
        self.close_pane_with_age(id, params, None)
    }

    pub(crate) fn close_pane_with_age(
        &mut self,
        id: String,
        params: &PaneCloseParams,
        age_secs: Option<u64>,
    ) -> Result<(), String> {
        self.close_pane_with_details(id, params, age_secs, None)
    }

    pub(crate) fn close_pane_with_auto_close(
        &mut self,
        id: String,
        params: &PaneCloseParams,
        auto_close: Option<(
            u64,
            crate::persist::logbook::CloseDebrief,
            Option<crate::persist::logbook::CloseSession>,
        )>,
    ) -> Result<(), String> {
        self.close_pane_with_details(
            id,
            params,
            auto_close.as_ref().map(|details| details.0),
            auto_close,
        )
    }

    fn close_pane_with_details(
        &mut self,
        id: String,
        params: &PaneCloseParams,
        age_secs: Option<u64>,
        auto_close: Option<(
            u64,
            crate::persist::logbook::CloseDebrief,
            Option<crate::persist::logbook::CloseSession>,
        )>,
    ) -> Result<(), String> {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return Err(pane_not_found(id, &params.pane_id));
        };
        let Some(public_pane_id) = self.public_pane_id(ws_idx, pane_id) else {
            return Err(pane_not_found(id, &params.pane_id));
        };
        let workspace_id = self.public_workspace_id(ws_idx);
        let layout_update_target = self.layout_update_target_after_pane_removal(ws_idx, pane_id);
        let privacy = self.pane_event_privacy(ws_idx);
        if self.state.close_pane_would_close_workspace(ws_idx, pane_id) {
            self.require_restored_group_close_ready(
                &id,
                &self.state.workspace_close_indices(ws_idx),
            )?;
            if self.state.confirm_implicit_worktree_group_close(ws_idx) {
                return Err(encode_error(
                    id,
                    "confirmation_required",
                    "closing this pane would close a worktree group",
                ));
            }
        }
        let by = params.by.unwrap_or(crate::api::schema::PaneCloseBy::Api);
        let workspace_snapshot = if age_secs.is_some() {
            let label =
                self.state.workspaces[ws_idx].display_name_from_terminals(&self.state.terminals);
            self.dual_workspace_info_with_label(
                ws_idx,
                crate::pane::AgentStatusProjection::Reported,
                label,
            )
        } else {
            self.dual_workspace_info(ws_idx)
        };
        let terminal_id = self.state.terminal_id_for_pane(ws_idx, pane_id);
        if !self.state.close_pane_would_close_workspace(ws_idx, pane_id) {
            self.state.record_logbook_close_with_age(
                ws_idx,
                pane_id,
                Some(by),
                params.reason.clone(),
                age_secs,
            );
            self.state.retire_starter(ws_idx, pane_id);
        }
        self.remember_password_request_panes();
        let should_close_workspace = {
            let Some(ws) = self.state.workspaces.get_mut(ws_idx) else {
                return Err(pane_not_found(id, &params.pane_id));
            };
            ws.close_pane(pane_id)
        };
        self.state.retire_pane_records([pane_id]);
        if should_close_workspace {
            self.state.selected = ws_idx;
            self.state.close_selected_workspace_with_age(
                Some(by),
                Some((pane_id, params.reason.clone(), age_secs)),
            );
            self.record_auto_close_pane_closed(
                &public_pane_id,
                privacy.private,
                by,
                params.reason.as_deref(),
                age_secs,
            );
            self.annotate_auto_close(&public_pane_id, auto_close);
            if age_secs.is_some() {
                self.shutdown_auto_closed_runtimes();
            } else {
                self.shutdown_detached_terminal_runtimes();
            }
            self.schedule_session_save();
            self.emit_event(EventEnvelope {
                event: EventKind::PaneClosed,
                data: EventData::PaneClosed {
                    privacy: privacy.clone(),
                    pane_id: public_pane_id,
                    workspace_id: workspace_id.clone(),
                },
            });
            self.emit_workspace_closed(workspace_id, workspace_snapshot);
        } else {
            self.annotate_auto_close(&public_pane_id, auto_close);
            self.state.remove_unattached_terminal_ids(terminal_id);
            self.record_auto_close_pane_closed(
                &public_pane_id,
                privacy.private,
                by,
                params.reason.as_deref(),
                age_secs,
            );
            if age_secs.is_some() {
                self.shutdown_auto_closed_runtimes();
            } else {
                self.shutdown_detached_terminal_runtimes();
            }
            self.schedule_session_save();
            self.emit_event(EventEnvelope {
                event: EventKind::PaneClosed,
                data: EventData::PaneClosed {
                    privacy: Default::default(),
                    pane_id: public_pane_id,
                    workspace_id,
                },
            });
            if let Some((ws_idx, tab_idx)) = layout_update_target {
                self.emit_layout_updated_event(ws_idx, tab_idx);
            }
        }

        Ok(())
    }

    pub(super) fn handle_pane_send_keys(
        &mut self,
        id: String,
        params: PaneSendKeysParams,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let encoded_keys = match encode_api_keys(runtime, &params.keys) {
            Ok(encoded_keys) => encoded_keys,
            Err(key) => return encode_error(id, "invalid_key", format!("unsupported key {key}")),
        };
        for bytes in encoded_keys.into_iter().filter(|bytes| !bytes.is_empty()) {
            if let Err(err) = runtime.try_send_bytes(Bytes::from(bytes)) {
                return encode_error(id, "pane_send_failed", err.to_string());
            }
        }

        encode_success(id, ResponseResult::Ok {})
    }
}

fn normalize_presentation_text(value: Option<String>) -> Option<String> {
    let trimmed = value?.trim().to_string();
    let normalized: String = trimmed
        .chars()
        .filter(|ch| !ch.is_control())
        .take(80)
        .collect();
    (!normalized.trim().is_empty()).then(|| normalized.trim().to_string())
}

fn normalize_state_labels(
    labels: std::collections::HashMap<String, String>,
) -> Result<std::collections::HashMap<String, String>, String> {
    labels
        .into_iter()
        .map(|(status, label)| {
            let status = status.trim().to_ascii_lowercase();
            if !matches!(
                status.as_str(),
                "idle" | "working" | "blocked" | "done" | "unknown"
            ) {
                return Err(status);
            }
            Ok(normalize_presentation_text(Some(label)).map(|label| (status, label)))
        })
        .filter_map(Result::transpose)
        .collect()
}

/// Report sources in this namespace belong to herdr's built-in integrations.
const BUILTIN_INTEGRATION_SOURCE_PREFIX: &str = "herdr:";

fn pane_not_found(id: String, pane_id: &str) -> String {
    encode_error(id, "pane_not_found", format!("pane {pane_id} not found"))
}

fn pane_mouse_routing(routing: crate::pane::WheelRouting) -> PaneMouseRouting {
    match routing {
        crate::pane::WheelRouting::HostScroll => PaneMouseRouting::HostScroll,
        crate::pane::WheelRouting::MouseReport => PaneMouseRouting::MouseReport,
        crate::pane::WheelRouting::AlternateScroll => PaneMouseRouting::AlternateScroll,
    }
}

impl App {
    fn resolve_pane_command_target(
        &self,
        request_id: &str,
        target: &str,
    ) -> Result<TerminalTarget, String> {
        match self.resolve_terminal_target(target) {
            Ok(resolved) => Ok(resolved),
            Err(TerminalTargetError::NotFound { .. }) if target.starts_with("term_") => {
                let mut message = format!(
                    "Terminal ID {target} is not live. The pane may have restarted with a new terminal ID."
                );
                use crate::persist::logbook::TerminalPaneLookup;
                let history = self
                    .logbook_writer
                    .as_ref()
                    .map(|writer| writer.pane_for_terminal(target))
                    .unwrap_or(if self.policy.persist_session {
                        TerminalPaneLookup::Unavailable
                    } else {
                        TerminalPaneLookup::Missing
                    });
                match history {
                    TerminalPaneLookup::Found(pane_id) => {
                        let pane_ref = self
                            .server_reach
                            .as_ref()
                            .and_then(|reach| reach.pane_ref(&pane_id))
                            .unwrap_or(pane_id);
                        message.push_str(&format!(" Pane history last recorded it in {pane_ref}."));
                    }
                    TerminalPaneLookup::Loading => {
                        message.push_str(" Pane history is still loading.");
                    }
                    TerminalPaneLookup::Unavailable => {
                        message.push_str(" Pane history is unavailable.");
                    }
                    TerminalPaneLookup::Missing => {}
                }
                message.push_str(
                    " Run `herdr pane list` on the same server and session for the current pane_ref, pane_id, and terminal_id. Use the pane_ref (or pane_id) to target the pane. With --table or --brief, pass --fields pane_ref,pane_id,terminal_id.",
                );
                Err(encode_error(
                    request_id.to_string(),
                    "pane_not_found",
                    message,
                ))
            }
            Err(TerminalTargetError::NotFound { .. }) => {
                Err(pane_not_found(request_id.to_string(), target))
            }
            Err(err @ TerminalTargetError::Ambiguous { .. }) => Err(encode_error_body(
                request_id.to_string(),
                self.agent_target_error_body(err),
            )),
        }
    }

    fn resolve_optional_pane(&self, pane_id: Option<&str>) -> Option<(usize, PaneId)> {
        match pane_id {
            Some(pane_id) => self.parse_pane_id(pane_id),
            None => {
                let ws_idx = self.request_active_workspace()?;
                let pane_id = self.state.workspaces.get(ws_idx)?.focused_pane_id()?;
                Some((ws_idx, pane_id))
            }
        }
    }

    fn resolve_swap_source(&self, pane_id: Option<&str>) -> Option<(usize, PaneId)> {
        self.resolve_optional_pane(pane_id)
    }

    fn directional_pane_target(
        &self,
        ws_idx: usize,
        tab_idx: usize,
        source_pane_id: PaneId,
        direction: PaneDirection,
    ) -> Option<PaneId> {
        let tab = self.state.workspaces.get(ws_idx)?.tabs.get(tab_idx)?;
        let panes = tab.layout.panes(self.state.view.terminal_area);
        let source = panes.iter().find(|pane| pane.id == source_pane_id)?;
        find_in_direction(source, direction.into(), &panes)
    }

    pub(super) fn pane_layout_snapshot(
        &self,
        ws_idx: usize,
        tab_idx: usize,
    ) -> Option<PaneLayoutSnapshot> {
        let ws = self.state.workspaces.get(ws_idx)?;
        let tab = ws.tabs.get(tab_idx)?;
        let area = self.state.view.terminal_area;
        let focused_pane_id = self.public_pane_id(ws_idx, tab.layout.focused())?;
        let panes = crate::ui::apply_pane_chrome(
            tab.layout.panes(area),
            self.state.pane_borders,
            self.state.pane_gaps,
            self.state.pane_outer_borders,
        )
        .into_iter()
        .filter_map(|pane| {
            Some(PaneLayoutPane {
                privacy: self.pane_event_privacy(ws_idx),
                pane_id: self.public_pane_id(ws_idx, pane.id)?,
                focused: pane.is_focused,
                rect: pane.rect.into(),
            })
        })
        .collect();
        let splits = tab
            .layout
            .splits(area)
            .into_iter()
            .enumerate()
            .map(|(idx, split)| PaneLayoutSplit {
                id: split_path_id(idx, &split.path),
                direction: match split.direction {
                    ratatui::layout::Direction::Horizontal => {
                        crate::api::schema::SplitDirection::Right
                    }
                    ratatui::layout::Direction::Vertical => {
                        crate::api::schema::SplitDirection::Down
                    }
                },
                ratio: split.ratio,
                rect: split.area.into(),
            })
            .collect();

        Some(PaneLayoutSnapshot {
            privacy: self.pane_event_privacy(ws_idx),
            workspace_id: self.public_workspace_id(ws_idx),
            tab_id: self.public_tab_id(ws_idx, tab_idx)?,
            zoomed: tab.zoomed,
            area: area.into(),
            focused_pane_id,
            panes,
            splits,
        })
    }

    pub(crate) fn emit_layout_updated_event(&mut self, ws_idx: usize, tab_idx: usize) {
        if let Some(layout) = self.pane_layout_snapshot(ws_idx, tab_idx) {
            self.emit_layout_updated_snapshot(layout);
        }
    }

    pub(super) fn emit_layout_updated_snapshot(&mut self, layout: PaneLayoutSnapshot) {
        self.emit_event(EventEnvelope {
            event: EventKind::LayoutUpdated,
            data: EventData::LayoutUpdated { layout },
        });
    }

    pub(crate) fn layout_update_target_after_pane_removal(
        &self,
        ws_idx: usize,
        pane_id: PaneId,
    ) -> Option<(usize, usize)> {
        let tab_idx = self
            .state
            .workspaces
            .get(ws_idx)?
            .find_tab_index_for_pane(pane_id)?;
        let pane_count = self
            .state
            .workspaces
            .get(ws_idx)?
            .tabs
            .get(tab_idx)?
            .layout
            .pane_count();
        (pane_count > 1).then_some((ws_idx, tab_idx))
    }
}

impl From<PaneDirection> for NavDirection {
    fn from(direction: PaneDirection) -> Self {
        match direction {
            PaneDirection::Left => NavDirection::Left,
            PaneDirection::Right => NavDirection::Right,
            PaneDirection::Up => NavDirection::Up,
            PaneDirection::Down => NavDirection::Down,
        }
    }
}

enum ResolvedPaneMoveDestination {
    ExistingTab {
        tab_id: String,
        target_pane_id: PaneId,
        split: crate::api::schema::SplitDirection,
        ratio: f32,
        cross_workspace: bool,
    },
    NewTab {
        workspace_id: String,
        label: Option<String>,
    },
    NewWorkspace {
        label: Option<String>,
        tab_label: Option<String>,
    },
}

struct PaneMoveRecoveryContext {
    source_ws_idx: usize,
    previous_workspace_id: String,
    previous_workspace_label: Option<String>,
    previous_tab_label: Option<String>,
    previous_worktree_space: Option<crate::workspace::WorktreeSpaceMembership>,
    identity_cwd: std::path::PathBuf,
}

fn encode_unchanged_pane_move(
    id: String,
    reason: PaneMoveReason,
    previous_pane_id: String,
    previous_workspace_id: String,
    previous_tab_id: String,
    pane: PaneInfo,
    source_layout: Option<PaneLayoutSnapshot>,
    target_layout: PaneLayoutSnapshot,
) -> String {
    let focused_pane_id = target_layout.focused_pane_id.clone();
    encode_success(
        id,
        ResponseResult::PaneMove {
            move_result: PaneMoveResult {
                changed: false,
                reason: Some(reason),
                previous_pane_id,
                previous_workspace_id,
                previous_tab_id,
                pane: Box::new(pane),
                source_layout: source_layout.map(Box::new),
                target_layout: Box::new(target_layout),
                created_workspace: None,
                created_tab: None,
                closed_workspace_id: None,
                closed_tab_id: None,
                focused_pane_id,
            },
        },
    )
}

fn split_direction_to_layout(
    direction: crate::api::schema::SplitDirection,
) -> ratatui::layout::Direction {
    match direction {
        crate::api::schema::SplitDirection::Right => ratatui::layout::Direction::Horizontal,
        crate::api::schema::SplitDirection::Down => ratatui::layout::Direction::Vertical,
    }
}

impl From<ratatui::layout::Rect> for PaneLayoutRect {
    fn from(rect: ratatui::layout::Rect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }
}

fn split_path_id(idx: usize, path: &[bool]) -> String {
    if path.is_empty() {
        return format!("split_{idx}_root");
    }
    let path = path
        .iter()
        .map(|right| if *right { "1" } else { "0" })
        .collect::<Vec<_>>()
        .join("");
    format!("split_{idx}_{path}")
}

fn invalid_agent(id: String) -> String {
    encode_error(id, "invalid_agent", "agent label must not be empty")
}

fn validate_optional_resume_argv(argv: Option<&[String]>) -> Result<(), String> {
    argv.map_or(Ok(()), crate::agent_resume::validate_resume_argv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::schema::{ErrorResponse, SplitDirection, SuccessResponse},
        config::Config,
        detect::{Agent, AgentState},
        workspace::Workspace,
    };

    fn app_with_test_workspace() -> (App, String) {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![Workspace::test_new("metadata")];
        app.state.ensure_test_terminals();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let public_pane_id = app.public_pane_id(0, pane_id).unwrap();
        (app, public_pane_id)
    }

    #[tokio::test]
    #[ignore = "manual release-profile sample"]
    async fn measure_work_family_capture_with_256_open_panes() {
        let (mut app, public) = app_with_test_workspace();
        let ws = &mut app.state.workspaces[0];
        let root = ws.tabs[0].root_pane;
        for _ in 1..256 {
            ws.test_add_tab(None);
        }
        app.state.ensure_test_terminals();
        let ws = &app.state.workspaces[0];
        for tab in ws.tabs.iter().skip(1) {
            let id = ws.terminal_id(tab.root_pane).unwrap();
            app.state.terminals.get_mut(id).unwrap().started_by =
                Some(crate::api::schema::PaneStartedBy::Pane {
                    pane_id: public.clone(),
                });
        }
        let mut times = Vec::new();
        for _ in 0..1_000 {
            let start = std::time::Instant::now();
            let family = std::hint::black_box(app.capture_work_family(0, root));
            times.push(start.elapsed().as_nanos());
            assert_eq!(family.len(), 255);
        }
        times.sort_unstable();
        eprintln!(
            "MEASURE 256 panes, capture only: p50 {} ns, p95 {} ns",
            times[500], times[950]
        );
    }

    /// codex's shared app-server daemon descends from the pane whose TUI
    /// started it but runs every pane's session hooks (#805): a builtin
    /// report from under it is refused, and the pane keeps its session.
    #[tokio::test]
    async fn a_builtin_session_report_from_under_a_shared_daemon_is_refused() {
        use std::sync::atomic::Ordering;

        let (mut app, pane_id) = app_with_test_workspace();
        let terminal_id = app.state.terminals.keys().next().unwrap().clone();
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b"");
        runtime.child_pid_handle().store(500, Ordering::Relaxed);
        app.terminal_runtimes.insert(terminal_id, runtime);
        let report =
            |session: &str, seq: u64, shared_daemon: Option<u32>| PaneReportAgentSessionParams {
                pane_id: pane_id.clone(),
                source: "herdr:codex".into(),
                agent: "codex".into(),
                seq: Some(seq),
                agent_session_id: Some(session.into()),
                agent_session_path: None,
                resume_argv: None,
                session_start_source: Some("resume".into()),
                peer: Some(crate::api::RequestPeer {
                    pid: 9000,
                    placement: crate::platform::ProcessPlacement {
                        tty: None,
                        ancestry: Some(vec![9000, 8000, 7000, 500, 1]),
                        shared_daemon,
                    },
                }),
            };
        let session_of = |app: &mut App| -> serde_json::Value {
            let request = serde_json::from_value(serde_json::json!({
                "id": "get", "method": "pane.get", "params": {"pane_id": pane_id}
            }))
            .unwrap();
            let response: serde_json::Value =
                serde_json::from_str(&app.handle_api_request(request)).unwrap();
            response["result"]["pane"]["agent_session"]["value"].clone()
        };
        let owner = "01a167f0-50cf-7711-b047-9a9bd2ff73f7";
        let other = "01a169aa-2547-77d1-ba69-4433c4c75339";

        let accepted: serde_json::Value = serde_json::from_str(
            &app.handle_pane_report_agent_session("own".into(), report(owner, 1, None)),
        )
        .unwrap();
        assert_eq!(accepted["result"]["type"], "ok", "{accepted}");
        assert_eq!(session_of(&mut app), owner);

        let refused: serde_json::Value = serde_json::from_str(
            &app.handle_pane_report_agent_session("daemon".into(), report(other, 2, Some(8000))),
        )
        .unwrap();
        assert_eq!(
            refused["error"]["code"], "reporter_shared_daemon",
            "{refused}"
        );
        assert_eq!(session_of(&mut app), owner);
    }

    #[test]
    fn pane_keep_verdict_preserves_the_label_and_its_write_time() {
        let (mut app, pane_id) = app_with_test_workspace();
        let terminal = app.state.terminals.values_mut().next().unwrap();
        terminal.set_manual_label_from_at(
            "beacon relay".into(),
            Some(crate::api::schema::LabelSource::Editor),
            1_700_000_000,
        );
        let request = serde_json::from_value(serde_json::json!({
            "id": "keep", "method": "pane.rename", "params": {
                "pane_id": pane_id, "label": "beacon relay", "source": "editor",
                "kept_through": "2026-10-28T01:02:03.456Z"
            }
        }))
        .unwrap();
        let response: serde_json::Value =
            serde_json::from_str(&app.handle_api_request(request)).unwrap();
        let pane = &response["result"]["pane"];
        assert_eq!(pane["label"], "beacon relay");
        assert_eq!(pane["label_at"], 1_700_000_000u64);
        assert_eq!(pane["label_source"], "editor");
        assert_eq!(pane["name_kept_through"], "2026-10-28T01:02:03.456Z");
        let round_trip: crate::api::schema::PaneInfo =
            serde_json::from_value(pane.clone()).unwrap();
        assert_eq!(serde_json::to_value(round_trip).unwrap(), *pane);
        let snapshot = serde_json::to_value(app.session_snapshot()).unwrap();
        assert_eq!(
            snapshot["panes"][0]["name_kept_through"],
            "2026-10-28T01:02:03.456Z"
        );
        let events = app.event_hub.events_after(0);
        let status = events
            .iter()
            .find(|(_, event)| event.event == crate::api::schema::EventKind::PaneAgentStatusChanged)
            .unwrap();
        let status = serde_json::to_value(&status.1.data).unwrap();
        assert_eq!(status["name_kept_through"], "2026-10-28T01:02:03.456Z");
    }

    #[test]
    fn pane_keep_verdict_is_monotonic_and_cannot_rename_a_stale_label() {
        let (mut app, pane_id) = app_with_test_workspace();
        let before = serde_json::to_value(app.session_snapshot()).unwrap();
        assert_eq!(
            before["panes"][0].get("name_kept_through"),
            Some(&serde_json::Value::Null)
        );
        let terminal = app.state.terminals.values_mut().next().unwrap();
        terminal.set_manual_label_from_at("beacon relay".into(), None, 1_700_000_000);
        for (label, through, expected_error) in [
            ("beacon relay", "2026-10-28T01:02:03.456Z", false),
            ("beacon relay", "2026-10-28T02:02:03.455+01:00", false),
            ("beacon relay", "2026-10-28T02:02:03.456+01:00", false),
            ("stale name", "2026-10-29T01:02:03Z", true),
            ("beacon relay", "not a date", true),
            ("beacon relay", "2026-02-30T00:00:00Z", true),
        ] {
            let request = serde_json::from_value(serde_json::json!({
                "id": "keep", "method": "pane.rename", "params": {
                    "pane_id": pane_id, "label": label, "kept_through": through
                }
            }))
            .unwrap();
            let response: serde_json::Value =
                serde_json::from_str(&app.handle_api_request(request)).unwrap();
            assert_eq!(
                response.get("error").is_some(),
                expected_error,
                "{response}"
            );
            let pane = &serde_json::to_value(app.session_snapshot()).unwrap()["panes"][0];
            assert_eq!(pane["label"], "beacon relay");
            assert_eq!(pane["label_at"], 1_700_000_000u64);
            assert_eq!(pane["name_kept_through"], "2026-10-28T01:02:03.456Z");
        }
        assert_eq!(
            app.event_hub.events_after(0).len(),
            1,
            "only the first keep changes provenance"
        );
        let request = serde_json::from_value(serde_json::json!({
            "id": "rename", "method": "pane.rename", "params": {
                "pane_id": pane_id, "label": "new beacon relay"
            }
        }))
        .unwrap();
        let response: serde_json::Value =
            serde_json::from_str(&app.handle_api_request(request)).unwrap();
        let pane = &response["result"]["pane"];
        assert_eq!(
            pane.get("name_kept_through"),
            Some(&serde_json::Value::Null)
        );
        assert!(pane["label_at"].as_u64().unwrap() > 1_700_000_000);
    }

    #[test]
    fn pane_keep_verdict_rejects_label_mismatch_without_changing_anything() {
        let (mut app, pane_id) = app_with_test_workspace();
        let terminal = app.state.terminals.values_mut().next().unwrap();
        terminal.set_manual_label_from_at("beacon relay".into(), None, 1_700_000_000);
        terminal
            .keep_manual_label_through("beacon relay", "2026-10-28T01:02:03.456Z")
            .unwrap();
        let before = serde_json::to_value(app.session_snapshot()).unwrap();
        let sequence = app.event_hub.current_sequence();
        for label in [Some("stale label"), Some(" beacon relay "), None] {
            let request = serde_json::from_value(serde_json::json!({
                "id": "keep", "method": "pane.rename", "params": {
                    "pane_id": pane_id, "label": label, "source": "editor",
                    "kept_through": "2026-10-29T00:00:00Z"
                }
            }))
            .unwrap();
            let response: serde_json::Value =
                serde_json::from_str(&app.handle_api_request(request)).unwrap();
            assert_eq!(response["error"]["code"], "label_mismatch");
            assert_eq!(
                serde_json::to_value(app.session_snapshot()).unwrap(),
                before
            );
            assert_eq!(app.event_hub.current_sequence(), sequence);
        }
    }

    #[test]
    fn pane_keep_verdict_survives_rewriting_the_same_label() {
        let (mut app, pane_id) = app_with_test_workspace();
        let terminal = app.state.terminals.values_mut().next().unwrap();
        terminal.set_manual_label_from_at("beacon relay".into(), None, 1_700_000_000);
        terminal
            .keep_manual_label_through("beacon relay", "2026-10-28T01:02:03.456Z")
            .unwrap();
        let request = serde_json::from_value(serde_json::json!({
            "id": "rename", "method": "pane.rename", "params": {
                "pane_id": pane_id, "label": "beacon relay"
            }
        }))
        .unwrap();
        let response: serde_json::Value =
            serde_json::from_str(&app.handle_api_request(request)).unwrap();
        assert_eq!(
            response["result"]["pane"]["name_kept_through"],
            "2026-10-28T01:02:03.456Z"
        );
    }

    #[tokio::test]
    async fn pane_keep_verdict_clears_only_on_an_applied_session_change() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let report = |app: &mut App, seq, session: &str, reason: &str| {
            app.handle_internal_event(crate::events::AppEvent::AgentSessionReported {
                pane_id,
                source: "herdr:claude".into(),
                agent_label: "claude".into(),
                seq: Some(seq),
                session_ref: crate::agent_resume::AgentSessionRef::id(session),
                session_start_source: Some(reason.into()),
            });
        };
        report(&mut app, 1, "first", "startup");
        let terminal = app.state.terminals.values_mut().next().unwrap();
        terminal.set_manual_label_from_at("beacon relay".into(), None, 1_700_000_000);
        terminal
            .keep_manual_label_through("beacon relay", "2026-10-28T01:02:03.456Z")
            .unwrap();
        let first_session = requested_pane_info(&mut app, &public_pane_id)["agent_session"].clone();
        report(&mut app, 2, "first", "resume");
        assert_eq!(
            requested_pane_info(&mut app, &public_pane_id)["name_kept_through"],
            "2026-10-28T01:02:03.456Z"
        );
        let sequence = app.event_hub.current_sequence();
        report(&mut app, 3, "second", "clear");
        let pane = requested_pane_info(&mut app, &public_pane_id);
        assert_ne!(
            pane["agent_session"], first_session,
            "the new session must actually be applied"
        );
        assert_eq!(
            pane.get("name_kept_through"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(pane["label"], "beacon relay");
        assert_eq!(pane["label_at"], 1_700_000_000u64);
        let events = app.event_hub.events_after(sequence);
        let status = events
            .iter()
            .find(|(_, event)| event.event == crate::api::schema::EventKind::PaneAgentStatusChanged)
            .expect("clear is published even when status stays the same");
        assert_eq!(
            serde_json::to_value(&status.1.data)
                .unwrap()
                .get("name_kept_through"),
            Some(&serde_json::Value::Null)
        );
        app.state
            .terminals
            .values_mut()
            .next()
            .unwrap()
            .keep_manual_label_through("beacon relay", "2026-10-29T00:00:00Z")
            .unwrap();
        report(&mut app, 1, "first", "startup");
        assert_eq!(
            requested_pane_info(&mut app, &public_pane_id)["name_kept_through"],
            "2026-10-29T00:00:00Z",
            "ignored reports cannot clear provenance"
        );
    }

    #[test]
    fn pane_input_set_changes_only_the_target_pane() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let target = app.state.workspaces[0].tabs[0].root_pane;
        let other = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);

        let response = app.handle_pane_input_set(
            "req".into(),
            PaneInputSetParams {
                pane_id: public_pane_id,
                right_click: crate::api::schema::PaneRightClickTarget::Pane,
            },
        );

        let response: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert!(matches!(response.result, ResponseResult::Ok {}));
        assert!(
            app.state.workspaces[0]
                .pane_state(target)
                .unwrap()
                .right_click_passthrough
        );
        assert!(
            !app.state.workspaces[0]
                .pane_state(other)
                .unwrap()
                .right_click_passthrough
        );
    }

    fn app_with_send_key_runtime(
        capacity: usize,
    ) -> (App, String, tokio::sync::mpsc::Receiver<bytes::Bytes>) {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let (runtime, rx) =
            crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, capacity);
        app.state.insert_test_runtime(pane_id, runtime);
        (app, public_pane_id, rx)
    }

    fn app_with_mouse_runtime(
        mode_ansi: &[u8],
        capacity: usize,
    ) -> (App, String, tokio::sync::mpsc::Receiver<bytes::Bytes>) {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let (runtime, rx) =
            crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                80, 24, 0, mode_ansi, capacity,
            );
        app.state.insert_test_runtime(pane_id, runtime);
        (app, public_pane_id, rx)
    }

    fn app_with_scrollback_runtime() -> (App, String, PaneId) {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let lines = (0..20)
            .map(|line| format!("line {line:02}\n"))
            .collect::<String>();
        let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
            20,
            5,
            1000,
            lines.as_bytes(),
        );
        app.state.insert_test_runtime(pane_id, runtime);
        (app, public_pane_id, pane_id)
    }

    /// 30 numbered scrollback lines and a prompt row on a 20x5 screen, so
    /// offset windows land on known rows (0..=29 numbered, row 30 prompt).
    fn app_with_offset_read_runtime() -> (App, String, PaneId) {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let mut bytes = Vec::new();
        for line in 0..30 {
            bytes.extend_from_slice(format!("line {line:02}\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"> ");
        let runtime =
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(20, 5, 100_000, &bytes);
        app.state.insert_test_runtime(pane_id, runtime);
        (app, public_pane_id, pane_id)
    }

    fn offset_read_params(
        pane_id: String,
        source: ReadSource,
        lines: u32,
        offset_from_bottom: Option<u64>,
    ) -> PaneReadParams {
        PaneReadParams {
            pane_id,
            source,
            lines: Some(lines),
            format: ReadFormat::Text,
            named_files: false,
            named_commits: false,
            named_folders: false,
            prompt_pictures: false,
            named_files_capture: None,
            strip_ansi: true,
            intent: Default::default(),
            span: None,
            offset_from_bottom,
            continuity: false,
            continue_from: None,
        }
    }

    fn pane_read_result(response: &str) -> PaneReadResult {
        let success: SuccessResponse = serde_json::from_str(response).unwrap();
        let ResponseResult::PaneRead { read } = success.result else {
            panic!("expected pane read response");
        };
        read
    }

    fn metadata_params(pane_id: String) -> PaneReportMetadataParams {
        PaneReportMetadataParams {
            pane_id,
            source: "user:metadata.test-1".into(),
            agent: None,
            applies_to_source: None,
            title: Some("activity".into()),
            display_agent: None,
            state_labels: std::collections::HashMap::new(),
            tokens: std::collections::HashMap::new(),
            clear_title: false,
            clear_display_agent: false,
            clear_state_labels: false,
            seq: None,
            ttl_ms: None,
        }
    }

    fn metadata_error_code(response: &str) -> String {
        let response: ErrorResponse = serde_json::from_str(response).unwrap();
        response.error.code
    }

    #[tokio::test]
    async fn api_pane_send_mouse_click_is_one_atomic_press_release_write() {
        let (mut app, pane_id, mut rx) = app_with_mouse_runtime(b"\x1b[?1000h\x1b[?1006h", 1);
        let request: crate::api::schema::Request = serde_json::from_value(serde_json::json!({
            "id": "req",
            "method": "pane.send_mouse",
            "params": {
                "pane_id": pane_id,
                "action": "click",
                "row": 9,
                "col": 11
            }
        }))
        .unwrap();

        let response: serde_json::Value =
            serde_json::from_str(&app.handle_api_request(request)).unwrap();

        assert_eq!(response["id"], "req");
        assert_eq!(response["result"]["type"], "pane_send_mouse");
        assert_eq!(response["result"]["delivered"], true);
        assert_eq!(response["result"]["routing"], "mouse_report");
        assert_eq!(
            rx.try_recv().unwrap(),
            bytes::Bytes::from_static(b"\x1b[<0;12;10M\x1b[<0;12;10m")
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_send_mouse_scroll_repeats_reports_in_one_write() {
        let (mut app, pane_id, mut rx) = app_with_mouse_runtime(b"\x1b[?1000h\x1b[?1006h", 2);

        for (id, action, lines, expected) in [
            ("up", "scroll_up", 2, &b"\x1b[<64;12;10M\x1b[<64;12;10M"[..]),
            (
                "down",
                "scroll_down",
                3,
                &b"\x1b[<65;12;10M\x1b[<65;12;10M\x1b[<65;12;10M"[..],
            ),
        ] {
            let request: crate::api::schema::Request = serde_json::from_value(serde_json::json!({
                "id": id,
                "method": "pane.send_mouse",
                "params": {
                    "pane_id": pane_id,
                    "action": action,
                    "row": 9,
                    "col": 11,
                    "lines": lines
                }
            }))
            .unwrap();

            let response: serde_json::Value =
                serde_json::from_str(&app.handle_api_request(request)).unwrap();

            assert_eq!(response["id"], id);
            assert_eq!(response["result"]["type"], "pane_send_mouse");
            assert_eq!(response["result"]["delivered"], true);
            assert_eq!(response["result"]["routing"], "mouse_report");
            assert_eq!(rx.try_recv().unwrap().as_ref(), expected);
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_send_mouse_scroll_routes_to_alternate_scroll_arrows() {
        let (mut app, pane_id, mut rx) = app_with_mouse_runtime(b"\x1b[?1049h\x1b[?1007h", 2);

        for (id, action, lines, expected) in [
            ("up", "scroll_up", 2, &b"\x1b[A\x1b[A"[..]),
            ("down", "scroll_down", 3, &b"\x1b[B\x1b[B\x1b[B"[..]),
        ] {
            let request: crate::api::schema::Request = serde_json::from_value(serde_json::json!({
                "id": id,
                "method": "pane.send_mouse",
                "params": {
                    "pane_id": pane_id,
                    "action": action,
                    "row": 9,
                    "col": 11,
                    "lines": lines
                }
            }))
            .unwrap();

            let response: serde_json::Value =
                serde_json::from_str(&app.handle_api_request(request)).unwrap();

            assert_eq!(response["result"]["delivered"], true);
            assert_eq!(response["result"]["routing"], "alternate_scroll");
            assert_eq!(rx.try_recv().unwrap().as_ref(), expected);
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_send_mouse_covers_every_tracking_mode_and_action() {
        type ModeCase = (
            &'static str,
            &'static [u8],
            Option<&'static [u8]>,
            Option<&'static [u8]>,
            Option<&'static [u8]>,
            &'static str,
        );
        let cases: [ModeCase; 5] = [
            ("off", b"", None, None, None, "host_scroll"),
            (
                "x10",
                b"\x1b[?9h\x1b[?1006h",
                Some(b"\x1b[<0;2;3M"),
                None,
                None,
                "mouse_report",
            ),
            (
                "press_release",
                b"\x1b[?1000h\x1b[?1006h",
                Some(b"\x1b[<0;2;3M\x1b[<0;2;3m"),
                Some(b"\x1b[<64;2;3M"),
                Some(b"\x1b[<65;2;3M"),
                "mouse_report",
            ),
            (
                "button_motion",
                b"\x1b[?1002h\x1b[?1006h",
                Some(b"\x1b[<0;2;3M\x1b[<0;2;3m"),
                Some(b"\x1b[<64;2;3M"),
                Some(b"\x1b[<65;2;3M"),
                "mouse_report",
            ),
            (
                "any_motion",
                b"\x1b[?1003h\x1b[?1006h",
                Some(b"\x1b[<0;2;3M\x1b[<0;2;3m"),
                Some(b"\x1b[<64;2;3M"),
                Some(b"\x1b[<65;2;3M"),
                "mouse_report",
            ),
        ];

        for (mode, ansi, click, scroll_up, scroll_down, scroll_routing) in cases {
            let (mut app, pane_id, mut rx) = app_with_mouse_runtime(ansi, 3);
            for (action, expected, routing) in [
                ("click", click, "mouse_report"),
                ("scroll_up", scroll_up, scroll_routing),
                ("scroll_down", scroll_down, scroll_routing),
            ] {
                let request: crate::api::schema::Request =
                    serde_json::from_value(serde_json::json!({
                        "id": format!("{mode}_{action}"),
                        "method": "pane.send_mouse",
                        "params": {
                            "pane_id": pane_id,
                            "action": action,
                            "row": 2,
                            "col": 1
                        }
                    }))
                    .unwrap();

                let response: serde_json::Value =
                    serde_json::from_str(&app.handle_api_request(request)).unwrap();

                assert_eq!(
                    response["result"]["delivered"],
                    expected.is_some(),
                    "{mode} {action} delivery"
                );
                assert_eq!(
                    response["result"]["routing"], routing,
                    "{mode} {action} routing"
                );
                match expected {
                    Some(expected) => assert_eq!(
                        rx.try_recv().unwrap().as_ref(),
                        expected,
                        "{mode} {action} bytes"
                    ),
                    None => assert!(rx.try_recv().is_err(), "{mode} {action} must write dry"),
                }
            }
        }
    }

    #[tokio::test]
    async fn api_pane_send_mouse_clamps_sgr_pixel_click_to_cell_bounds() {
        for (modes, expected) in [
            (
                &b"\x1b[?1000h\x1b[?1006h"[..],
                &b"\x1b[<0;80;24M\x1b[<0;80;24m"[..],
            ),
            (
                &b"\x1b[?1000h\x1b[?1006h\x1b[?1016h"[..],
                &b"\x1b[<0;795;470M\x1b[<0;795;470m"[..],
            ),
        ] {
            let (mut app, pane_id, mut rx) = app_with_mouse_runtime(modes, 1);
            let request = || {
                serde_json::from_value::<crate::api::schema::Request>(serde_json::json!({
                "id": "req", "method": "pane.send_mouse",
                "params": { "pane_id": pane_id, "action": "click", "row": u32::MAX, "col": u32::MAX }
            })).unwrap()
            };
            let internal_id = app.state.workspaces[0].tabs[0].root_pane;
            if modes.ends_with(b"\x1b[?1016h") {
                let response: serde_json::Value =
                    serde_json::from_str(&app.handle_api_request(request())).unwrap();
                assert_eq!(
                    response["result"]["delivered"], false,
                    "pixel reports require known geometry"
                );
                assert_eq!(response["result"]["routing"], "mouse_report");
                assert!(rx.try_recv().is_err());
            }
            // The same live terminal now has geometry: the negative could be positive.
            app.lookup_runtime_sender(0, internal_id)
                .unwrap()
                .resize(24, 80, 10, 20);
            let response: serde_json::Value =
                serde_json::from_str(&app.handle_api_request(request())).unwrap();
            assert_eq!(response["result"]["delivered"], true);
            assert_eq!(response["result"]["routing"], "mouse_report");
            assert_eq!(rx.try_recv().unwrap().as_ref(), expected);
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn api_pane_send_mouse_click_uses_live_legacy_coordinate_encoding() {
        for (ansi, expected) in [
            (&b"\x1b[?1000h"[..], &b"\x1b[M \x85\x99\x1b[M#\x85\x99"[..]),
            (
                &b"\x1b[?1000h\x1b[?1005h"[..],
                &b"\x1b[M \xc2\x85\xc2\x99\x1b[M#\xc2\x85\xc2\x99"[..],
            ),
        ] {
            let (mut app, pane_id) = app_with_test_workspace();
            let internal_pane_id = app.state.workspaces[0].tabs[0].root_pane;
            let (runtime, mut rx) =
                crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                    300, 300, 0, ansi, 1,
                );
            app.state.insert_test_runtime(internal_pane_id, runtime);
            let request: crate::api::schema::Request = serde_json::from_value(serde_json::json!({
                "id": "req",
                "method": "pane.send_mouse",
                "params": {
                    "pane_id": pane_id,
                    "action": "click",
                    "row": 120,
                    "col": 100
                }
            }))
            .unwrap();

            let response: serde_json::Value =
                serde_json::from_str(&app.handle_api_request(request)).unwrap();

            assert_eq!(response["result"]["delivered"], true);
            assert_eq!(rx.try_recv().unwrap().as_ref(), expected);
            assert!(rx.try_recv().is_err());
        }
    }

    /// An app whose one pane was rebuilt from a snapshot that recorded it
    /// working since `SNAPSHOT_AT`, with its terminal not yet re-read.
    fn app_with_restored_pane(restored_at: u64) -> (App, String, PaneId) {
        app_with_restored_status(restored_at, crate::api::schema::AgentStatus::Working)
    }

    fn app_with_restored_status(
        restored_at: u64,
        captured: crate::api::schema::AgentStatus,
    ) -> (App, String, PaneId) {
        let (mut app, public_pane_id, _rx) = app_with_mouse_runtime(b"", 1);
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0]
            .pane_state(pane_id)
            .expect("root pane exists")
            .attached_terminal_id
            .clone();
        app.state.workspaces[0].tabs[0].panes.insert(
            pane_id,
            crate::pane::PaneState::restored(terminal_id, captured, SNAPSHOT_AT, restored_at),
        );
        app.state.workspaces[0]
            .pane_state_mut(pane_id)
            .unwrap()
            .seen = captured != crate::api::schema::AgentStatus::Done;
        (app, public_pane_id, pane_id)
    }

    const SNAPSHOT_AT: u64 = 1_000;

    /// Ask for the pane the way a client does, through the request entry point
    /// rather than the inner handler, so the reconciliation runs too.
    fn requested_pane_info(app: &mut App, public_pane_id: &str) -> serde_json::Value {
        let request = crate::api::schema::Request {
            id: "req_restored".into(),
            method: crate::api::schema::Method::PaneGet(PaneTarget {
                pane_id: public_pane_id.to_string(),
            }),
        };
        let response: serde_json::Value =
            serde_json::from_str(&app.handle_api_request(request)).unwrap();
        response["result"]["pane"].clone()
    }

    #[tokio::test]
    async fn api_pane_completion_seq_is_present_on_get_list_and_snapshot() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        for (state, completed) in [
            (crate::detect::AgentState::Working, false),
            (crate::detect::AgentState::Idle, true),
            (crate::detect::AgentState::Working, false),
        ] {
            publish_agent_state(
                &mut app,
                pane_id,
                state,
                crate::events::StatusReading::Verdict,
            );
            let pane = requested_pane_info(&mut app, &public_pane_id);
            let value = pane.get("completion_seq").expect("completion_seq key");
            assert_eq!(value.is_u64(), completed);
            if !completed {
                assert!(value.is_null());
            }
            let list: serde_json::Value = serde_json::from_str(
                &app.handle_pane_list("list".into(), PaneListParams::default()),
            )
            .unwrap();
            assert_eq!(
                list["result"]["panes"][0].get("completion_seq"),
                Some(value)
            );
            let snapshot = serde_json::to_value(app.session_snapshot()).unwrap();
            assert_eq!(snapshot["panes"][0].get("completion_seq"), Some(value));
            let agent = serde_json::to_value(app.agent_info(0, pane_id).unwrap()).unwrap();
            assert_eq!(value, &agent["completion_seq"]);
            let event = app
                .event_hub
                .events_after(0)
                .into_iter()
                .rev()
                .find(|(_, event)| event.event == EventKind::PaneAgentStatusChanged)
                .expect("status event")
                .1;
            let event = serde_json::to_value(event).unwrap();
            assert_eq!(event["data"].get("completion_seq"), Some(value));
        }
    }

    fn assert_api_completion_seq(app: &mut App, public_pane_id: &str, after: u64, completed: bool) {
        let pane = requested_pane_info(app, public_pane_id);
        assert!(matches!(
            pane["agent_status"].as_str(),
            Some("idle" | "done")
        ));
        let value = pane.get("completion_seq").expect("completion_seq key");
        assert_eq!(value.is_u64(), completed);
        if !completed {
            assert!(value.is_null());
        }
        let agent: serde_json::Value =
            serde_json::from_str(&app.handle_api_request(crate::api::schema::Request {
                id: "agent".into(),
                method: crate::api::schema::Method::AgentGet(crate::api::schema::AgentTarget {
                    target: public_pane_id.into(),
                }),
            }))
            .unwrap();
        assert!(agent.get("error").is_none(), "{agent}");
        assert_eq!(value, &agent["result"]["agent"]["completion_seq"]);
        let event = app
            .event_hub
            .events_after(after)
            .into_iter()
            .rev()
            .find(|(_, event)| event.event == EventKind::PaneAgentStatusChanged)
            .expect("new status event")
            .1;
        let event = serde_json::to_value(event).unwrap();
        assert_eq!(event["data"].get("completion_seq"), Some(value));
        assert_eq!(event["data"]["agent_status"], pane["agent_status"]);

        let (_, pane_id) = app.parse_pane_id(public_pane_id).unwrap();
        let after = app.event_hub.current_sequence();
        app.emit_pane_kept_presentation_changed(0, pane_id);
        let events = app.event_hub.events_after(after);
        let event = serde_json::to_value(&events[0].1).unwrap();
        assert_eq!(event["data"].get("completion_seq"), Some(value));
    }

    #[tokio::test]
    async fn api_completion_seq_is_null_for_startup_and_unknown_to_idle() {
        for acquired in [false, true] {
            let (mut app, public_pane_id) = app_with_test_workspace();
            let pane_id = app.state.workspaces[0].tabs[0].root_pane;
            if acquired {
                app.handle_internal_event(crate::events::AppEvent::AgentProcessDetected {
                    pane_id,
                    agent: Agent::Pi,
                    observed_at: std::time::Instant::now(),
                    reading: crate::events::StatusReading::Provisional,
                });
            }
            for state in [
                if acquired {
                    AgentState::Blocked
                } else {
                    AgentState::Unknown
                },
                AgentState::Idle,
            ] {
                app.handle_internal_event(crate::events::AppEvent::StateChanged {
                    pane_id,
                    agent: Some(Agent::Pi),
                    state,
                    visible_blocker: state == AgentState::Blocked,
                    visible_working: false,
                    process_exited: false,
                    observed_at: std::time::Instant::now(),
                    reading: crate::events::StatusReading::Verdict,
                });
            }
            assert_api_completion_seq(&mut app, &public_pane_id, 0, false);
        }
    }

    #[tokio::test]
    async fn api_completion_seq_clears_on_agent_replacement() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        for (seq, label, state) in [
            (1, "old", AgentState::Working),
            (2, "old", AgentState::Idle),
            (3, "new", AgentState::Idle),
        ] {
            let after = app.event_hub.current_sequence();
            app.handle_internal_event(crate::events::AppEvent::HookStateReported {
                pane_id,
                source: "custom:worker".into(),
                agent_label: label.into(),
                state,
                message: None,
                seq: Some(seq),
                session_ref: None,
                cancelled: false,
            });
            if state == AgentState::Idle {
                assert_api_completion_seq(&mut app, &public_pane_id, after, seq == 2);
            }
        }
    }

    #[tokio::test]
    async fn api_completion_seq_clears_on_session_replacement() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        for (seq, session, reason) in [(1, "first", "startup"), (2, "second", "clear")] {
            let after = app.event_hub.current_sequence();
            app.handle_internal_event(crate::events::AppEvent::AgentSessionReported {
                pane_id,
                source: "herdr:claude".into(),
                agent_label: "claude".into(),
                seq: Some(seq),
                session_ref: crate::agent_resume::AgentSessionRef::id(session),
                session_start_source: Some(reason.into()),
            });
            if seq == 1 {
                for state in [AgentState::Working, AgentState::Idle] {
                    app.handle_internal_event(crate::events::AppEvent::StateChanged {
                        pane_id,
                        agent: Some(Agent::Claude),
                        state,
                        visible_blocker: false,
                        visible_working: state == AgentState::Working,
                        process_exited: false,
                        observed_at: std::time::Instant::now(),
                        reading: crate::events::StatusReading::Verdict,
                    });
                }
            }
            assert_api_completion_seq(&mut app, &public_pane_id, after, seq == 1);
        }
    }

    #[tokio::test]
    async fn api_completion_seq_distinguishes_finished_and_cancelled_runs() {
        for cancelled in [false, true] {
            let (mut app, public_pane_id) = app_with_test_workspace();
            let pane_id = app.state.workspaces[0].tabs[0].root_pane;
            for (seq, state) in [(1, AgentState::Working), (2, AgentState::Idle)] {
                app.handle_internal_event(crate::events::AppEvent::HookStateReported {
                    pane_id,
                    source: "custom:worker".into(),
                    agent_label: "pi".into(),
                    state,
                    message: None,
                    seq: Some(seq),
                    session_ref: None,
                    cancelled: cancelled && state == AgentState::Idle,
                });
            }
            assert_api_completion_seq(&mut app, &public_pane_id, 0, !cancelled);
        }
    }

    fn publish_agent_state(
        app: &mut App,
        pane_id: PaneId,
        state: crate::detect::AgentState,
        reading: crate::events::StatusReading,
    ) {
        app.handle_internal_event(crate::events::AppEvent::StateChanged {
            pane_id,
            agent: Some(crate::detect::Agent::Pi),
            state,
            visible_blocker: false,
            visible_working: false,
            process_exited: false,
            observed_at: std::time::Instant::now(),
            reading,
        });
    }

    fn reported_status_events(app: &App) -> Vec<crate::api::schema::AgentStatus> {
        app.event_hub
            .events_after(0)
            .iter()
            .filter_map(|(_, event)| match &event.data {
                crate::api::schema::EventData::PaneAgentStatusChanged { agent_status, .. } => {
                    Some(*agent_status)
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn pending_agent_resume_accepts_explicit_work_and_detector_exits() {
        use crate::api::schema::AgentStatus;
        use crate::events::AppEvent;
        for exit in [false, true] {
            let now = crate::pane::unix_now_secs();
            let (mut app, _, pane_id) = app_with_restored_status(now, AgentStatus::Idle);
            app.state.workspaces[0]
                .pane_state_mut(pane_id)
                .unwrap()
                .arm_agent_resume_settle(now, 90);
            app.handle_internal_event(if exit {
                AppEvent::StateChanged {
                    pane_id,
                    agent: None,
                    state: AgentState::Unknown,
                    process_exited: true,
                    visible_blocker: false,
                    visible_working: false,
                    observed_at: std::time::Instant::now(),
                    reading: crate::events::StatusReading::Verdict,
                }
            } else {
                AppEvent::HookStateReported {
                    pane_id,
                    source: "custom:worker".into(),
                    agent_label: "pi".into(),
                    state: AgentState::Working,
                    message: None,
                    seq: Some(1),
                    session_ref: None,
                    cancelled: false,
                }
            });
            let pane = app.state.workspaces[0].pane_state(pane_id).unwrap();
            assert!(!pane.awaits_agent_status_resolution());
            assert_eq!(
                pane.agent_status(),
                if exit {
                    AgentStatus::Unknown
                } else {
                    AgentStatus::Working
                }
            );
        }
    }

    #[tokio::test]
    async fn pending_agent_resume_only_real_input_lets_working_settle() {
        use crate::api::schema::{AgentStatus, PaneSendTextParams};
        let now = crate::pane::unix_now_secs();
        let (mut app, public_id, pane_id) = app_with_restored_status(now, AgentStatus::Idle);
        let (runtime, mut rx) =
            crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                80, 24, 0, b"", 2,
            );
        runtime.watch_resume_input(pane_id, app.event_tx.clone(), 90);
        app.state.active = None;
        app.state.insert_test_runtime(pane_id, runtime);
        app.state.workspaces[0]
            .pane_state_mut(pane_id)
            .unwrap()
            .arm_agent_resume_settle(now, 90);
        for preserve_activity in [true, false] {
            let response = app.handle_pane_send_text(
                "input".into(),
                PaneSendTextParams {
                    pane_id: public_id.clone(),
                    text: "a".into(),
                    preserve_activity,
                },
            );
            assert!(response.contains("result"), "{response}");
            assert_eq!(rx.try_recv().unwrap().as_ref(), b"a");
            if preserve_activity {
                publish_agent_state(
                    &mut app,
                    pane_id,
                    AgentState::Working,
                    crate::events::StatusReading::Verdict,
                );
            } else {
                let delivery =
                    tokio::time::timeout(std::time::Duration::from_secs(1), app.event_rx.recv())
                        .await
                        .unwrap()
                        .unwrap();
                assert!(matches!(
                    delivery,
                    crate::events::AppEvent::ResumeInputDelivered { .. }
                ));
                app.handle_internal_event(delivery);
            }
            let pane = app.state.workspaces[0].pane_state(pane_id).unwrap();
            assert_eq!(pane.is_resume_settling_at(now), preserve_activity);
            assert_eq!(
                pane.agent_status(),
                if preserve_activity {
                    AgentStatus::Idle
                } else {
                    AgentStatus::Working
                }
            );
        }
        publish_agent_state(
            &mut app,
            pane_id,
            AgentState::Idle,
            crate::events::StatusReading::Verdict,
        );
        let pane = app.state.workspaces[0].pane_state(pane_id).unwrap();
        assert_eq!(pane.agent_status(), AgentStatus::Done);
        assert!(pane.agent_status_changed_at() >= now);
        assert!(app.state.terminals[&pane.attached_terminal_id]
            .last_agent_completion_seq
            .is_some());
    }

    #[tokio::test]
    async fn restore_placeholders_emit_no_status_event_and_a_differing_verdict_emits_one() {
        use crate::api::schema::AgentStatus;
        use crate::detect::AgentState;
        use crate::events::StatusReading;
        let (mut app, public_id, pane_id) = app_with_restored_pane(crate::pane::unix_now_secs());
        for live in [AgentState::Idle, AgentState::Working, AgentState::Idle] {
            publish_agent_state(&mut app, pane_id, live, StatusReading::Provisional);
            app.emit_pane_updated(0, pane_id); // Incidental sync must not settle a placeholder.
            let pane = requested_pane_info(&mut app, &public_id);
            assert_eq!(pane["agent_status"], "working");
            assert_eq!(pane["agent_status_changed_at"], SNAPSHOT_AT);
            assert_eq!(
                app.tab_info(0, 0).unwrap().agent_status,
                AgentStatus::Working
            );
            assert_eq!(app.workspace_info(0).agent_status, AgentStatus::Working);
            assert!(reported_status_events(&app).is_empty());
        }
        app.handle_internal_event(crate::events::AppEvent::HookMetadataReported {
            pane_id,
            source: "custom:pi".into(),
            agent_label: Some("pi".into()),
            applies_to_source: None,
            title: Some("restoring".into()),
            display_agent: None,
            state_labels: Default::default(),
            clear_title: false,
            clear_display_agent: false,
            clear_state_labels: false,
            seq: None,
            ttl: None,
        });
        assert!(reported_status_events(&app).is_empty());
        // The live value does not change. The reported value does, exactly once.
        publish_agent_state(&mut app, pane_id, AgentState::Idle, StatusReading::Verdict);
        publish_agent_state(&mut app, pane_id, AgentState::Idle, StatusReading::Verdict);
        assert_eq!(reported_status_events(&app), vec![AgentStatus::Idle]);
        let pane = requested_pane_info(&mut app, &public_id);
        assert_eq!(pane["agent_status"], "idle");
        assert!(pane["agent_status_changed_at"].as_u64().unwrap() > SNAPSHOT_AT);
    }

    #[tokio::test]
    async fn restore_confirming_verdict_emits_no_status_event_after_a_placeholder() {
        let (mut app, public_id, pane_id) = app_with_restored_pane(crate::pane::unix_now_secs());
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Idle,
            crate::events::StatusReading::Provisional,
        );
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Working,
            crate::events::StatusReading::Verdict,
        );
        assert!(reported_status_events(&app).is_empty());
        assert_eq!(
            requested_pane_info(&mut app, &public_id)["agent_status_changed_at"],
            SNAPSHOT_AT
        );
    }

    #[tokio::test]
    async fn restore_verdict_finding_no_agent_emits_the_reported_transition_once() {
        let (mut app, public_id, pane_id) = app_with_restored_status(
            crate::pane::unix_now_secs(),
            crate::api::schema::AgentStatus::Done,
        );
        for reading in [
            crate::events::StatusReading::Provisional,
            crate::events::StatusReading::Verdict,
            crate::events::StatusReading::Verdict,
        ] {
            app.handle_internal_event(crate::events::AppEvent::StateChanged {
                pane_id,
                agent: None,
                state: crate::detect::AgentState::Unknown,
                visible_blocker: false,
                visible_working: false,
                process_exited: false,
                observed_at: std::time::Instant::now(),
                reading,
            });
            if reading == crate::events::StatusReading::Provisional {
                assert!(reported_status_events(&app).is_empty());
                assert_eq!(
                    requested_pane_info(&mut app, &public_id)["agent_status"],
                    "done"
                );
            }
        }
        assert_eq!(
            reported_status_events(&app),
            vec![crate::api::schema::AgentStatus::Unknown]
        );
        assert_eq!(
            requested_pane_info(&mut app, &public_id)["agent_status"],
            "unknown"
        );
    }

    #[tokio::test]
    async fn restore_deadline_emits_one_status_event_only_when_the_reported_status_moves() {
        use crate::api::schema::AgentStatus;
        for matches_capture in [false, true] {
            let restored_at = crate::pane::unix_now_secs() - 600;
            let (mut app, public_id, pane_id) =
                app_with_restored_status(restored_at, AgentStatus::Done);
            let pane = app.state.workspaces[0].pane_state(pane_id).unwrap();
            let due_at = pane.agent_status_resolution_due_at().unwrap();
            let terminal_id = pane.attached_terminal_id.clone();
            if matches_capture {
                let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
                terminal.state = crate::detect::AgentState::Idle;
            }
            app.state.session_dirty = false;
            app.policy.persist_session = true;
            assert!(app.resolve_due_agent_status_windows(std::time::Instant::now()));
            assert!(app.state.session_dirty);
            assert!(app.session_save_deadline.is_some());
            assert!(!app.resolve_due_agent_status_windows(std::time::Instant::now()));
            let expected = if matches_capture {
                vec![]
            } else {
                vec![AgentStatus::Unknown]
            };
            assert_eq!(reported_status_events(&app), expected);
            let pane = requested_pane_info(&mut app, &public_id);
            assert_eq!(
                pane["agent_status"],
                if matches_capture { "done" } else { "unknown" }
            );
            assert_eq!(
                pane["agent_status_changed_at"],
                if matches_capture { SNAPSHOT_AT } else { due_at }
            );
            let dated_events: Vec<_> = app
                .event_hub
                .events_after(0)
                .into_iter()
                .filter_map(|(_, event)| match event.data {
                    crate::api::schema::EventData::PaneUpdated { pane } => Some(pane),
                    _ => None,
                })
                .collect();
            assert_eq!(dated_events.len(), 1);
            assert_eq!(
                dated_events[0].agent_status_changed_at,
                Some(if matches_capture { SNAPSHOT_AT } else { due_at })
            );
        }
    }

    #[tokio::test]
    async fn kept_presentation_events_report_the_captured_status() {
        let (mut app, _, pane_id) = app_with_restored_status(
            crate::pane::unix_now_secs(),
            crate::api::schema::AgentStatus::Done,
        );
        app.emit_pane_kept_presentation_changed(0, pane_id);
        assert_eq!(
            reported_status_events(&app),
            vec![crate::api::schema::AgentStatus::Done]
        );
        assert!(app.state.workspaces[0]
            .pane_state(pane_id)
            .unwrap()
            .awaits_agent_status_resolution());
    }

    #[tokio::test]
    async fn reconciliation_cannot_silently_consume_a_bystanders_restore_deadline() {
        use crate::api::schema::AgentStatus;
        for trigger in 0..4 {
            let (mut app, public_id, pane_id) =
                app_with_restored_status(crate::pane::unix_now_secs() - 600, AgentStatus::Done);
            let due_at = app.state.workspaces[0]
                .pane_state(pane_id)
                .unwrap()
                .agent_status_resolution_due_at()
                .unwrap();
            let other = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
            app.state.ensure_test_terminals();
            match trigger {
                0 => {
                    requested_pane_info(&mut app, &public_id);
                }
                1 => app.emit_pane_updated(0, other),
                2 => publish_agent_state(
                    &mut app,
                    other,
                    crate::detect::AgentState::Working,
                    crate::events::StatusReading::Verdict,
                ),
                _ => {
                    app.state.sync_agent_status_clocks();
                }
            }
            app.resolve_due_agent_status_windows(std::time::Instant::now());
            app.resolve_due_agent_status_windows(std::time::Instant::now());
            let statuses: Vec<_> = app
                .event_hub
                .events_after(0)
                .into_iter()
                .filter_map(|(_, event)| match event.data {
                    crate::api::schema::EventData::PaneAgentStatusChanged {
                        pane_id,
                        agent_status,
                        ..
                    } if pane_id == public_id => Some(agent_status),
                    _ => None,
                })
                .collect();
            assert_eq!(statuses, vec![AgentStatus::Unknown], "trigger {trigger}");
            let pane = requested_pane_info(&mut app, &public_id);
            assert_eq!(pane["agent_status"], "unknown");
            assert_eq!(pane["agent_status_changed_at"], due_at);
        }
    }

    #[tokio::test]
    async fn api_reports_captured_before_deadline_and_unknown_at_the_resolved_deadline() {
        let (mut app, public_id, pane_id) = app_with_restored_status(
            crate::pane::unix_now_secs(),
            crate::api::schema::AgentStatus::Done,
        );
        let before = requested_pane_info(&mut app, &public_id);
        assert_eq!(before["agent_status"], "done");
        assert_eq!(before["agent_status_changed_at"], SNAPSHOT_AT);
        let due = app.state.workspaces[0]
            .pane_state(pane_id)
            .unwrap()
            .agent_status_resolution_due_at()
            .unwrap();
        let updates = app.state.resolve_due_agent_status_windows_at(due);
        app.emit_agent_status_resolutions(updates);
        let after = requested_pane_info(&mut app, &public_id);
        assert_eq!(after["agent_status"], "unknown");
        assert_eq!(after["agent_status_changed_at"], due);
        assert_eq!(
            reported_status_events(&app),
            vec![crate::api::schema::AgentStatus::Unknown]
        );
    }

    #[tokio::test]
    async fn a_queued_deadline_is_published_before_a_later_classification() {
        use crate::api::schema::AgentStatus;
        let (mut app, _, pane_id) =
            app_with_restored_status(crate::pane::unix_now_secs() - 600, AgentStatus::Done);
        app.state.sync_agent_status_clocks();
        assert!(reported_status_events(&app).is_empty());
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Working,
            crate::events::StatusReading::Verdict,
        );
        assert_eq!(
            reported_status_events(&app),
            vec![AgentStatus::Unknown, AgentStatus::Working]
        );
    }

    #[tokio::test]
    async fn a_delayed_placeholder_cannot_republish_the_capture_after_its_deadline() {
        use crate::api::schema::AgentStatus;
        let (mut app, _, pane_id) =
            app_with_restored_status(crate::pane::unix_now_secs(), AgentStatus::Working);
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Idle,
            crate::events::StatusReading::Provisional,
        );
        let due = app.state.workspaces[0]
            .pane_state(pane_id)
            .unwrap()
            .agent_status_resolution_due_at()
            .unwrap();
        let updates = app
            .state
            .handle_app_event(crate::events::AppEvent::HookMetadataReported {
                pane_id,
                source: "custom:pi".into(),
                agent_label: Some("pi".into()),
                applies_to_source: None,
                title: Some("restoring".into()),
                display_agent: None,
                state_labels: Default::default(),
                clear_title: false,
                clear_display_agent: false,
                clear_state_labels: false,
                seq: None,
                ttl: None,
            });
        assert_eq!(updates.len(), 1);
        assert_ne!(updates[0].previous_presentation, updates[0].presentation);
        app.state.sync_agent_status_clocks_at(due);
        app.emit_pane_state_update(&updates[0]);
        assert_eq!(reported_status_events(&app), vec![AgentStatus::Idle]);
    }

    #[tokio::test]
    async fn ambiguous_terminal_targets_publish_the_captured_statuses() {
        use crate::api::schema::AgentStatus;
        let (mut app, _, pane_id) =
            app_with_restored_status(crate::pane::unix_now_secs(), AgentStatus::Done);
        let other = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        let terminal_id = app.state.workspaces[0].terminal_id(other).unwrap().clone();
        app.state.workspaces[0].tabs[0].panes.insert(
            other,
            crate::pane::PaneState::restored(
                terminal_id,
                AgentStatus::Working,
                SNAPSHOT_AT,
                crate::pane::unix_now_secs(),
            ),
        );
        for id in [pane_id, other] {
            let terminal_id = app.state.workspaces[0].terminal_id(id).unwrap();
            app.state.terminals.get_mut(terminal_id).unwrap().agent_name = Some("reviewer".into());
        }
        let Err(crate::app::terminal_targets::TerminalTargetError::Ambiguous {
            candidates, ..
        }) = app.resolve_terminal_target("reviewer")
        else {
            panic!("two named panes must produce candidates");
        };
        assert_eq!(candidates.len(), 2);
        assert!(candidates
            .iter()
            .any(|candidate| candidate.agent_status == AgentStatus::Done));
        assert!(candidates
            .iter()
            .any(|candidate| candidate.agent_status == AgentStatus::Working));
    }

    #[tokio::test]
    async fn api_pane_info_reports_the_captured_pair_until_classification() {
        let restored_at = crate::pane::unix_now_secs();
        let (mut app, public_pane_id, _pane_id) = app_with_restored_pane(restored_at);

        let pane = requested_pane_info(&mut app, &public_pane_id);

        // The live terminal is Unknown; clients keep the captured working pair.
        assert_eq!(pane["agent_status"], "working");
        assert_eq!(
            pane["agent_status_changed_at"].as_u64(),
            Some(SNAPSHOT_AT),
            "the reported date must date the reported status: {pane}"
        );
    }

    #[tokio::test]
    async fn api_pane_info_inherits_the_snapshot_date_when_detection_confirms_it() {
        let (mut app, public_pane_id, pane_id) =
            app_with_restored_pane(crate::pane::unix_now_secs());
        requested_pane_info(&mut app, &public_pane_id);

        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Working,
            crate::events::StatusReading::Verdict,
        );
        let pane = requested_pane_info(&mut app, &public_pane_id);

        assert_eq!(pane["agent_status"], "working");
        assert_eq!(
            pane["agent_status_changed_at"].as_u64(),
            Some(SNAPSHOT_AT),
            "a confirmed pane has been working since before the restart: {pane}"
        );
    }

    #[tokio::test]
    async fn api_pane_info_dates_a_restored_pane_now_when_detection_disagrees() {
        let (mut app, public_pane_id, pane_id) =
            app_with_restored_pane(crate::pane::unix_now_secs());
        requested_pane_info(&mut app, &public_pane_id);

        let before = crate::pane::unix_now_secs();
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Blocked,
            crate::events::StatusReading::Verdict,
        );
        let pane = requested_pane_info(&mut app, &public_pane_id);

        assert_eq!(pane["agent_status"], "blocked");
        assert!(
            pane["agent_status_changed_at"].as_u64().unwrap() >= before,
            "a pane doing something else changed, and changed now: {pane}"
        );
    }

    #[tokio::test]
    async fn api_pane_info_keeps_the_captured_pair_through_a_matching_placeholder() {
        let restored_at = crate::pane::unix_now_secs();
        let (mut app, public_pane_id, pane_id) = app_with_restored_pane(restored_at);

        // A provisional match leaves the reported captured pair unchanged.
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Working,
            crate::events::StatusReading::Provisional,
        );
        let during = requested_pane_info(&mut app, &public_pane_id);
        assert_eq!(during["agent_status"], "working");
        // The placeholder does not publish another pair.
        assert_eq!(
            during["agent_status_changed_at"].as_u64(),
            Some(SNAPSHOT_AT),
            "an unclassified pane keeps the captured date: {during}"
        );

        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Working,
            crate::events::StatusReading::Verdict,
        );
        let after = requested_pane_info(&mut app, &public_pane_id);

        assert_eq!(after["agent_status"], "working");
        assert_eq!(
            after["agent_status_changed_at"].as_u64(),
            Some(SNAPSHOT_AT),
            "classified as working, the pane has been working since the snapshot: {after}"
        );
    }

    #[tokio::test]
    async fn api_pane_info_keeps_the_captured_date_across_an_unpublished_placeholder() {
        let (mut app, public_pane_id, pane_id) =
            app_with_restored_pane(crate::pane::unix_now_secs());

        // The detector announces a newly recognised agent as Idle before it
        // has classified it. A placeholder settles nothing on its own...
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Idle,
            crate::events::StatusReading::Provisional,
        );
        let placeholder = requested_pane_info(&mut app, &public_pane_id);
        assert_eq!(placeholder["agent_status"], "working");
        assert_eq!(placeholder["agent_status_changed_at"], SNAPSHOT_AT);
        assert!(app.state.workspaces[0]
            .pane_state(app.state.workspaces[0].tabs[0].root_pane)
            .expect("root pane exists")
            .awaits_agent_status_resolution());

        // ...and clients never saw it, so confirming working keeps its date.
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Working,
            crate::events::StatusReading::Verdict,
        );

        let pane = requested_pane_info(&mut app, &public_pane_id);
        assert_eq!(pane["agent_status"], "working");
        assert_eq!(pane["agent_status_changed_at"], SNAPSHOT_AT);
    }

    #[tokio::test]
    async fn api_pane_info_does_not_reuse_a_spent_snapshot_date_after_a_differing_verdict() {
        let (mut app, public_pane_id, pane_id) =
            app_with_restored_pane(crate::pane::unix_now_secs());

        // Classified as idle, which differs from the snapshot's working, so
        // the snapshot's claim is settled and spent even though the pane is
        // reporting what it was already reporting.
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Idle,
            crate::events::StatusReading::Verdict,
        );
        requested_pane_info(&mut app, &public_pane_id);

        let before = crate::pane::unix_now_secs();
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Working,
            crate::events::StatusReading::Verdict,
        );
        let pane = requested_pane_info(&mut app, &public_pane_id);

        assert_eq!(pane["agent_status"], "working");
        assert!(
            pane["agent_status_changed_at"].as_u64().unwrap() >= before,
            "a spent snapshot date must not be minted onto a later transition: {pane}"
        );
    }

    fn report_hook_state(app: &mut App, pane_id: PaneId, state: crate::detect::AgentState) {
        app.state
            .handle_app_event(crate::events::AppEvent::HookStateReported {
                pane_id,
                source: "custom:pi".into(),
                agent_label: "pi".into(),
                state,
                message: None,
                seq: None,
                session_ref: None,
                cancelled: false,
            });
    }

    #[tokio::test]
    async fn api_pane_info_never_dates_two_hook_transitions_alike() {
        let (mut app, public_pane_id, _rx) = app_with_mouse_runtime(b"", 1);
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;

        // An agent that blocks, is answered and blocks again faster than the
        // clock ticks: a client names each transition by its date, so every
        // move must carry a date of its own, later than the one before.
        let mut dates = Vec::new();
        for state in [
            crate::detect::AgentState::Blocked,
            crate::detect::AgentState::Working,
            crate::detect::AgentState::Blocked,
        ] {
            report_hook_state(&mut app, pane_id, state);
            let pane = requested_pane_info(&mut app, &public_pane_id);
            dates.push(pane["agent_status_changed_at"].as_u64().unwrap());
        }

        assert!(
            dates.windows(2).all(|pair| pair[1] > pair[0]),
            "each move needs a later date than the last: {dates:?}"
        );
    }

    /// The `pane.agent_status_changed` payloads published for one pane, read
    /// as JSON the way a subscriber reads them: each status beside the date
    /// it carries.
    fn dated_status_events(app: &App, public_pane_id: &str) -> Vec<(String, Option<u64>)> {
        app.event_hub
            .events_after(0)
            .into_iter()
            .filter(|(_, event)| {
                event.event == crate::api::schema::EventKind::PaneAgentStatusChanged
            })
            .map(|(_, event)| serde_json::to_value(event).unwrap())
            .filter(|event| event["data"]["pane_id"] == public_pane_id)
            .map(|event| {
                (
                    event["data"]["agent_status"].as_str().unwrap().to_string(),
                    event["data"]["agent_status_changed_at"].as_u64(),
                )
            })
            .collect()
    }

    fn publish_hook_state(app: &mut App, pane_id: PaneId, state: AgentState) {
        app.handle_internal_event(crate::events::AppEvent::HookStateReported {
            pane_id,
            source: "custom:pi".into(),
            agent_label: "pi".into(),
            state,
            message: None,
            seq: None,
            session_ref: None,
            cancelled: false,
        });
    }

    #[tokio::test]
    async fn a_status_event_carries_the_date_a_following_pane_read_reports() {
        let (mut app, public_pane_id, _rx) = app_with_mouse_runtime(b"", 1);
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;

        for state in [
            AgentState::Blocked,
            AgentState::Working,
            AgentState::Blocked,
        ] {
            let published = dated_status_events(&app, &public_pane_id).len();
            publish_hook_state(&mut app, pane_id, state);
            let events = dated_status_events(&app, &public_pane_id);
            assert_eq!(events.len(), published + 1, "one move, one event");
            let (status, date) = events.last().unwrap().clone();
            let pane = requested_pane_info(&mut app, &public_pane_id);

            assert_eq!(pane["agent_status"], status.as_str());
            assert!(date.is_some(), "the live event is dated: {events:?}");
            assert_eq!(
                date,
                pane["agent_status_changed_at"].as_u64(),
                "the event names the transition the pane read names: {pane}"
            );
        }
    }

    #[tokio::test]
    async fn status_events_inside_one_clock_tick_carry_strictly_increasing_dates() {
        let (mut app, public_pane_id, _rx) = app_with_mouse_runtime(b"", 1);
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        // Hold the pane's published floor a minute ahead of the clock, as a
        // burst of moves leaves it: no move here can take its date from the
        // clock, so all of them fall inside one tick of the pane's dating.
        let floor = crate::pane::unix_now_secs() + 60;
        app.state.workspaces[0]
            .pane_state_mut(pane_id)
            .unwrap()
            .backdate_agent_status_for_test(floor);

        for state in [
            AgentState::Blocked,
            AgentState::Working,
            AgentState::Blocked,
        ] {
            publish_hook_state(&mut app, pane_id, state);
        }

        assert_eq!(
            dated_status_events(&app, &public_pane_id),
            vec![
                ("blocked".to_string(), Some(floor + 1)),
                ("working".to_string(), Some(floor + 2)),
                ("blocked".to_string(), Some(floor + 3)),
            ]
        );
        assert_eq!(
            requested_pane_info(&mut app, &public_pane_id)["agent_status_changed_at"].as_u64(),
            Some(floor + 3)
        );
    }

    #[tokio::test]
    async fn a_queued_resolution_event_keeps_its_own_date_behind_a_later_move() {
        use crate::api::schema::AgentStatus;
        let (mut app, public_id, pane_id) =
            app_with_restored_status(crate::pane::unix_now_secs() - 600, AgentStatus::Done);
        let due_at = app.state.workspaces[0]
            .pane_state(pane_id)
            .unwrap()
            .agent_status_resolution_due_at()
            .unwrap();
        // The expired window resolves here, but its event waits in the queue
        // until the next publication, which a later classification makes.
        app.state.sync_agent_status_clocks();
        publish_agent_state(
            &mut app,
            pane_id,
            AgentState::Working,
            crate::events::StatusReading::Verdict,
        );

        let events = dated_status_events(&app, &public_id);
        let pane = requested_pane_info(&mut app, &public_id);
        let working_at = pane["agent_status_changed_at"].as_u64();
        assert_eq!(
            events,
            vec![
                ("unknown".to_string(), Some(due_at)),
                ("working".to_string(), working_at),
            ]
        );
        assert!(working_at.unwrap() > due_at);
    }

    #[tokio::test]
    async fn a_kept_presentation_event_carries_the_captured_date_the_pane_read_reports() {
        let (mut app, public_id, pane_id) = app_with_restored_status(
            crate::pane::unix_now_secs(),
            crate::api::schema::AgentStatus::Done,
        );
        app.emit_pane_kept_presentation_changed(0, pane_id);

        assert_eq!(
            dated_status_events(&app, &public_id),
            vec![("done".to_string(), Some(SNAPSHOT_AT))]
        );
        assert_eq!(
            requested_pane_info(&mut app, &public_id)["agent_status_changed_at"],
            SNAPSHOT_AT
        );
    }

    #[tokio::test]
    async fn api_pane_info_dates_a_mid_window_hook_transition_at_the_transition() {
        let restored_at = crate::pane::unix_now_secs();
        let (mut app, public_pane_id, pane_id) = app_with_restored_pane(restored_at);

        // An agent reporting for itself is authoritative, so this is a real
        // move and not the pane settling after a restart.
        let before = crate::pane::unix_now_secs();
        report_hook_state(&mut app, pane_id, crate::detect::AgentState::Blocked);
        let blocked = requested_pane_info(&mut app, &public_pane_id);

        assert_eq!(blocked["agent_status"], "blocked");
        assert!(
            blocked["agent_status_changed_at"].as_u64().unwrap() >= before,
            "a real move dates at the move, never back at the restart: {blocked}"
        );

        // And the snapshot's claim is spent, so working cannot come back
        // wearing a date from before a blocked the client already saw.
        let before_working = crate::pane::unix_now_secs();
        report_hook_state(&mut app, pane_id, crate::detect::AgentState::Working);
        let working = requested_pane_info(&mut app, &public_pane_id);

        assert_eq!(working["agent_status"], "working");
        assert!(
            working["agent_status_changed_at"].as_u64().unwrap() >= before_working,
            "a status seen to change cannot inherit an age from across that change: {working}"
        );
    }

    #[tokio::test]
    async fn api_pane_info_lets_a_confirming_hook_report_settle_the_window() {
        let restored_at = crate::pane::unix_now_secs();
        let (mut app, public_pane_id, pane_id) = app_with_restored_pane(restored_at);
        // The pane already reads as idle, and the agent reports idle. Nothing
        // moves, but the agent has spoken about its own status, and that is a
        // statement about the pane whether or not it changes the value.
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Idle,
            crate::events::StatusReading::Provisional,
        );
        requested_pane_info(&mut app, &public_pane_id);

        report_hook_state(&mut app, pane_id, crate::detect::AgentState::Idle);
        let idle = requested_pane_info(&mut app, &public_pane_id);
        assert_eq!(idle["agent_status"], "idle");

        // Idle is not what the session recorded, so the claim is spent and a
        // later working cannot reach back across the idle the client just saw.
        let before = crate::pane::unix_now_secs();
        report_hook_state(&mut app, pane_id, crate::detect::AgentState::Working);
        let working = requested_pane_info(&mut app, &public_pane_id);

        assert_eq!(working["agent_status"], "working");
        assert!(
            working["agent_status_changed_at"].as_u64().unwrap() >= before,
            "a confirming report is still a verdict and must spend the claim: {working}"
        );
    }

    #[tokio::test]
    async fn api_pane_info_survives_a_title_update_with_its_age_intact() {
        let restored_at = crate::pane::unix_now_secs();
        let (mut app, public_pane_id, pane_id) = app_with_restored_pane(restored_at);

        // Give the pane an agent without settling anything and without
        // reporting a status other than the one the session recorded, so this
        // stays a test about the title.
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Working,
            crate::events::StatusReading::Provisional,
        );

        // A title says nothing about status. It must not settle the window,
        // and it must not move the date either.
        app.state
            .handle_app_event(crate::events::AppEvent::HookMetadataReported {
                pane_id,
                source: "custom:pi".into(),
                agent_label: Some("pi".into()),
                applies_to_source: None,
                title: Some("Refactor auth".into()),
                display_agent: None,
                state_labels: Default::default(),
                clear_title: false,
                clear_display_agent: false,
                clear_state_labels: false,
                seq: None,
                ttl: None,
            });
        let titled = requested_pane_info(&mut app, &public_pane_id);
        assert_eq!(titled["title"], "Refactor auth");
        // Neither the placeholder nor its title changes the captured pair.
        assert_eq!(
            titled["agent_status_changed_at"].as_u64(),
            Some(SNAPSHOT_AT),
            "a title update must not stamp the status clock: {titled}"
        );

        // And the age is still there to be recovered when the pane is really
        // classified.
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Working,
            crate::events::StatusReading::Verdict,
        );
        let pane = requested_pane_info(&mut app, &public_pane_id);

        assert_eq!(pane["agent_status"], "working");
        assert_eq!(
            pane["agent_status_changed_at"].as_u64(),
            Some(SNAPSHOT_AT),
            "a title update must not cost the pane its age: {pane}"
        );
    }

    #[tokio::test]
    async fn api_pane_info_will_not_claim_an_age_across_an_authority_clear_fallback() {
        let (mut app, public_pane_id, pane_id) =
            app_with_restored_pane(crate::pane::unix_now_secs());

        // A hook takes authority and says working, then hands it back. The
        // pane falls back to idle, which happens to be what the session
        // recorded — but working was on the wire in between.
        report_hook_state(&mut app, pane_id, crate::detect::AgentState::Working);
        let working = requested_pane_info(&mut app, &public_pane_id);
        assert_eq!(working["agent_status"], "working");

        let before = crate::pane::unix_now_secs();
        app.state
            .handle_app_event(crate::events::AppEvent::HookAuthorityCleared {
                pane_id,
                source: Some("custom:pi".into()),
                seq: None,
            });

        let pane = requested_pane_info(&mut app, &public_pane_id);
        assert!(
            pane["agent_status_changed_at"].as_u64().unwrap() >= before,
            "a fallback cannot claim an age reaching back across the working \
             the client just read: {pane}"
        );
    }

    #[tokio::test]
    async fn api_pane_info_dates_a_seen_driven_move_at_the_moment_it_happens() {
        let restored_at = crate::pane::unix_now_secs();
        // Only the snapshot can supply an unread completion during startup.
        let (mut app, public_pane_id, pane_id) =
            app_with_restored_status(restored_at, crate::api::schema::AgentStatus::Done);
        app.state.active = Some(0);
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Working,
            crate::events::StatusReading::Provisional,
        );
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Idle,
            crate::events::StatusReading::Provisional,
        );
        let done = requested_pane_info(&mut app, &public_pane_id);
        assert_eq!(done["agent_status"], "done");
        assert_eq!(done["agent_status_changed_at"], SNAPSHOT_AT);

        // Being seen at the desk turns Done into Idle. That is not a statement
        // about the agent, but it is the pane moving.
        let before = crate::pane::unix_now_secs();
        assert!(app.state.mark_active_tab_seen());

        let pane = requested_pane_info(&mut app, &public_pane_id);
        assert_eq!(pane["agent_status"], "idle");
        assert!(
            pane["agent_status_changed_at"].as_u64().unwrap() >= before,
            "a seen-driven move dates at the move, not at the restart: {pane}"
        );
        assert!(
            !app.state.workspaces[0]
                .pane_state(app.state.workspaces[0].tabs[0].root_pane)
                .expect("root pane exists")
                .awaits_agent_status_resolution(),
            "movement settles the window like any other movement"
        );
    }

    #[tokio::test]
    async fn api_pane_info_resolves_a_silent_pane_when_its_window_runs_out() {
        // Restored far enough in the past that the window is already due, as
        // it would be for a hook-driven agent that never reports and that the
        // detector never classifies.
        let restored_at = crate::pane::unix_now_secs() - 600;
        let (mut app, public_pane_id, _pane_id) = app_with_restored_pane(restored_at);
        let due_at = app.state.workspaces[0]
            .pane_state(app.state.workspaces[0].tabs[0].root_pane)
            .expect("root pane exists")
            .agent_status_resolution_due_at()
            .expect("an unresolved pane has a deadline");

        // The scheduled work the event loops run, not a client request.
        app.resolve_due_agent_status_windows(std::time::Instant::now());

        let pane = requested_pane_info(&mut app, &public_pane_id);
        assert_eq!(pane["agent_status"], "unknown");
        assert_eq!(
            pane["agent_status_changed_at"].as_u64(),
            Some(due_at),
            "an expired window dates at its deadline, not at whoever noticed: {pane}"
        );
        assert!(!app.state.workspaces[0]
            .pane_state(app.state.workspaces[0].tabs[0].root_pane)
            .expect("root pane exists")
            .awaits_agent_status_resolution());
    }

    #[tokio::test]
    async fn api_pane_info_does_not_reuse_the_snapshot_date_after_a_failed_resume() {
        let (mut app, public_pane_id, pane_id) =
            app_with_restored_pane(crate::pane::unix_now_secs());
        let terminal_id = app.state.workspaces[0]
            .pane_state(pane_id)
            .expect("root pane exists")
            .attached_terminal_id
            .clone();

        // A deferred resume that fails to start a shell drops the pane's agent
        // identity, which is the same path a respawn takes.
        app.state.clear_agent_identity_after_respawn(&terminal_id);
        let before = crate::pane::unix_now_secs();
        publish_agent_state(
            &mut app,
            pane_id,
            crate::detect::AgentState::Working,
            crate::events::StatusReading::Verdict,
        );
        let pane = requested_pane_info(&mut app, &public_pane_id);

        assert_eq!(pane["agent_status"], "working");
        assert!(
            pane["agent_status_changed_at"].as_u64().unwrap() >= before,
            "the agent that snapshot belonged to never came back: {pane}"
        );
    }

    #[tokio::test]
    async fn api_pane_info_exposes_live_mouse_tracking_as_a_boolean() {
        for (ansi, expected) in [(&b"\x1b[?1000h\x1b[?1006h"[..], true), (&b""[..], false)] {
            let (mut app, pane_id, _rx) = app_with_mouse_runtime(ansi, 1);

            let response: serde_json::Value =
                serde_json::from_str(&app.handle_pane_get("req".into(), PaneTarget { pane_id }))
                    .unwrap();

            assert_eq!(response["result"]["pane"]["mouse_tracking"], expected);
        }
    }

    #[tokio::test]
    async fn api_pane_info_exposes_live_alternate_screen_as_a_boolean() {
        let (mut app, pane_id, _rx) = app_with_mouse_runtime(b"", 1);
        let internal_pane_id = app.state.workspaces[0].tabs[0].root_pane;

        for (ansi, expected) in [(&b"\x1b[?1049h"[..], true), (&b"\x1b[?1049l"[..], false)] {
            app.state
                .runtime_for_pane_in_workspace(&app.terminal_runtimes, 0, internal_pane_id)
                .expect("runtime")
                .test_process_pty_bytes(ansi);

            let response: serde_json::Value = serde_json::from_str(&app.handle_pane_get(
                "req".into(),
                PaneTarget {
                    pane_id: pane_id.clone(),
                },
            ))
            .unwrap();

            assert_eq!(response["result"]["pane"]["alternate_screen"], expected);
        }
    }

    #[tokio::test]
    async fn api_alternate_screen_is_present_in_pane_list_and_subscription_snapshot() {
        let (mut app, pane_id, _rx) = app_with_mouse_runtime(b"", 1);

        let list: serde_json::Value =
            serde_json::from_str(&app.handle_pane_list("list".into(), PaneListParams::default()))
                .unwrap();
        assert_eq!(list["result"]["panes"][0]["alternate_screen"], false);

        let (ws_idx, internal_pane_id) = app.parse_pane_id(&pane_id).expect("pane id");
        let pane = app.pane_info(ws_idx, internal_pane_id).expect("pane info");
        let snapshot = serde_json::to_value(EventEnvelope {
            event: EventKind::PaneCreated,
            data: EventData::PaneCreated { pane },
        })
        .unwrap();
        assert_eq!(snapshot["data"]["pane"]["alternate_screen"], false);
    }

    #[tokio::test]
    async fn api_pane_send_keys_accepts_control_navigation_chords() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(4);

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendKeys(PaneSendKeysParams {
                pane_id,
                keys: vec![
                    "ctrl+h".into(),
                    "ctrl+j".into(),
                    "ctrl+k".into(),
                    "ctrl+l".into(),
                ],
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert_eq!(success.result, ResponseResult::Ok {});
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from(vec![0x08]));
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from(vec![0x0a]));
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from(vec![0x0b]));
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from(vec![0x0c]));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_send_keys_encodes_shift_tab_as_backtab() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(1);

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendKeys(PaneSendKeysParams {
                pane_id,
                keys: vec!["shift+tab".into()],
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.result, ResponseResult::Ok {});
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from_static(b"\x1b[Z"));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_clear_pane_mutates_endpoint_owned_history() {
        let (mut app, public_pane_id, pane_id) = app_with_scrollback_runtime();
        let request = crate::api::schema::Request {
            id: "clear".into(),
            method: crate::api::schema::Method::PaneClear(PaneTarget {
                pane_id: public_pane_id,
            }),
        };
        assert!(crate::api::request_changes_ui(&request));
        let response = app.handle_api_request(request);
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.result, ResponseResult::Ok {});
        let runtime = app
            .state
            .runtime_for_pane_in_workspace(&app.terminal_runtimes, 0, pane_id)
            .unwrap();
        assert_eq!(runtime.scroll_metrics().unwrap().max_offset_from_bottom, 0);
    }

    #[tokio::test]
    async fn api_pane_terminal_target_read_accepts_terminal_id() {
        let (mut app, public_pane_id, pane_id) = app_with_scrollback_runtime();
        let terminal_id = app.state.workspaces[0]
            .terminal_id(pane_id)
            .expect("terminal id")
            .to_string();

        let read = pane_read_result(&app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneRead(offset_read_params(
                terminal_id,
                ReadSource::Recent,
                40,
                None,
            )),
        }));

        assert_eq!(read.pane_id, public_pane_id);
        assert!(read.text.contains("line 00") && read.text.contains("line 19"));
    }

    #[tokio::test]
    async fn api_pane_read_preserves_osc8_hyperlinks_in_ansi_formats() {
        for terminator in ["\x07", "\x1b\\"] {
            let (mut app, public_pane_id) = app_with_test_workspace();
            let pane_id = app.state.workspaces[0].tabs[0].root_pane;
            let input =
                format!("\x1b]8;;https://example.com{terminator}docs\x1b]8;;{terminator}\r\n");
            let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                40,
                5,
                100_000,
                input.as_bytes(),
            );
            app.state.insert_test_runtime(pane_id, runtime);
            for source in [
                ReadSource::Visible,
                ReadSource::Recent,
                ReadSource::RecentUnwrapped,
            ] {
                let mut params = offset_read_params(public_pane_id.clone(), source, 10, None);
                let plain = pane_read_result(&app.handle_pane_read("text".into(), params.clone()));
                assert_eq!(plain.text.trim_end(), "docs");
                params.format = ReadFormat::Ansi;
                let response = app.handle_pane_read("ansi".into(), params);
                // The JSON-escaped form must carry the same OSC payload.
                assert!(response.contains(r"\u001b]8;;https://example.com"));
                let read = pane_read_result(&response);
                assert_eq!(
                    read.text, "\x1b]8;;https://example.com\x1b\\docs\x1b]8;;\x1b\\",
                    "{source:?} {terminator:?}"
                );
                assert_eq!(read.cols, Some(40));
                assert_eq!(read.truncated, plain.truncated);
                assert_eq!(read.effective_offset, plain.effective_offset);
                assert_eq!(read.has_more, plain.has_more);
            }
        }
    }

    #[tokio::test]
    async fn api_pane_read_osc8_preserves_cell_runs_styles_and_unicode() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let input = concat!(
            "pre \x1b]8;id=first;https://example.com/a?x=1&y=2\x1b\\",
            "\x1b[1;31mA界e\u{301}\x1b[0m",
            "\x1b]8;;https://example.org\x07B\x1b]8;;\x07 tail",
        );
        let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
            40,
            5,
            100_000,
            input.as_bytes(),
        );
        app.state.insert_test_runtime(pane_id, runtime);
        let mut params = offset_read_params(public_pane_id, ReadSource::Recent, 10, None);
        params.format = ReadFormat::Ansi;
        let read = pane_read_result(&app.handle_pane_read("req".into(), params));
        assert!(read.text.contains("\x1b[1m"), "{:?}", read.text);
        assert!(read.text.contains("\x1b[38;5;1m"), "{:?}", read.text);
        assert_eq!(read.text.matches("\x1b]8;;\x1b\\").count(), 2);

        // Reparse the actual API response through the terminal consumer:
        // wide-cell spacers and combining characters must not shift links.
        let mut replay = crate::ghostty::Terminal::new(40, 5, 0).unwrap();
        replay.write(read.text.as_bytes());
        assert_eq!(
            replay.read_text_viewport((0, 0), (39, 0), false).unwrap(),
            "pre A界e\u{301}B tail"
        );
        for col in 0..14 {
            let expected = match col {
                4..=7 => Some("https://example.com/a?x=1&y=2"),
                8 => Some("https://example.org"),
                _ => None,
            };
            assert_eq!(
                replay.viewport_hyperlink_uri(col, 0).unwrap().as_deref(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn api_pane_read_osc8_closes_before_blank_gaps_and_at_read_boundary() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
            40, 5, 100_000,
            b"\x1b]8;;https://example.com\x1b\\a\x1b]8;;\x1b\\\x1b[3Cb\r\n\x1b]8;;https://example.org\x1b\\last",
        );
        app.state.insert_test_runtime(pane_id, runtime);
        let mut params = offset_read_params(public_pane_id, ReadSource::Recent, 10, None);
        params.format = ReadFormat::Ansi;
        let read = pane_read_result(&app.handle_pane_read("req".into(), params));
        assert_eq!(
            read.text,
            concat!(
                "\x1b]8;;https://example.com\x1b\\a\x1b]8;;\x1b\\   b\r\n",
                "\x1b]8;;https://example.org\x1b\\last\x1b]8;;\x1b\\",
            )
        );
    }

    #[tokio::test]
    async fn api_pane_read_osc8_keeps_wrap_offset_and_truncation_semantics() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let input = format!(
            "\x1b]8;;https://example.com\x1b\\{}\r\n\r\nlast",
            "abcdefghij".repeat(9)
        );
        let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
            10,
            3,
            100_000,
            input.as_bytes(),
        );
        app.state.insert_test_runtime(pane_id, runtime);
        for source in [ReadSource::Recent, ReadSource::RecentUnwrapped] {
            for offset in [None, Some(0), Some(1), Some(3), Some(100)] {
                for lines in [2, 20] {
                    let mut params =
                        offset_read_params(public_pane_id.clone(), source, lines, offset);
                    let plain =
                        pane_read_result(&app.handle_pane_read("text".into(), params.clone()));
                    params.format = ReadFormat::Ansi;
                    let read = pane_read_result(&app.handle_pane_read("ansi".into(), params));
                    let visible = crate::pane::strip_ansi(&read.text).replace('\r', "");
                    assert_eq!(
                        visible.trim_end_matches('\n'),
                        plain.text.trim_end_matches('\n')
                    );
                    assert_eq!(read.cols, Some(10));
                    assert_eq!(read.truncated, plain.truncated);
                    assert_eq!(read.effective_offset, plain.effective_offset);
                    assert_eq!(read.has_more, plain.has_more);
                    assert!(read.text.contains("\x1b]8;;https://example.com\x1b\\"));
                    for line in read.text.lines() {
                        let mut active = false;
                        for osc in line.split("\x1b]8;;").skip(1) {
                            let (uri, _) = osc.split_once("\x1b\\").unwrap();
                            assert_ne!(active, !uri.is_empty(), "unbalanced link: {line:?}");
                            active = !uri.is_empty();
                        }
                        assert!(!active, "link leaked past line: {line:?}");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn api_pane_read_osc8_survives_scrollback_pages_and_stitched_spans() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let mut input = String::from("\x1b]8;;https://example.com\x1b\\");
        for row in 0..400 {
            if row > 0 {
                input.push_str("\r\n");
            }
            input.push_str(&format!("line {row:03}"));
        }
        let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
            80,
            5,
            1_000_000,
            input.as_bytes(),
        );
        app.state.insert_test_runtime(pane_id, runtime);
        let mut params = offset_read_params(public_pane_id.clone(), ReadSource::Recent, 1000, None);
        params.format = ReadFormat::Ansi;
        let read = pane_read_result(&app.handle_pane_read("all".into(), params));
        assert_eq!(
            read.text
                .matches("\x1b]8;;https://example.com\x1b\\")
                .count(),
            400
        );
        assert_eq!(read.text.matches("\x1b]8;;\x1b\\").count(), 400);
        for (row, line) in read.text.lines().enumerate() {
            assert_eq!(
                line,
                format!("\x1b]8;;https://example.com\x1b\\line {row:03}\x1b]8;;\x1b\\")
            );
        }
        let mut params = offset_read_params(public_pane_id, ReadSource::RecentUnwrapped, 10, None);
        params.span = Some(crate::api::schema::ReadSpan {
            min_lines: 25,
            max_lines: 40,
        });
        let plain = pane_read_result(&app.handle_pane_read("span-text".into(), params.clone()));
        params.format = ReadFormat::Ansi;
        let read = pane_read_result(&app.handle_pane_read("span-ansi".into(), params));
        assert_eq!(crate::pane::strip_ansi(&read.text), plain.text);
        assert_eq!(
            read.text
                .matches("\x1b]8;;https://example.com\x1b\\")
                .count(),
            plain.text.lines().count()
        );
        assert_eq!(read.cols, plain.cols);
        assert_eq!(read.truncated, plain.truncated);
        assert_eq!(read.effective_offset, plain.effective_offset);
        assert_eq!(read.has_more, plain.has_more);
    }

    #[tokio::test]
    async fn api_pane_read_osc8_rejects_unsafe_empty_and_oversized_targets() {
        for uri in [
            String::new(),
            "x".repeat(4097),
            "https://example.com/\u{7f}bad".into(),
            "https://example.com/\u{80}bad".into(),
            "https://example.com/\u{9c}bad".into(),
            "https://example.com/\u{9f}bad".into(),
        ] {
            let (mut app, public_pane_id) = app_with_test_workspace();
            let pane_id = app.state.workspaces[0].tabs[0].root_pane;
            let input = format!(
                "\x1b]8;;https://example.org\x1b\\ok\x1b]8;;\x1b\\\x1b]8;;{uri}\x1b\\label"
            );
            let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                40,
                5,
                100_000,
                input.as_bytes(),
            );
            app.state.insert_test_runtime(pane_id, runtime);
            let mut params = offset_read_params(public_pane_id, ReadSource::Recent, 10, None);
            params.format = ReadFormat::Ansi;
            let read = pane_read_result(&app.handle_pane_read("req".into(), params));
            assert_eq!(
                read.text, "\x1b]8;;https://example.org\x1b\\ok\x1b]8;;\x1b\\label",
                "URI: {uri:?}"
            );
        }
    }

    #[tokio::test]
    async fn api_pane_read_offset_pages_walk_scrollback() {
        let (mut app, public_pane_id, _pane) = app_with_offset_read_runtime();

        let page = pane_read_result(&app.handle_pane_read(
            "req".into(),
            offset_read_params(public_pane_id.clone(), ReadSource::Recent, 10, Some(10)),
        ));
        assert_eq!(page.effective_offset, Some(10));
        assert_eq!(page.has_more, Some(true));
        assert!(page.text.contains("line 11") && page.text.contains("line 20"));
        assert!(!page.text.contains("line 10") && !page.text.contains("line 21"));

        // 31 content rows and a 10-row window put the top page at offset
        // 21; overshooting clamps there and has_more flips off.
        let top = pane_read_result(&app.handle_pane_read(
            "req".into(),
            offset_read_params(public_pane_id.clone(), ReadSource::Recent, 10, Some(500)),
        ));
        assert_eq!(top.effective_offset, Some(21));
        assert_eq!(top.has_more, Some(false));
        assert!(top.text.contains("line 00") && top.text.contains("line 09"));
        assert!(!top.text.contains("line 10"));

        let below_top = pane_read_result(&app.handle_pane_read(
            "req".into(),
            offset_read_params(public_pane_id, ReadSource::Recent, 10, Some(20)),
        ));
        assert_eq!(below_top.has_more, Some(true));
    }

    #[tokio::test]
    async fn api_pane_read_reports_current_column_width_after_resize() {
        let (mut app, public_pane_id, pane_id) = app_with_offset_read_runtime();
        for cols in [20, 73] {
            app.lookup_runtime(0, pane_id)
                .expect("pane runtime")
                .0
                .resize(5, cols, 0, 0);
            for source in [ReadSource::Recent, ReadSource::RecentUnwrapped] {
                for offset in [None, Some(0), Some(10)] {
                    let response: serde_json::Value = serde_json::from_str(&app.handle_pane_read(
                        "width".into(),
                        offset_read_params(public_pane_id.clone(), source, 10, offset),
                    ))
                    .unwrap();
                    assert_eq!(response["result"]["read"]["cols"], cols);
                }
            }
        }
    }

    #[tokio::test]
    async fn api_pane_read_offset_preserves_truncation_with_blank_screen_rows() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
            80,
            40,
            100_000,
            b"first\r\nsecond\r\n> ",
        );
        app.state.insert_test_runtime(pane_id, runtime);

        for source in [ReadSource::Recent, ReadSource::RecentUnwrapped] {
            for format in [ReadFormat::Text, ReadFormat::Ansi] {
                for (lines, truncated) in [(10, true), (60, false)] {
                    let mut params =
                        offset_read_params(public_pane_id.clone(), source, lines, None);
                    params.format = format;
                    let omitted =
                        pane_read_result(&app.handle_pane_read("legacy".into(), params.clone()));
                    params.offset_from_bottom = Some(0);
                    let zero = pane_read_result(&app.handle_pane_read("offset".into(), params));

                    assert_eq!(omitted.truncated, truncated);
                    assert_eq!(zero.text, omitted.text);
                    assert_eq!(zero.has_more, Some(false));
                    assert_eq!(zero.truncated, omitted.truncated, "{source:?} {format:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn api_pane_read_offset_zero_and_omitted_match_legacy_reads() {
        let (mut app, public_pane_id, _pane) = app_with_offset_read_runtime();

        // A request without the field parses as no offset, so pre-change
        // clients keep today's wire shape end to end.
        let parsed: PaneReadParams = serde_json::from_value(serde_json::json!({
            "pane_id": public_pane_id.clone(),
            "source": "recent",
            "lines": 10,
        }))
        .unwrap();
        assert_eq!(parsed.offset_from_bottom, None);
        let omitted_raw = app.handle_pane_read("req".into(), parsed);
        assert!(
            !omitted_raw.contains("effective_offset") && !omitted_raw.contains("has_more"),
            "offset-free responses must keep the pre-change shape: {omitted_raw}"
        );

        for source in [ReadSource::Recent, ReadSource::RecentUnwrapped] {
            let omitted = pane_read_result(&app.handle_pane_read(
                "req".into(),
                offset_read_params(public_pane_id.clone(), source, 10, None),
            ));
            let zero = pane_read_result(&app.handle_pane_read(
                "req".into(),
                offset_read_params(public_pane_id.clone(), source, 10, Some(0)),
            ));
            assert_eq!(zero.text, omitted.text);
            assert_eq!(zero.effective_offset, Some(0));
            assert_eq!(zero.has_more, Some(true));
            assert_eq!(omitted.effective_offset, None);
            assert_eq!(omitted.has_more, None);
        }
    }

    #[tokio::test]
    async fn api_pane_read_offset_counts_logical_lines_for_unwrapped() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        // Physical rows: 0..=2 wrapped alpha, 3 beta, 4..=5 wrapped gamma,
        // 6 delta.
        let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
            10,
            4,
            100_000,
            b"alpha-0123456789-alpha\r\nbeta\r\ngamma-0123456789\r\ndelta",
        );
        app.state.insert_test_runtime(pane_id, runtime);

        // Two logical lines up skips delta and the whole soft-wrapped
        // gamma line; the wrapped source counts the same offset in
        // physical rows and lands lower.
        let logical = pane_read_result(&app.handle_pane_read(
            "req".into(),
            offset_read_params(
                public_pane_id.clone(),
                ReadSource::RecentUnwrapped,
                2,
                Some(2),
            ),
        ));
        assert_eq!(logical.text, "ha\nbeta");
        assert_eq!(logical.effective_offset, Some(2));
        let physical = pane_read_result(&app.handle_pane_read(
            "req".into(),
            offset_read_params(public_pane_id, ReadSource::Recent, 2, Some(2)),
        ));
        assert_eq!(physical.text, "beta\ngamma-0123\n");
    }

    #[tokio::test]
    async fn api_pane_read_offset_windows_drift_while_content_appends() {
        let (mut app, public_pane_id, pane_id) = app_with_offset_read_runtime();

        let before = pane_read_result(&app.handle_pane_read(
            "req".into(),
            offset_read_params(public_pane_id.clone(), ReadSource::Recent, 5, Some(5)),
        ));
        assert!(before.text.contains("line 21") && before.text.contains("line 25"));

        let runtime = app
            .state
            .runtime_for_pane_in_workspace(&app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(b"\r\nline 30\r\nline 31\r\nline 32\r\n> ");

        // The window stays bottom-anchored, so the same offset lands four
        // rows lower after the append; paging clients must anchor-merge
        // overlapping pages instead of assuming stable windows.
        let after = pane_read_result(&app.handle_pane_read(
            "req".into(),
            offset_read_params(public_pane_id, ReadSource::Recent, 5, Some(5)),
        ));
        assert!(after.text.contains("line 25") && after.text.contains("line 29"));
        assert!(!after.text.contains("line 21"));
        assert_ne!(before.text, after.text);
    }

    #[tokio::test]
    async fn api_pane_read_offset_rejects_non_recent_sources() {
        let (mut app, public_pane_id, _pane) = app_with_offset_read_runtime();
        for source in [ReadSource::Visible, ReadSource::Detection] {
            let response = app.handle_pane_read(
                "req".into(),
                offset_read_params(public_pane_id.clone(), source, 10, Some(1)),
            );
            assert_eq!(metadata_error_code(&response), "invalid_request");
        }
    }

    #[tokio::test]
    async fn api_pane_get_exposes_scroll_metrics() {
        let (mut app, public_pane_id, pane_id) = app_with_scrollback_runtime();
        let runtime = app
            .state
            .runtime_for_pane_in_workspace(&app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.scroll_up(3);

        let response = app.handle_pane_get(
            "req".into(),
            PaneTarget {
                pane_id: public_pane_id,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneInfo { pane } = success.result else {
            panic!("expected pane info response");
        };
        let scroll = pane.scroll.expect("scroll metrics");
        assert_eq!(scroll.offset_from_bottom, 3);
        assert!(scroll.max_offset_from_bottom >= scroll.offset_from_bottom);
        assert_eq!(scroll.viewport_rows, 5);
    }

    #[tokio::test]
    async fn api_pane_scroll_sets_and_clamps_endpoint_owned_history() {
        let (mut app, public_pane_id, pane_id) = app_with_scrollback_runtime();
        let runtime = app
            .state
            .runtime_for_pane_in_workspace(&app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        let max_offset = runtime
            .scroll_metrics()
            .expect("scroll metrics")
            .max_offset_from_bottom;

        let response = app.handle_pane_scroll(
            "req".into(),
            PaneScrollParams {
                pane_id: public_pane_id,
                offset_from_bottom: u64::MAX,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneInfo { pane } = success.result else {
            panic!("expected pane info response");
        };
        assert_eq!(
            pane.scroll.expect("scroll metrics").offset_from_bottom,
            max_offset as u64
        );
    }

    #[tokio::test]
    async fn api_pane_selection_read_uses_endpoint_terminal_text() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        app.state.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                20,
                5,
                1000,
                b"hello world",
            ),
        );

        let runtime = app
            .state
            .runtime_for_pane_in_workspace(&app.terminal_runtimes, 0, pane_id)
            .unwrap();
        let revision = runtime.content_seq();
        runtime.test_process_pty_bytes(b"\r\nagent is still working");
        assert_ne!(runtime.content_seq(), revision);
        let mut params = PaneSelectionReadParams {
            pane_id: public_pane_id.clone(),
            anchor: crate::api::schema::PaneTextPoint { row: 0, col: 0 },
            cursor: crate::api::schema::PaneTextPoint { row: 0, col: 4 },
            content_revision: Some(revision),
        };
        assert_eq!(
            app.pane_selection_text(&params).unwrap_err().0,
            "stale_content"
        );
        params.content_revision = None;
        let response = app.handle_pane_selection_read("req".into(), params);

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(
            success.result,
            ResponseResult::PaneSelection {
                pane_id: public_pane_id,
                text: "hello".into(),
            }
        );
    }

    #[tokio::test]
    async fn api_copy_motion_uses_endpoint_terminal_word_semantics() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        app.state.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                20,
                5,
                1000,
                b"hello world",
            ),
        );

        let response = app.handle_pane_copy_motion(
            "req".into(),
            PaneCopyMotionParams {
                pane_id: public_pane_id.clone(),
                cursor: crate::api::schema::PaneTextPoint { row: 0, col: 0 },
                motion: PaneCopyMotion::NextWordStart,
                content_revision: None,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(
            success.result,
            ResponseResult::PaneCopyMotion {
                pane_id: public_pane_id,
                cursor: crate::api::schema::PaneTextPoint { row: 0, col: 6 },
                content_revision: 0,
            }
        );
    }

    #[tokio::test]
    async fn api_paragraph_motion_preserves_the_copy_cursor_column() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        app.state.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                20,
                5,
                1000,
                b"one\r\n\r\nthree",
            ),
        );
        let response = app.handle_pane_copy_motion(
            "req".into(),
            PaneCopyMotionParams {
                pane_id: public_pane_id.clone(),
                cursor: PaneTextPoint { row: 0, col: 2 },
                motion: PaneCopyMotion::NextParagraph,
                content_revision: None,
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(
            success.result,
            ResponseResult::PaneCopyMotion {
                pane_id: public_pane_id,
                cursor: PaneTextPoint { row: 1, col: 2 },
                content_revision: 0,
            }
        );
    }

    #[tokio::test]
    async fn api_copy_search_uses_endpoint_terminal_matches_and_wraps() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        app.state.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                20,
                5,
                1000,
                b"alpha beta alpha",
            ),
        );

        let content_revision = app
            .state
            .runtime_for_pane_in_workspace(&app.terminal_runtimes, 0, pane_id)
            .expect("runtime")
            .content_seq();
        let response = app.handle_pane_copy_search(
            "req".into(),
            PaneCopySearchParams {
                pane_id: public_pane_id.clone(),
                query: "alpha".into(),
                direction: PaneCopySearchDirection::Forward,
                cursor: PaneTextPoint { row: 0, col: 0 },
                content_revision,
                previous: None,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneCopySearch {
            pane_id,
            matches,
            current,
            total,
            current_global,
            ..
        } = success.result
        else {
            panic!("expected copy search response");
        };
        assert_eq!(pane_id, public_pane_id);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].start, PaneTextPoint { row: 0, col: 0 });
        assert_eq!(matches[1].start, PaneTextPoint { row: 0, col: 11 });
        assert_eq!(current, Some(1));
        assert_eq!(current_global, Some(1));
        assert_eq!(total, 2);
    }

    #[tokio::test]
    async fn api_copy_search_bounds_returned_matches_but_keeps_exact_total() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let text = "a ".repeat(1500);
        app.state.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                200,
                20,
                4000,
                text.as_bytes(),
            ),
        );
        let content_revision = app
            .state
            .runtime_for_pane_in_workspace(&app.terminal_runtimes, 0, pane_id)
            .expect("runtime")
            .content_seq();

        let response = app.handle_pane_copy_search(
            "req".into(),
            PaneCopySearchParams {
                pane_id: public_pane_id,
                query: "a".into(),
                direction: PaneCopySearchDirection::Forward,
                cursor: PaneTextPoint { row: 0, col: 0 },
                content_revision,
                previous: None,
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneCopySearch { matches, total, .. } = success.result else {
            panic!("expected copy search response");
        };
        assert_eq!(total, 1500);
        assert_eq!(matches.len(), 1024);
    }

    #[tokio::test]
    async fn api_copy_search_rejects_stale_content_revision() {
        let (mut app, public_pane_id) = app_with_test_workspace();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        app.state.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                20,
                5,
                1000,
                b"alpha beta",
            ),
        );
        let response = app.handle_pane_copy_search(
            "req".into(),
            PaneCopySearchParams {
                pane_id: public_pane_id,
                query: "alpha".into(),
                direction: PaneCopySearchDirection::Forward,
                cursor: PaneTextPoint { row: 0, col: 0 },
                content_revision: 2,
                previous: None,
            },
        );
        assert!(response.contains("stale_content"));
    }

    #[tokio::test]
    async fn api_edit_scrollback_rejects_a_pane_that_is_no_longer_focused() {
        let (mut app, public_pane_id, _pane_id) = app_with_scrollback_runtime();
        app.state.active = None;

        let response = app.handle_pane_edit_scrollback(
            "req".into(),
            PaneEditScrollbackParams {
                pane_id: public_pane_id,
                line: None,
            },
        );

        assert_eq!(metadata_error_code(&response), "stale_pane_target");
        assert!(app.overlay_panes.is_empty());
    }

    /// Opens the focused pane's scrollback in an editor that records its own
    /// argv, and returns the recorded arguments with the dump's line count.
    async fn edit_scrollback_editor_argv(line: Option<u64>) -> (Vec<String>, usize) {
        let (mut app, public_pane_id, pane_id) = app_with_scrollback_runtime();
        app.state.active = Some(0);
        let dump_lines = app
            .state
            .runtime_for_pane_in_workspace(&app.terminal_runtimes, 0, pane_id)
            .expect("pane runtime")
            .recent_unwrapped_text_snapshot(usize::MAX)
            .text
            .lines()
            .count();
        let recorded = std::env::temp_dir().join(format!(
            "herdr-edit-scrollback-argv-{}-{}",
            std::process::id(),
            line.map_or_else(|| "none".to_string(), |line| line.to_string())
        ));
        let _ = std::fs::remove_file(&recorded);
        #[cfg(unix)]
        let editor = format!(
            "sh -c 'printf \"%s\\n\" \"$@\" > {}.tmp && mv {}.tmp {}' sh",
            recorded.display(),
            recorded.display(),
            recorded.display()
        );
        #[cfg(windows)]
        let script = recorded.with_extension("cmd");
        #[cfg(windows)]
        let editor = {
            let recorded = recorded.display();
            let lines = [
                "@echo off".to_string(),
                format!("type nul > \"{recorded}.tmp\""),
                ":next".to_string(),
                "if \"%~1\"==\"\" goto done".to_string(),
                format!(">> \"{recorded}.tmp\" echo(%~1"),
                "shift".to_string(),
                "goto next".to_string(),
                ":done".to_string(),
                format!("move /y \"{recorded}.tmp\" \"{recorded}\" > nul"),
            ];
            std::fs::write(&script, lines.join("\r\n") + "\r\n").unwrap();
            format!("cmd.exe /d /c call \"{}\"", script.display())
        };
        // Each nextest test runs in its own process, so the editor variable is
        // this test's alone.
        std::env::set_var("EDITOR", editor);

        let response = app.handle_pane_edit_scrollback(
            "req".into(),
            PaneEditScrollbackParams {
                pane_id: public_pane_id,
                line,
            },
        );
        assert!(response.contains("\"type\":\"ok\""), "{response}");

        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(&recorded) {
                let _ = std::fs::remove_file(&recorded);
                #[cfg(windows)]
                let _ = std::fs::remove_file(&script);
                return (text.lines().map(str::to_string).collect(), dump_lines);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the editor never ran");
    }

    /// Windows editors share no way to open at a line, so there the editor
    /// gets the dump alone.
    fn assert_opened_at(argv: &[String], line: usize) {
        if cfg!(windows) {
            assert_eq!(argv.len(), 1, "{argv:?}");
            assert!(!argv[0].starts_with('+'), "{argv:?}");
        } else {
            assert_eq!(argv.len(), 2, "{argv:?}");
            assert_eq!(argv[0], format!("+{line}"));
        }
    }

    #[tokio::test]
    async fn api_edit_scrollback_opens_the_editor_at_the_requested_line() {
        let (argv, _) = edit_scrollback_editor_argv(Some(3)).await;
        assert_opened_at(&argv, 3);
    }

    #[tokio::test]
    async fn api_edit_scrollback_clamps_a_line_past_the_dump_to_its_last_line() {
        let (argv, dump_lines) = edit_scrollback_editor_argv(Some(10_000)).await;
        assert_opened_at(&argv, dump_lines);
    }

    #[tokio::test]
    async fn api_edit_scrollback_without_a_line_passes_only_the_dump() {
        let (argv, _) = edit_scrollback_editor_argv(None).await;
        assert_eq!(argv.len(), 1, "{argv:?}");
        assert!(!argv[0].starts_with('+'), "{argv:?}");
    }

    #[tokio::test]
    async fn api_pane_read_reports_when_older_rows_are_omitted() {
        let (mut app, public_pane_id, _pane_id) = app_with_scrollback_runtime();

        let response = app.handle_pane_read(
            "req".into(),
            PaneReadParams {
                pane_id: public_pane_id,
                source: crate::api::schema::ReadSource::Recent,
                lines: Some(2),
                format: crate::api::schema::ReadFormat::Text,
                named_files: false,
                named_commits: false,
                named_folders: false,
                prompt_pictures: false,
                named_files_capture: None,
                strip_ansi: true,
                intent: crate::api::schema::ReadIntent::Interactive,
                span: None,
                offset_from_bottom: None,
                continuity: false,
                continue_from: None,
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneRead { read } = success.result else {
            panic!("expected pane read response");
        };
        assert!(read.text.contains("line 19"));
        assert!(read.truncated);
    }

    #[tokio::test]
    async fn api_pane_send_keys_preserves_legacy_control_c_aliases() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(3);

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendKeys(PaneSendKeysParams {
                pane_id,
                keys: vec!["C-c".into(), "c-c".into(), "ctrl+c".into()],
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert_eq!(success.result, ResponseResult::Ok {});
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from(vec![0x03]));
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from(vec![0x03]));
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from(vec![0x03]));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_send_keys_does_not_type_super_chord_into_legacy_pane() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(1);
        let internal_pane_id = app.state.workspaces[0].tabs[0].root_pane;
        assert_eq!(
            app.lookup_runtime_sender(0, internal_pane_id)
                .unwrap()
                .keyboard_protocol(),
            crate::input::KeyboardProtocol::Legacy
        );

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendKeys(PaneSendKeysParams {
                pane_id,
                keys: vec!["cmd+c".into()],
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert_eq!(success.result, ResponseResult::Ok {});
        // Neither a bare "c" (#3710) nor a Kitty report the shell prints (#4356).
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_send_keys_reports_super_chord_to_kitty_pane() {
        let (mut app, pane_id) = app_with_test_workspace();
        let internal_pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let (runtime, mut rx) =
            crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                80,
                24,
                0,
                b"\x1b[>1u",
                1,
            );
        app.state.insert_test_runtime(internal_pane_id, runtime);

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendKeys(PaneSendKeysParams {
                pane_id,
                keys: vec!["cmd+c".into()],
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.result, ResponseResult::Ok {});
        assert_eq!(
            rx.try_recv().unwrap(),
            bytes::Bytes::from_static(b"\x1b[99;9u")
        );
    }

    #[tokio::test]
    async fn api_pane_send_keys_shift_tab_sends_backtab_bytes() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(2);

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendKeys(PaneSendKeysParams {
                pane_id,
                keys: vec!["shift+tab".into(), "tab".into()],
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert_eq!(success.result, ResponseResult::Ok {});
        // BackTab must reach the child as CSI Z, distinct from plain Tab —
        // the key-combo normalizer folds shift+tab into BackTab with the
        // SHIFT modifier stripped, and the ghostty encoder must not then
        // see it as a bare Tab (that made shift+tab a plain 0x09).
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from_static(b"\x1b[Z"));
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from_static(b"\t"));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_send_keys_accepts_literal_plus() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(1);

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendKeys(PaneSendKeysParams {
                pane_id,
                keys: vec!["+".into()],
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert_eq!(success.result, ResponseResult::Ok {});
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from_static(b"+"));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_send_keys_sends_shifted_punctuation_as_text_in_kitty_mode() {
        let (mut app, pane_id) = app_with_test_workspace();
        let internal_pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let (runtime, mut rx) =
            crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                80,
                24,
                0,
                b"\x1b[>7u",
                1,
            );
        app.state.insert_test_runtime(internal_pane_id, runtime);

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendKeys(PaneSendKeysParams {
                pane_id,
                keys: vec!["shift+?".into()],
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert_eq!(success.result, ResponseResult::Ok {});
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from_static(b"?"));
        assert!(rx.try_recv().is_err());
    }

    // The bracketed paste wraps only the text; send_input deliberately paces
    // its keys after the text (SEND_INPUT_TEXT_KEY_PACING), so the paste and
    // the Enter arrive as separate writes.
    #[tokio::test]
    async fn api_pane_send_input_brackets_text_and_paces_enter() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(2);
        let internal_pane_id = app.state.workspaces[0].tabs[0].root_pane;
        app.lookup_runtime_sender(0, internal_pane_id)
            .unwrap()
            .test_process_pty_bytes(b"\x1b[?2004h");

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id,
                text: "A != B".into(),
                keys: vec!["Enter".into()],
                send_id: None,
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.result, ResponseResult::Ok {});
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut writes = Vec::new();
        while writes.len() < 2 && std::time::Instant::now() < deadline {
            match rx.try_recv() {
                Ok(bytes) => writes.push(bytes),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(1)),
            }
        }
        assert_eq!(
            writes,
            vec![
                bytes::Bytes::from_static(b"\x1b[200~A != B\x1b[201~"),
                bytes::Bytes::from_static(b"\r"),
            ]
        );
    }

    #[tokio::test]
    async fn api_pane_send_input_keys_accept_key_combo_chords() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(1);

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id,
                text: String::new(),
                keys: vec!["ctrl+j".into()],
                send_id: None,
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert_eq!(success.result, ResponseResult::Ok {});
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from(vec![0x0a]));
        assert!(rx.try_recv().is_err());
    }

    fn assert_ok_response(response: &str, id: &str) {
        let success: SuccessResponse = serde_json::from_str(response).unwrap();
        assert_eq!(success.id, id);
        assert_eq!(success.result, ResponseResult::Ok {});
    }

    #[tokio::test]
    async fn api_pane_send_input_text_only_is_undelayed() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(1);

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id,
                text: "hello".into(),
                keys: Vec::new(),
                send_id: None,
            }),
        });

        assert_ok_response(&response, "req");
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from_static(b"hello"));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_send_input_with_seen_send_id_acks_without_rewriting() {
        // The re-affirmation contract: a client that lost the ack re-issues
        // the same send with the same send_id after reconnecting. The second
        // request must answer ok while writing nothing to the pane.
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(2);

        let request = |req_id: &str| crate::api::schema::Request {
            id: req_id.into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id: pane_id.clone(),
                text: "kick off".into(),
                keys: Vec::new(),
                send_id: Some("send-1".into()),
            }),
        };

        let first = app.handle_api_request(request("req_a"));
        assert_ok_response(&first, "req_a");
        assert_eq!(
            rx.try_recv().unwrap(),
            bytes::Bytes::from_static(b"kick off")
        );

        let second = app.handle_api_request(request("req_b"));
        assert_ok_response(&second, "req_b");
        assert!(rx.try_recv().is_err(), "re-affirmation must not rewrite");
    }

    #[tokio::test]
    async fn api_pane_send_input_dedupes_by_send_id_not_by_content() {
        // Distinct ids apply even with identical text; absent ids never
        // dedupe — two id-less sends of the same text both write.
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(4);

        let request = |req_id: &str, send_id: Option<&str>| crate::api::schema::Request {
            id: req_id.into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id: pane_id.clone(),
                text: "again".into(),
                keys: Vec::new(),
                send_id: send_id.map(str::to_string),
            }),
        };

        assert_ok_response(
            &app.handle_api_request(request("req_a", Some("id-1"))),
            "req_a",
        );
        assert_ok_response(
            &app.handle_api_request(request("req_b", Some("id-2"))),
            "req_b",
        );
        assert_ok_response(&app.handle_api_request(request("req_c", None)), "req_c");
        assert_ok_response(&app.handle_api_request(request("req_d", None)), "req_d");

        for _ in 0..4 {
            assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from_static(b"again"));
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_terminal_target_send_input_accepts_terminal_id() {
        let (mut app, _public_pane_id, mut rx) = app_with_send_key_runtime(2);
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0]
            .terminal_id(pane_id)
            .expect("terminal id")
            .to_string();

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id: terminal_id,
                text: "echo safe".into(),
                keys: vec!["Enter".into()],
                send_id: None,
            }),
        });

        assert_ok_response(&response, "req");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut writes = Vec::new();
        while writes.len() < 2 && std::time::Instant::now() < deadline {
            match rx.try_recv() {
                Ok(bytes) => writes.push(bytes),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(1)),
            }
        }
        assert_eq!(
            writes,
            vec![
                bytes::Bytes::from_static(b"echo safe"),
                bytes::Bytes::from_static(b"\r"),
            ]
        );
    }

    #[tokio::test]
    async fn api_pane_terminal_target_rejects_unknown_terminal_id() {
        let (mut app, _public_pane_id, mut rx) = app_with_send_key_runtime(1);
        let unknown_terminal_id = "term_00000000000000000000";

        let read_response = app.handle_api_request(crate::api::schema::Request {
            id: "read".into(),
            method: crate::api::schema::Method::PaneRead(offset_read_params(
                unknown_terminal_id.into(),
                ReadSource::Recent,
                10,
                None,
            )),
        });
        let send_response = app.handle_api_request(crate::api::schema::Request {
            id: "send".into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id: unknown_terminal_id.into(),
                text: "do not send".into(),
                keys: vec!["Enter".into()],
                send_id: None,
            }),
        });

        for response in [read_response, send_response] {
            let error: ErrorResponse = serde_json::from_str(&response).unwrap();
            assert_eq!(error.error.code, "pane_not_found");
            let message = error.error.message;
            assert!(message.contains(unknown_terminal_id), "{message}");
            assert!(message.contains("not live"), "{message}");
            assert!(
                message.contains("restarted with a new terminal ID"),
                "{message}"
            );
            assert!(message.contains("herdr pane list"), "{message}");
            assert!(
                message.contains("pane_ref") && message.contains("terminal_id"),
                "{message}"
            );
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_terminal_target_rejects_stale_terminal_id_that_matches_agent_name() {
        let (mut app, _public_pane_id, mut rx) = app_with_send_key_runtime(1);
        let stale_terminal_id = "term_deadbeef";
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let live_terminal_id = app.state.workspaces[0]
            .terminal_id(pane_id)
            .expect("terminal id")
            .clone();
        assert_ne!(live_terminal_id.to_string(), stale_terminal_id);
        app.state
            .terminals
            .get_mut(&live_terminal_id)
            .expect("terminal state")
            .set_agent_name(stale_terminal_id.into());

        let read_response = app.handle_api_request(crate::api::schema::Request {
            id: "read".into(),
            method: crate::api::schema::Method::PaneRead(offset_read_params(
                stale_terminal_id.into(),
                ReadSource::Recent,
                10,
                None,
            )),
        });
        let send_response = app.handle_api_request(crate::api::schema::Request {
            id: "send".into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id: stale_terminal_id.into(),
                text: "do not send".into(),
                keys: vec!["Enter".into()],
                send_id: None,
            }),
        });

        for response in [read_response, send_response] {
            let error: ErrorResponse = serde_json::from_str(&response).unwrap();
            assert_eq!(error.error.code, "pane_not_found");
            assert!(error.error.message.contains(stale_terminal_id));
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_terminal_target_surfaces_ambiguous_candidates() {
        let (mut app, _public_pane_id, mut rx) = app_with_send_key_runtime(1);
        let first_pane = app.state.workspaces[0].tabs[0].root_pane;
        let second_pane =
            app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        let terminal_ids = [first_pane, second_pane].map(|pane_id| {
            app.state.workspaces[0]
                .terminal_id(pane_id)
                .expect("terminal id")
                .clone()
        });
        for terminal_id in &terminal_ids {
            app.state
                .terminals
                .get_mut(terminal_id)
                .expect("terminal state")
                .set_agent_name("worker".into());
        }

        let read_response = app.handle_api_request(crate::api::schema::Request {
            id: "read".into(),
            method: crate::api::schema::Method::PaneRead(offset_read_params(
                "worker".into(),
                ReadSource::Recent,
                10,
                None,
            )),
        });
        let send_response = app.handle_api_request(crate::api::schema::Request {
            id: "send".into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id: "worker".into(),
                text: "do not send".into(),
                keys: vec!["Enter".into()],
                send_id: None,
            }),
        });

        for response in [read_response, send_response] {
            let error: ErrorResponse = serde_json::from_str(&response).unwrap();
            assert_eq!(error.error.code, "agent_target_ambiguous");
            for terminal_id in &terminal_ids {
                assert!(error
                    .error
                    .message
                    .contains(&format!("terminal_id={terminal_id}")));
            }
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_terminal_target_rejects_closed_terminal_id() {
        let (mut app, _public_pane_id) = app_with_test_workspace();
        let closed_pane = app.state.workspaces[0].tabs[0].root_pane;
        let survivor_pane =
            app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        let closed_pane_id = app.public_pane_id(0, closed_pane).expect("pane id");
        let closed_terminal_id = app.state.workspaces[0]
            .terminal_id(closed_pane)
            .expect("terminal id")
            .to_string();
        let (survivor_runtime, mut survivor_rx) =
            crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        app.state
            .insert_test_runtime(survivor_pane, survivor_runtime);

        let close_response =
            app.handle_pane_close("close".into(), PaneCloseParams::new(closed_pane_id));
        assert_ok_response(&close_response, "close");

        let read_response = app.handle_api_request(crate::api::schema::Request {
            id: "read".into(),
            method: crate::api::schema::Method::PaneRead(offset_read_params(
                closed_terminal_id.clone(),
                ReadSource::Recent,
                10,
                None,
            )),
        });
        let send_response = app.handle_api_request(crate::api::schema::Request {
            id: "send".into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id: closed_terminal_id,
                text: "do not send".into(),
                keys: vec!["Enter".into()],
                send_id: None,
            }),
        });

        for response in [read_response, send_response] {
            let error: ErrorResponse = serde_json::from_str(&response).unwrap();
            assert_eq!(error.error.code, "pane_not_found");
        }
        assert!(survivor_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_send_input_paces_keys_after_text() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(2);

        let sent = std::time::Instant::now();
        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id,
                text: "hello".into(),
                keys: vec!["Enter".into()],
                send_id: None,
            }),
        });
        assert_ok_response(&response, "req");

        let recv = |rx: &mut tokio::sync::mpsc::Receiver<bytes::Bytes>| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                if let Ok(bytes) = rx.try_recv() {
                    return bytes;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "pane write never arrived"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        assert_eq!(recv(&mut rx), bytes::Bytes::from_static(b"hello"));
        assert_eq!(recv(&mut rx), bytes::Bytes::from_static(b"\r"));
        assert!(sent.elapsed() >= SEND_INPUT_TEXT_KEY_PACING);
    }

    #[tokio::test]
    async fn api_pane_send_input_keys_only_are_undelayed() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(2);

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id,
                text: String::new(),
                keys: vec!["Escape".into(), "Enter".into()],
                send_id: None,
            }),
        });

        assert_ok_response(&response, "req");
        // ConPTY gets Escape as a win32-input-mode key press and release.
        let escape: &[u8] = if cfg!(windows) {
            b"\x1b[27;1;27;1;0;1_\x1b[27;1;27;0;0;1_"
        } else {
            b"\x1b"
        };
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from_static(escape));
        assert_eq!(rx.try_recv().unwrap(), bytes::Bytes::from_static(b"\r"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn split_image_path_chunks_cases() {
        use crate::app::api_helpers::split_image_path_chunks;

        fn shapes(text: &str) -> Vec<(&str, bool)> {
            let chunks = split_image_path_chunks(text);
            // Invariant: chunks reassemble the original text exactly.
            assert_eq!(
                chunks.iter().map(|chunk| chunk.text).collect::<String>(),
                text,
            );
            chunks
                .into_iter()
                .map(|chunk| (chunk.text, chunk.is_image_paths))
                .collect()
        }

        // Trailing block: prose then paths, trailing whitespace folds into
        // the path chunk (the pre-token-split behavior, preserved).
        assert_eq!(
            shapes("prose line\n\n/a/b.jpg\n\n/c/d.PNG\n"),
            vec![("prose line\n\n", false), ("/a/b.jpg\n\n/c/d.PNG\n", true),],
        );
        // Paths-only stays one chunk, absorbing surrounding whitespace.
        assert_eq!(
            shapes("/a/b.jpg\n\n/c/d.jpg"),
            vec![("/a/b.jpg\n\n/c/d.jpg", true)],
        );
        // Wild shape A (phone 2026-07-13): pill path space-joined inline
        // after prose on the same line.
        assert_eq!(
            shapes("don't lose anything. /att/rot.jpg"),
            vec![("don't lose anything. ", false), ("/att/rot.jpg", true)],
        );
        // Wild shape B (phone 2026-07-13): slash command, path on its own
        // line, then a quoted section AFTER the path.
        assert_eq!(
            shapes("/diagnose why\n\n/att/shot.jpg\n\nsample-notes\nclaude"),
            vec![
                ("/diagnose why\n\n", false),
                ("/att/shot.jpg", true),
                ("\n\nsample-notes\nclaude", false),
            ],
        );
        // Path first, prose after: order preserved, no hoisting possible.
        assert_eq!(
            shapes("/a/b.jpg\nthen prose"),
            vec![("/a/b.jpg", true), ("\nthen prose", false)],
        );
        // Interior run merges across whitespace; separate runs stay separate.
        assert_eq!(
            shapes("see /inline/x.jpg\n/mid/y.jpg\nprose\n/end/z.jpg"),
            vec![
                ("see ", false),
                ("/inline/x.jpg\n/mid/y.jpg", true),
                ("\nprose\n", false),
                ("/end/z.jpg", true),
            ],
        );
        // A slash command is not an image path (no image extension), and
        // extension/path-shape are both required.
        assert_eq!(shapes("/kickoff go"), vec![("/kickoff go", false)]);
        assert_eq!(shapes("prose\n/a/b.txt"), vec![("prose\n/a/b.txt", false)]);
        assert_eq!(
            shapes("prose not/a-path.jpg"),
            vec![("prose not/a-path.jpg", false)],
        );
        assert_eq!(shapes("prose only"), vec![("prose only", false)]);
    }

    fn planned_segments(text: &str, keys: &[&[u8]]) -> Vec<(String, std::time::Duration)> {
        let chunks = crate::app::api_helpers::split_image_path_chunks(text)
            .into_iter()
            .map(|chunk| (chunk.text.as_bytes().to_vec(), chunk.is_image_paths));
        let keys = keys.iter().map(|key| key.to_vec()).collect();
        send_input_segments(chunks, keys)
            .into_iter()
            .map(|segment| {
                (
                    String::from_utf8(segment.bytes.to_vec()).unwrap(),
                    segment.delay_before,
                )
            })
            .collect()
    }

    #[test]
    fn send_input_segments_pace_everything_after_an_image_path_run() {
        let none = std::time::Duration::ZERO;
        let text = SEND_INPUT_TEXT_KEY_PACING;
        let attachment = SEND_INPUT_ATTACHMENT_KEY_PACING;

        // Plain text: the keys only need the text pacing.
        assert_eq!(
            planned_segments("hello", &[b"\r"]),
            vec![("hello".into(), none), ("\r".into(), text)],
        );
        assert_eq!(planned_segments("hello", &[]), vec![("hello".into(), none)]);
        // Trailing paths: prose and paths are two pastes, and the Enter waits
        // out the image conversion.
        assert_eq!(
            planned_segments(
                "/kickoff redesign the header\n\n/tmp/att/a-1.jpg\n\n/tmp/att/b-2.jpg\n",
                &[b"\r"],
            ),
            vec![
                ("/kickoff redesign the header\n\n".into(), none),
                ("/tmp/att/a-1.jpg\n\n/tmp/att/b-2.jpg\n".into(), none),
                ("\r".into(), attachment),
            ],
        );
        // Paths only: one paste, still the attachment pacing for its keys.
        assert_eq!(
            planned_segments("/tmp/att/a-1.jpg\n\n/tmp/att/b-2.jpg", &[b"\r"]),
            vec![
                ("/tmp/att/a-1.jpg\n\n/tmp/att/b-2.jpg".into(), none),
                ("\r".into(), attachment),
            ],
        );
        // A pill path tapped inline after prose still splits off.
        assert_eq!(
            planned_segments(
                "rotation just rebuilds everything. /tmp/att/rot-1.jpg",
                &[b"\r"]
            ),
            vec![
                ("rotation just rebuilds everything. ".into(), none),
                ("/tmp/att/rot-1.jpg".into(), none),
                ("\r".into(), attachment),
            ],
        );
        // Prose after an interior path waits out the conversion itself; the
        // Enter after that prose needs only the text pacing.
        assert_eq!(
            planned_segments(
                "/diagnose why\n\n/tmp/att/shot-1.jpg\n\nsample-notes\nclaude",
                &[b"\r"],
            ),
            vec![
                ("/diagnose why\n\n".into(), none),
                ("/tmp/att/shot-1.jpg".into(), none),
                ("\n\nsample-notes\nclaude".into(), attachment),
                ("\r".into(), text),
            ],
        );
    }

    /// Regression: a draft mixing prose with trailing attachment paths must
    /// arrive as TWO pastes (prose, then paths) so Claude Code anchors the
    /// [Image #N] tokens after the prose instead of hoisting them to the
    /// front of a mixed paste, and the Enter must use the attachment pacing
    /// so it cannot land inside CC's image-conversion window and be dropped.
    #[tokio::test]
    async fn api_pane_send_input_splits_trailing_image_paths_and_paces_enter() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(3);
        let text = "/kickoff redesign the header\n\n/tmp/att/a-1.jpg\n\n/tmp/att/b-2.jpg\n";

        let sent = std::time::Instant::now();
        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id,
                text: text.into(),
                keys: vec!["Enter".into()],
                send_id: None,
            }),
        });
        assert_ok_response(&response, "req");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut writes = Vec::new();
        while writes.len() < 3 && std::time::Instant::now() < deadline {
            match rx.try_recv() {
                Ok(bytes) => writes.push(bytes),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(1)),
            }
        }
        assert_eq!(
            writes,
            vec![
                bytes::Bytes::from_static(b"/kickoff redesign the header\n\n"),
                bytes::Bytes::from_static(b"/tmp/att/a-1.jpg\n\n/tmp/att/b-2.jpg\n"),
                bytes::Bytes::from_static(b"\r"),
            ]
        );
        assert!(sent.elapsed() >= SEND_INPUT_ATTACHMENT_KEY_PACING);
    }

    #[tokio::test]
    async fn api_pane_send_keys_rejects_invalid_keys_before_writing() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(2);

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendKeys(PaneSendKeysParams {
                pane_id,
                keys: vec!["ctrl+h".into(), "not-a-key".into()],
            }),
        });

        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "invalid_key");
        assert_eq!(error.error.message, "unsupported key not-a-key");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn api_pane_send_input_rejects_prefix_bindings_before_writing_text_or_keys() {
        let (mut app, pane_id, mut rx) = app_with_send_key_runtime(4);
        let raw_key = " prefix+h ".to_string();

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneSendInput(PaneSendInputParams {
                preserve_activity: false,
                pane_id,
                text: "hello".into(),
                keys: vec!["ctrl+h".into(), raw_key.clone()],
                send_id: None,
            }),
        });

        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "invalid_key");
        assert_eq!(error.error.message, format!("unsupported key {raw_key}"));
        assert!(rx.try_recv().is_err());
    }

    fn app_with_linked_worktree() -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![Workspace::test_new("issue")];
        app.state.ensure_test_terminals();
        app.state.workspaces[0].worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "repo-key".into(),
            label: "herdr".into(),
            repo_root: "/repo/herdr".into(),
            checkout_path: "/repo/herdr-issue".into(),
            is_linked_worktree: true,
        });
        app
    }

    fn seed_terminal_states(app: &mut App) {
        for ws in &app.state.workspaces {
            for tab in &ws.tabs {
                for pane in tab.panes.values() {
                    app.state
                        .terminals
                        .entry(pane.attached_terminal_id.clone())
                        .or_insert_with(|| {
                            crate::terminal::TerminalState::new(
                                pane.attached_terminal_id.clone(),
                                std::path::PathBuf::from("/herdr-test"),
                            )
                        });
                }
            }
        }
    }

    #[test]
    fn api_pane_close_closes_linked_worktree_workspace_only() {
        let mut app = app_with_linked_worktree();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let public_pane_id = app.public_pane_id(0, pane_id).unwrap();

        let response = app.handle_pane_close("req".into(), PaneCloseParams::new(public_pane_id));

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert!(app.state.workspaces.is_empty());
    }

    #[test]
    fn api_pane_current_prefers_caller_pane_id() {
        let mut app = app_with_linked_worktree();
        app.state.active = Some(0);
        app.state.selected = 0;
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let right = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        app.state.workspaces[0].tabs[0].layout.focus_pane(root);
        let root_public = app.public_pane_id(0, root).unwrap();
        let right_public = app.public_pane_id(0, right).unwrap();

        let response = app.handle_pane_current(
            "req".into(),
            crate::api::schema::PaneCurrentParams {
                caller_pane_id: Some(right_public.clone()),
                ..Default::default()
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneCurrent { pane, .. } = success.result else {
            panic!("expected pane current response");
        };
        assert_eq!(pane.pane_id, right_public);
        assert!(!pane.focused);
        assert_eq!(app.state.workspaces[0].focused_pane_id(), Some(root));
        assert_ne!(pane.pane_id, root_public);
    }

    #[test]
    fn api_pane_current_falls_back_to_focused_pane() {
        let mut app = app_with_linked_worktree();
        app.state.active = Some(0);
        app.state.selected = 0;
        let root = app.state.workspaces[0].tabs[0].root_pane;
        app.state.workspaces[0].tabs[0].layout.focus_pane(root);
        let root_public = app.public_pane_id(0, root).unwrap();

        let response = app.handle_pane_current(
            "req".into(),
            crate::api::schema::PaneCurrentParams::default(),
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneCurrent { pane, .. } = success.result else {
            panic!("expected pane current response");
        };
        assert_eq!(pane.pane_id, root_public);
        assert!(pane.focused);
    }

    #[test]
    fn api_pane_current_dispatches_through_socket_request() {
        let mut app = app_with_linked_worktree();
        app.state.active = Some(0);
        app.state.selected = 0;
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let root_public = app.public_pane_id(0, root).unwrap();

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneCurrent(
                crate::api::schema::PaneCurrentParams::default(),
            ),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneCurrent { pane, .. } = success.result else {
            panic!("expected pane current response");
        };
        assert_eq!(pane.pane_id, root_public);
    }

    #[test]
    fn api_pane_current_reports_invalid_caller_pane_id() {
        let mut app = app_with_linked_worktree();

        let response = app.handle_pane_current(
            "req".into(),
            crate::api::schema::PaneCurrentParams {
                caller_pane_id: Some("missing".into()),
                ..Default::default()
            },
        );

        assert_eq!(metadata_error_code(&response), "pane_not_found");
    }

    #[test]
    fn api_pane_current_reports_no_active_pane() {
        let mut app = app_with_linked_worktree();
        app.state.active = None;

        let response = app.handle_pane_current(
            "req".into(),
            crate::api::schema::PaneCurrentParams::default(),
        );

        assert_eq!(metadata_error_code(&response), "pane_not_found");
    }

    #[test]
    fn api_pane_swap_explicit_source_and_target_preserves_focus_and_returns_layout() {
        let mut app = app_with_linked_worktree();
        let source = app.state.workspaces[0].tabs[0].root_pane;
        let target = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces[0].tabs[0].layout.focus_pane(source);
        crate::ui::compute_view_with_runtime_registry(
            &mut app.state,
            &crate::terminal::TerminalRuntimeRegistry::new(),
            ratatui::layout::Rect::new(0, 0, 100, 20),
        );
        let source_public = app.public_pane_id(0, source).unwrap();
        let target_public = app.public_pane_id(0, target).unwrap();

        let response = app.handle_pane_swap(
            "req".into(),
            PaneSwapParams {
                source_pane_id: Some(source_public.clone()),
                target_pane_id: Some(target_public.clone()),
                ..PaneSwapParams::default()
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneSwap { swap } = success.result else {
            panic!("expected pane swap response");
        };
        assert!(swap.changed);
        assert_eq!(swap.reason, None);
        assert_eq!(swap.source_pane_id, source_public);
        assert_eq!(swap.target_pane_id, Some(target_public));
        assert_eq!(swap.focused_pane_id, swap.source_pane_id);
        assert_eq!(swap.layout.focused_pane_id, swap.source_pane_id);
        assert_eq!(swap.layout.panes.len(), 2);
        assert_eq!(app.state.workspaces[0].focused_pane_id(), Some(source));
    }

    #[test]
    fn api_pane_swap_direction_no_neighbor_returns_unchanged_layout() {
        let mut app = app_with_linked_worktree();
        let source = app.state.workspaces[0].tabs[0].root_pane;
        app.state.workspaces[0].tabs[0].layout.focus_pane(source);
        crate::ui::compute_view_with_runtime_registry(
            &mut app.state,
            &crate::terminal::TerminalRuntimeRegistry::new(),
            ratatui::layout::Rect::new(0, 0, 100, 20),
        );
        let source_public = app.public_pane_id(0, source).unwrap();

        let response = app.handle_pane_swap(
            "req".into(),
            PaneSwapParams {
                pane_id: Some(source_public.clone()),
                direction: Some(PaneDirection::Left),
                ..PaneSwapParams::default()
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneSwap { swap } = success.result else {
            panic!("expected pane swap response");
        };
        assert!(!swap.changed);
        assert_eq!(swap.reason, Some(PaneSwapReason::NoNeighbor));
        assert_eq!(swap.source_pane_id, source_public);
        assert_eq!(swap.target_pane_id, None);
        assert_eq!(swap.layout.panes.len(), 1);
        assert!(app.event_hub.events_after(0).is_empty());
    }

    #[test]
    fn api_pane_swap_explicit_missing_target_returns_not_found_noop() {
        let mut app = app_with_linked_worktree();
        let source = app.state.workspaces[0].tabs[0].root_pane;
        let source_public = app.public_pane_id(0, source).unwrap();

        let response = app.handle_pane_swap(
            "req".into(),
            PaneSwapParams {
                source_pane_id: Some(source_public.clone()),
                target_pane_id: Some("missing-pane".into()),
                ..PaneSwapParams::default()
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneSwap { swap } = success.result else {
            panic!("expected pane swap response");
        };
        assert!(!swap.changed);
        assert_eq!(swap.reason, Some(PaneSwapReason::NotFound));
        assert_eq!(swap.source_pane_id, source_public);
        assert_eq!(swap.target_pane_id, Some("missing-pane".into()));
        assert_eq!(swap.layout.panes.len(), 1);
    }

    #[test]
    fn api_pane_swap_explicit_missing_source_returns_not_found_noop() {
        let mut app = app_with_linked_worktree();
        let target = app.state.workspaces[0].tabs[0].root_pane;
        let target_public = app.public_pane_id(0, target).unwrap();

        let response = app.handle_pane_swap(
            "req".into(),
            PaneSwapParams {
                source_pane_id: Some("missing-pane".into()),
                target_pane_id: Some(target_public.clone()),
                ..PaneSwapParams::default()
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneSwap { swap } = success.result else {
            panic!("expected pane swap response");
        };
        assert!(!swap.changed);
        assert_eq!(swap.reason, Some(PaneSwapReason::NotFound));
        assert_eq!(swap.source_pane_id, "missing-pane");
        assert_eq!(swap.target_pane_id, Some(target_public));
        assert_eq!(swap.layout.panes.len(), 1);
    }

    #[test]
    fn api_pane_swap_explicit_cross_workspace_preserves_target_id() {
        let mut app = app_with_linked_worktree();
        app.state.workspaces.push(Workspace::test_new("other"));
        let source = app.state.workspaces[0].tabs[0].root_pane;
        let target = app.state.workspaces[1].tabs[0].root_pane;
        let source_public = app.public_pane_id(0, source).unwrap();
        let target_public = app.public_pane_id(1, target).unwrap();

        let response = app.handle_pane_swap(
            "req".into(),
            PaneSwapParams {
                source_pane_id: Some(source_public.clone()),
                target_pane_id: Some(target_public.clone()),
                ..PaneSwapParams::default()
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneSwap { swap } = success.result else {
            panic!("expected pane swap response");
        };
        assert!(!swap.changed);
        assert_eq!(swap.reason, Some(PaneSwapReason::CrossTab));
        assert_eq!(swap.source_pane_id, source_public);
        assert_eq!(swap.target_pane_id, Some(target_public));
        assert_eq!(swap.layout.workspace_id, app.public_workspace_id(0));
    }

    #[test]
    fn api_pane_move_to_existing_tab_preserves_internal_pane_and_terminal() {
        let mut app = app_with_linked_worktree();
        let source = app.state.workspaces[0].tabs[0].root_pane;
        let source_terminal = app.state.workspaces[0].tabs[0]
            .terminal_id(source)
            .unwrap()
            .clone();
        let target_tab = app.state.workspaces[0].test_add_tab(Some("target"));
        let target = app.state.workspaces[0].tabs[target_tab].root_pane;
        seed_terminal_states(&mut app);
        let source_public = app.public_pane_id(0, source).unwrap();
        let source_tab_public = app.public_tab_id(0, 0).unwrap();
        let target_public = app.public_pane_id(0, target).unwrap();
        let target_tab_public = app.public_tab_id(0, target_tab).unwrap();

        let response = app.handle_pane_move(
            "req".into(),
            PaneMoveParams {
                pane_id: source_public.clone(),
                destination: PaneMoveDestination::Tab {
                    tab_id: target_tab_public.clone(),
                    target_pane_id: Some(target_public),
                    split: SplitDirection::Right,
                    ratio: Some(0.25),
                },
                focus: true,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneMove { move_result } = success.result else {
            panic!("expected pane move response");
        };
        assert!(move_result.changed);
        assert_eq!(move_result.reason, None);
        assert_eq!(move_result.previous_pane_id, source_public);
        assert_eq!(move_result.previous_tab_id, source_tab_public);
        assert_eq!(move_result.pane.pane_id, move_result.previous_pane_id);
        assert_eq!(move_result.pane.tab_id, target_tab_public);
        assert_eq!(move_result.pane.terminal_id, source_terminal.to_string());
        assert_eq!(move_result.closed_tab_id, Some(source_tab_public));
        assert_eq!(move_result.closed_workspace_id, None);
        assert_eq!(move_result.target_layout.panes.len(), 2);
        assert_eq!(app.state.workspaces[0].tabs.len(), 1);
        assert_eq!(app.state.workspaces[0].tabs[0].layout.focused(), source);
        assert_eq!(
            app.state.workspaces[0].tabs[0].terminal_id(source),
            Some(&source_terminal)
        );
    }
    #[test]
    fn api_pane_move_to_existing_tab_across_workspace_reassigns_public_pane_id() {
        let mut app = app_with_linked_worktree();
        app.state.workspaces.push(Workspace::test_new("other"));
        let source = app.state.workspaces[0].tabs[0].root_pane;
        let source_terminal = app.state.workspaces[0].tabs[0]
            .terminal_id(source)
            .unwrap()
            .clone();
        let target = app.state.workspaces[1].tabs[0].root_pane;
        seed_terminal_states(&mut app);
        app.state
            .terminals
            .get_mut(&source_terminal)
            .unwrap()
            .set_detected_state(Some(Agent::Pi), AgentState::Idle);
        let previous_pane_id = app.public_pane_id(0, source).unwrap();
        let previous_workspace_id = app.public_workspace_id(0);
        let target_workspace_id = app.public_workspace_id(1);
        let target_tab_id = app.public_tab_id(1, 0).unwrap();
        let target_pane_id = app.public_pane_id(1, target).unwrap();

        let response = app.handle_pane_move(
            "req".into(),
            PaneMoveParams {
                pane_id: previous_pane_id.clone(),
                destination: PaneMoveDestination::Tab {
                    tab_id: target_tab_id.clone(),
                    target_pane_id: Some(target_pane_id),
                    split: SplitDirection::Down,
                    ratio: None,
                },
                focus: false,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneMove { move_result } = success.result else {
            panic!("expected pane move response");
        };
        assert!(move_result.changed);
        assert_eq!(move_result.previous_pane_id, previous_pane_id);
        assert_eq!(move_result.previous_workspace_id, previous_workspace_id);
        assert_eq!(move_result.closed_workspace_id, Some(previous_workspace_id));
        assert_ne!(move_result.pane.pane_id, move_result.previous_pane_id);
        assert!(move_result
            .pane
            .pane_id
            .starts_with(&format!("{target_workspace_id}:p")));
        assert_eq!(move_result.pane.workspace_id, target_workspace_id);
        assert_eq!(move_result.pane.tab_id, target_tab_id);
        assert_eq!(move_result.pane.terminal_id, source_terminal.to_string());
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(
            app.state.workspaces[0].tabs[0].terminal_id(source),
            Some(&source_terminal)
        );
        assert_eq!(app.parse_pane_id(&previous_pane_id), Some((0, source)));
        assert!(matches!(
            app.resolve_agent_target(&previous_pane_id),
            Err(crate::app::terminal_targets::TerminalTargetError::NotFound { .. })
        ));
        assert!(app.resolve_agent_target(&move_result.pane.pane_id).is_ok());
    }

    #[test]
    fn api_pane_move_legacy_target_tab_id_survives_source_workspace_removal() {
        let mut app = app_with_linked_worktree();
        app.state.workspaces.push(Workspace::test_new("other"));
        let source = app.state.workspaces[0].tabs[0].root_pane;
        let source_terminal = app.state.workspaces[0].tabs[0]
            .terminal_id(source)
            .unwrap()
            .clone();
        let target = app.state.workspaces[1].tabs[0].root_pane;
        seed_terminal_states(&mut app);
        let source_workspace_id = app.public_workspace_id(0);
        let target_workspace_id = app.public_workspace_id(1);
        let target_tab_id = app.public_tab_id(1, 0).unwrap();
        let source_public = app.public_pane_id(0, source).unwrap();
        let target_public = app.public_pane_id(1, target).unwrap();

        let response = app.handle_pane_move(
            "req".into(),
            PaneMoveParams {
                pane_id: source_public,
                destination: PaneMoveDestination::Tab {
                    tab_id: "t_2_1".into(),
                    target_pane_id: Some(target_public),
                    split: SplitDirection::Right,
                    ratio: None,
                },
                focus: true,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneMove { move_result } = success.result else {
            panic!("expected pane move response");
        };
        assert!(move_result.changed);
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(move_result.closed_workspace_id, Some(source_workspace_id));
        assert_eq!(move_result.pane.workspace_id, target_workspace_id);
        assert_eq!(move_result.pane.tab_id, target_tab_id);
        assert_eq!(move_result.pane.terminal_id, source_terminal.to_string());
        assert_eq!(
            app.state.workspaces[0].tabs[0].terminal_id(source),
            Some(&source_terminal)
        );
    }

    #[test]
    fn api_pane_move_to_new_tab_creates_tab_without_spawning_terminal() {
        let mut app = app_with_linked_worktree();
        let source = app.state.workspaces[0].tabs[0].root_pane;
        let right = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        let source_terminal = app.state.workspaces[0].tabs[0]
            .terminal_id(source)
            .unwrap()
            .clone();
        seed_terminal_states(&mut app);
        let source_public = app.public_pane_id(0, source).unwrap();

        let response = app.handle_pane_move(
            "req".into(),
            PaneMoveParams {
                pane_id: source_public.clone(),
                destination: PaneMoveDestination::NewTab {
                    workspace_id: None,
                    label: Some("moved".into()),
                },
                focus: true,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneMove { move_result } = success.result else {
            panic!("expected pane move response");
        };
        assert!(move_result.changed);
        assert_eq!(
            move_result
                .created_tab
                .as_ref()
                .map(|tab| tab.label.as_str()),
            Some("moved")
        );
        assert_eq!(
            move_result.created_tab.as_ref().map(|tab| tab.focused),
            Some(true)
        );
        assert_eq!(move_result.closed_tab_id, None);
        assert_eq!(move_result.pane.pane_id, source_public);
        assert_eq!(move_result.pane.terminal_id, source_terminal.to_string());
        assert_eq!(app.state.workspaces[0].tabs.len(), 2);
        assert!(app.state.workspaces[0].tabs[0].terminal_id(right).is_some());
        assert_eq!(
            app.state.workspaces[0].tabs[1].terminal_id(source),
            Some(&source_terminal)
        );
        let envelopes = app.event_hub.events_after(0);
        let events: Vec<_> = envelopes
            .iter()
            .map(|(_, envelope)| envelope.event)
            .collect();
        assert_eq!(
            events,
            vec![
                EventKind::TabCreated,
                EventKind::PaneMoved,
                EventKind::LayoutUpdated,
                EventKind::LayoutUpdated,
            ]
        );
        match &envelopes[0].1.data {
            EventData::TabCreated { tab } => assert!(tab.focused),
            other => panic!("expected tab created event, got {other:?}"),
        }
        assert!(matches!(
            &envelopes[2].1.data,
            EventData::LayoutUpdated { layout }
                if layout.tab_id == app.public_tab_id(0, 0).unwrap()
        ));
        assert!(matches!(
            &envelopes[3].1.data,
            EventData::LayoutUpdated { layout }
                if layout.tab_id == app.public_tab_id(0, 1).unwrap()
        ));
    }

    #[test]
    fn api_pane_move_only_pane_to_new_tab_uses_app_render_handles() {
        let mut app = app_with_linked_worktree();
        let source = app.state.workspaces[0].tabs[0].root_pane;
        seed_terminal_states(&mut app);
        let source_public = app.public_pane_id(0, source).unwrap();

        let response = app.handle_pane_move(
            "req".into(),
            PaneMoveParams {
                pane_id: source_public,
                destination: PaneMoveDestination::NewTab {
                    workspace_id: None,
                    label: Some("moved".into()),
                },
                focus: true,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneMove { move_result } = success.result else {
            panic!("expected pane move response");
        };
        assert!(move_result.changed);
        assert!(std::sync::Arc::ptr_eq(
            &app.state.workspaces[0].tabs[0].render_notify,
            &app.render_notify
        ));
        assert!(std::sync::Arc::ptr_eq(
            &app.state.workspaces[0].tabs[0].render_dirty,
            &app.render_dirty
        ));
    }

    #[test]
    fn api_pane_move_to_new_workspace_closes_empty_source_workspace() {
        let mut app = app_with_linked_worktree();
        let source = app.state.workspaces[0].tabs[0].root_pane;
        let source_terminal = app.state.workspaces[0].tabs[0]
            .terminal_id(source)
            .unwrap()
            .clone();
        seed_terminal_states(&mut app);
        let source_public = app.public_pane_id(0, source).unwrap();
        let source_workspace = app.public_workspace_id(0);

        let response = app.handle_pane_move(
            "req".into(),
            PaneMoveParams {
                pane_id: source_public.clone(),
                destination: PaneMoveDestination::NewWorkspace {
                    label: Some("promoted".into()),
                    tab_label: Some("main".into()),
                },
                focus: true,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneMove { move_result } = success.result else {
            panic!("expected pane move response");
        };
        assert!(move_result.changed);
        assert_eq!(move_result.closed_workspace_id, Some(source_workspace));
        assert_eq!(
            move_result
                .created_workspace
                .as_ref()
                .map(|ws| ws.label.as_str()),
            Some("promoted")
        );
        assert_eq!(
            move_result.created_workspace.as_ref().map(|ws| ws.focused),
            Some(true)
        );
        assert_eq!(
            move_result
                .created_tab
                .as_ref()
                .map(|tab| tab.label.as_str()),
            Some("main")
        );
        assert_eq!(
            move_result.created_tab.as_ref().map(|tab| tab.focused),
            Some(true)
        );
        assert_ne!(move_result.pane.pane_id, source_public);
        assert_eq!(move_result.pane.terminal_id, source_terminal.to_string());
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(
            app.state.workspaces[0].tabs[0].terminal_id(source),
            Some(&source_terminal)
        );
        assert!(std::sync::Arc::ptr_eq(
            &app.state.workspaces[0].tabs[0].render_notify,
            &app.render_notify
        ));
        assert!(std::sync::Arc::ptr_eq(
            &app.state.workspaces[0].tabs[0].render_dirty,
            &app.render_dirty
        ));
        let envelopes = app.event_hub.events_after(0);
        let events: Vec<_> = envelopes
            .iter()
            .map(|(_, envelope)| envelope.event)
            .collect();
        assert_eq!(
            events,
            vec![
                EventKind::TabClosed,
                EventKind::WorkspaceClosed,
                EventKind::WorkspaceCreated,
                EventKind::TabCreated,
                EventKind::PaneMoved,
                EventKind::LayoutUpdated,
            ]
        );
        match &envelopes[2].1.data {
            EventData::WorkspaceCreated { workspace } => assert!(workspace.focused),
            other => panic!("expected workspace created event, got {other:?}"),
        }
        match &envelopes[3].1.data {
            EventData::TabCreated { tab } => assert!(tab.focused),
            other => panic!("expected tab created event, got {other:?}"),
        }
        match &envelopes[5].1.data {
            EventData::LayoutUpdated { layout } => assert_eq!(
                layout.tab_id,
                app.public_tab_id(0, 0)
                    .expect("created workspace should have a first tab")
            ),
            other => panic!("expected layout updated event, got {other:?}"),
        }
    }

    #[test]
    fn api_pane_move_same_tab_returns_same_tab_noop() {
        let mut app = app_with_linked_worktree();
        let source = app.state.workspaces[0].tabs[0].root_pane;
        seed_terminal_states(&mut app);
        let source_public = app.public_pane_id(0, source).unwrap();
        let source_tab = app.public_tab_id(0, 0).unwrap();

        let response = app.handle_pane_move(
            "req".into(),
            PaneMoveParams {
                pane_id: source_public,
                destination: PaneMoveDestination::Tab {
                    tab_id: source_tab,
                    target_pane_id: None,
                    split: SplitDirection::Right,
                    ratio: None,
                },
                focus: true,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneMove { move_result } = success.result else {
            panic!("expected pane move response");
        };
        assert!(!move_result.changed);
        assert_eq!(move_result.reason, Some(PaneMoveReason::SameTab));
        assert_eq!(app.state.workspaces[0].tabs.len(), 1);
    }

    #[test]
    fn api_pane_move_rejects_target_pane_outside_target_tab() {
        let mut app = app_with_linked_worktree();
        let source = app.state.workspaces[0].tabs[0].root_pane;
        let target_tab = app.state.workspaces[0].test_add_tab(Some("target"));
        let other_tab = app.state.workspaces[0].test_add_tab(Some("other"));
        seed_terminal_states(&mut app);
        let source_public = app.public_pane_id(0, source).unwrap();
        let target_tab_public = app.public_tab_id(0, target_tab).unwrap();
        let wrong_target = app
            .public_pane_id(0, app.state.workspaces[0].tabs[other_tab].root_pane)
            .unwrap();

        let response = app.handle_pane_move(
            "req".into(),
            PaneMoveParams {
                pane_id: source_public,
                destination: PaneMoveDestination::Tab {
                    tab_id: target_tab_public,
                    target_pane_id: Some(wrong_target),
                    split: SplitDirection::Right,
                    ratio: None,
                },
                focus: true,
            },
        );

        let error: crate::api::schema::ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "target_pane_not_found");
        assert_eq!(app.state.workspaces[0].tabs.len(), 3);
    }

    #[test]
    fn api_pane_move_existing_tab_no_focus_preserves_previous_target_focus() {
        let mut app = app_with_linked_worktree();
        let source = app.state.workspaces[0].tabs[0].root_pane;
        let target_tab = app.state.workspaces[0].test_add_tab(Some("target"));
        let previously_focused = app.state.workspaces[0].tabs[target_tab].root_pane;
        app.state.workspaces[0].active_tab = target_tab;
        let explicit_target =
            app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces[0].tabs[target_tab]
            .layout
            .focus_pane(previously_focused);
        seed_terminal_states(&mut app);
        let source_public = app.public_pane_id(0, source).unwrap();
        let target_tab_public = app.public_tab_id(0, target_tab).unwrap();
        let explicit_target_public = app.public_pane_id(0, explicit_target).unwrap();
        let previously_focused_public = app.public_pane_id(0, previously_focused).unwrap();

        let response = app.handle_pane_move(
            "req".into(),
            PaneMoveParams {
                pane_id: source_public,
                destination: PaneMoveDestination::Tab {
                    tab_id: target_tab_public,
                    target_pane_id: Some(explicit_target_public),
                    split: SplitDirection::Right,
                    ratio: None,
                },
                focus: false,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneMove { move_result } = success.result else {
            panic!("expected pane move response");
        };
        assert!(move_result.changed);
        assert_eq!(move_result.focused_pane_id, previously_focused_public);
        assert_eq!(
            app.state.workspaces[0].tabs[0].layout.focused(),
            previously_focused
        );
    }

    #[test]
    fn api_pane_move_recovery_restores_removed_source_workspace() {
        let mut app = app_with_linked_worktree();
        let source = app.state.workspaces[0].tabs[0].root_pane;
        let source_terminal = app.state.workspaces[0].tabs[0]
            .terminal_id(source)
            .unwrap()
            .clone();
        let previous_workspace_id = app.public_workspace_id(0);
        let context = PaneMoveRecoveryContext {
            source_ws_idx: 0,
            previous_workspace_id: previous_workspace_id.clone(),
            previous_workspace_label: app.state.workspaces[0].custom_name.clone(),
            previous_tab_label: app.state.workspaces[0].tabs[0].custom_name.clone(),
            previous_worktree_space: app.state.workspaces[0].worktree_space.clone(),
            identity_cwd: app.state.workspaces[0].identity_cwd.clone(),
        };
        let taken = app.state.workspaces[0]
            .take_pane_for_move(source)
            .expect("source pane should be movable");
        app.state.workspaces.remove(0);
        app.state.active = None;
        app.state.selected = 0;

        app.recover_failed_pane_move(context, taken.moved);

        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(app.state.workspaces[0].id, previous_workspace_id);
        assert_eq!(
            app.state.workspaces[0].tabs[0].terminal_id(source),
            Some(&source_terminal)
        );
        assert_eq!(
            app.parse_pane_id(&format!("{previous_workspace_id}:p1")),
            Some((0, source))
        );
    }

    #[test]
    fn api_pane_move_to_zoomed_target_returns_target_layout() {
        let mut app = app_with_linked_worktree();
        let source = app.state.workspaces[0].tabs[0].root_pane;
        let target_tab = app.state.workspaces[0].test_add_tab(Some("target"));
        let target = app.state.workspaces[0].tabs[target_tab].root_pane;
        app.state.workspaces[0].tabs[target_tab].zoomed = true;
        seed_terminal_states(&mut app);
        let source_public = app.public_pane_id(0, source).unwrap();
        let target_tab_public = app.public_tab_id(0, target_tab).unwrap();
        let target_public = app.public_pane_id(0, target).unwrap();

        let response = app.handle_pane_move(
            "req".into(),
            PaneMoveParams {
                pane_id: source_public,
                destination: PaneMoveDestination::Tab {
                    tab_id: target_tab_public.clone(),
                    target_pane_id: Some(target_public),
                    split: SplitDirection::Right,
                    ratio: None,
                },
                focus: true,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneMove { move_result } = success.result else {
            panic!("expected pane move response");
        };
        assert!(!move_result.changed);
        assert_eq!(move_result.reason, Some(PaneMoveReason::ZoomedTab));
        assert_eq!(move_result.target_layout.tab_id, target_tab_public);
        assert_eq!(
            move_result
                .source_layout
                .as_ref()
                .map(|layout| layout.tab_id.as_str()),
            app.public_tab_id(0, 0).as_deref()
        );
    }

    #[test]
    fn api_pane_zoom_current_toggles_zoom() {
        let mut app = app_with_linked_worktree();
        app.state.active = Some(0);
        app.state.selected = 0;
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let _right = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces[0].tabs[0].layout.focus_pane(root);
        let root_public = app.public_pane_id(0, root).unwrap();

        let response = app.handle_pane_zoom("req".into(), PaneZoomParams::default());

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneZoom { zoom } = success.result else {
            panic!("expected pane zoom response");
        };
        assert!(zoom.changed);
        assert!(zoom.zoom_changed);
        assert!(!zoom.focus_changed);
        assert_eq!(zoom.reason, None);
        assert_eq!(zoom.pane_id, root_public);
        assert_eq!(zoom.focused_pane_id, zoom.pane_id);
        assert!(zoom.zoomed);
        assert!(zoom.layout.zoomed);
        assert!(matches!(
            &app.event_hub.events_after(0).last().expect("layout event").1.data,
            EventData::LayoutUpdated { layout }
                if layout.tab_id == app.public_tab_id(0, 0).unwrap() && layout.zoomed
        ));

        let response = app.handle_pane_zoom("req".into(), PaneZoomParams::default());
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneZoom { zoom } = success.result else {
            panic!("expected pane zoom response");
        };
        assert!(zoom.changed);
        assert!(zoom.zoom_changed);
        assert!(!zoom.focus_changed);
        assert!(!zoom.zoomed);
        assert!(!zoom.layout.zoomed);
        assert!(matches!(
            &app.event_hub.events_after(0).last().expect("layout event").1.data,
            EventData::LayoutUpdated { layout }
                if layout.tab_id == app.public_tab_id(0, 0).unwrap() && !layout.zoomed
        ));
    }

    #[test]
    fn api_pane_zoom_single_pane_returns_noop() {
        let mut app = app_with_linked_worktree();
        app.state.active = Some(0);
        app.state.selected = 0;
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let root_public = app.public_pane_id(0, root).unwrap();

        let response = app.handle_pane_zoom(
            "req".into(),
            PaneZoomParams {
                pane_id: Some(root_public.clone()),
                mode: PaneZoomMode::Toggle,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneZoom { zoom } = success.result else {
            panic!("expected pane zoom response");
        };
        assert!(!zoom.changed);
        assert!(!zoom.zoom_changed);
        assert!(!zoom.focus_changed);
        assert_eq!(zoom.reason, Some(PaneZoomReason::SinglePane));
        assert_eq!(zoom.pane_id, root_public);
        assert!(!zoom.zoomed);
        assert!(!app.state.workspaces[0].tabs[0].zoomed);
    }

    #[test]
    fn api_pane_zoom_on_and_off_are_idempotent() {
        let mut app = app_with_linked_worktree();
        app.state.active = Some(0);
        app.state.selected = 0;
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let _right = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces[0].tabs[0].layout.focus_pane(root);
        let root_public = app.public_pane_id(0, root).unwrap();

        let response = app.handle_pane_zoom(
            "req".into(),
            PaneZoomParams {
                pane_id: Some(root_public.clone()),
                mode: PaneZoomMode::On,
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneZoom { zoom } = success.result else {
            panic!("expected pane zoom response");
        };
        assert!(zoom.changed);
        assert!(zoom.zoom_changed);
        assert!(!zoom.focus_changed);
        assert!(zoom.zoomed);

        let response = app.handle_pane_zoom(
            "req".into(),
            PaneZoomParams {
                pane_id: Some(root_public.clone()),
                mode: PaneZoomMode::On,
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneZoom { zoom } = success.result else {
            panic!("expected pane zoom response");
        };
        assert!(!zoom.changed);
        assert!(!zoom.zoom_changed);
        assert!(!zoom.focus_changed);
        assert_eq!(zoom.reason, Some(PaneZoomReason::AlreadyZoomed));
        assert!(zoom.zoomed);

        let response = app.handle_pane_zoom(
            "req".into(),
            PaneZoomParams {
                pane_id: Some(root_public),
                mode: PaneZoomMode::Off,
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneZoom { zoom } = success.result else {
            panic!("expected pane zoom response");
        };
        assert!(zoom.changed);
        assert!(zoom.zoom_changed);
        assert!(!zoom.focus_changed);
        assert!(!zoom.zoomed);

        let response = app.handle_pane_zoom(
            "req".into(),
            PaneZoomParams {
                pane_id: None,
                mode: PaneZoomMode::Off,
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneZoom { zoom } = success.result else {
            panic!("expected pane zoom response");
        };
        assert!(!zoom.changed);
        assert!(!zoom.zoom_changed);
        assert!(!zoom.focus_changed);
        assert_eq!(zoom.reason, Some(PaneZoomReason::AlreadyUnzoomed));
        assert!(!zoom.zoomed);
    }

    #[test]
    fn api_pane_zoom_idempotent_mode_reports_focus_change() {
        let mut app = app_with_linked_worktree();
        app.state.active = Some(0);
        app.state.selected = 0;
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let right = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces[0].tabs[0].layout.focus_pane(root);
        app.state.workspaces[0].tabs[0].zoomed = true;
        let right_public = app.public_pane_id(0, right).unwrap();

        let response = app.handle_pane_zoom(
            "req".into(),
            PaneZoomParams {
                pane_id: Some(right_public),
                mode: PaneZoomMode::On,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneZoom { zoom } = success.result else {
            panic!("expected pane zoom response");
        };
        assert!(zoom.changed);
        assert!(!zoom.zoom_changed);
        assert!(zoom.focus_changed);
        assert_eq!(zoom.reason, Some(PaneZoomReason::AlreadyZoomed));
        assert!(zoom.zoomed);
        assert_eq!(app.state.workspaces[0].focused_pane_id(), Some(right));
        assert!(matches!(
            &app.event_hub.events_after(0).last().expect("layout event").1.data,
            EventData::LayoutUpdated { layout }
                if layout.focused_pane_id == app.public_pane_id(0, right).unwrap()
        ));
    }

    #[test]
    fn api_pane_zoom_params_serialize_modes() {
        let request = crate::api::schema::Request {
            id: "req".into(),
            method: crate::api::schema::Method::PaneZoom(PaneZoomParams {
                pane_id: Some("issue-1".into()),
                mode: PaneZoomMode::On,
            }),
        };

        let encoded = serde_json::to_string(&request).unwrap();
        assert!(encoded.contains("\"method\":\"pane.zoom\""));
        assert!(encoded.contains("\"mode\":\"on\""));

        let decoded: crate::api::schema::Request = serde_json::from_str(&encoded).unwrap();
        let crate::api::schema::Method::PaneZoom(params) = decoded.method else {
            panic!("expected pane zoom request");
        };
        assert_eq!(params.pane_id, Some("issue-1".into()));
        assert_eq!(params.mode, PaneZoomMode::On);
    }

    #[test]
    fn api_pane_layout_returns_public_ids_rects_and_splits() {
        let mut app = app_with_linked_worktree();
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let right = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces[0].tabs[0].layout.focus_pane(root);
        crate::ui::compute_view_with_runtime_registry(
            &mut app.state,
            &crate::terminal::TerminalRuntimeRegistry::new(),
            ratatui::layout::Rect::new(0, 0, 100, 20),
        );
        let root_public = app.public_pane_id(0, root).unwrap();
        let right_public = app.public_pane_id(0, right).unwrap();

        let response = app.handle_pane_layout(
            "req".into(),
            crate::api::schema::PaneLayoutParams {
                pane_id: Some(root_public.clone()),
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneLayout { layout } = success.result else {
            panic!("expected pane layout response");
        };
        assert_eq!(layout.focused_pane_id, root_public);
        assert!(layout.panes.iter().any(|pane| pane.pane_id == root_public));
        assert!(layout.panes.iter().any(|pane| pane.pane_id == right_public));
        assert_eq!(layout.splits.len(), 1);
        assert_eq!(
            layout.splits[0].direction,
            crate::api::schema::SplitDirection::Right
        );
    }

    #[test]
    fn api_pane_neighbor_returns_directional_neighbor_public_id() {
        let mut app = app_with_linked_worktree();
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let right = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces[0].tabs[0].layout.focus_pane(root);
        crate::ui::compute_view_with_runtime_registry(
            &mut app.state,
            &crate::terminal::TerminalRuntimeRegistry::new(),
            ratatui::layout::Rect::new(0, 0, 100, 20),
        );
        let root_public = app.public_pane_id(0, root).unwrap();
        let right_public = app.public_pane_id(0, right).unwrap();

        let response = app.handle_pane_neighbor(
            "req".into(),
            crate::api::schema::PaneNeighborParams {
                pane_id: Some(root_public.clone()),
                direction: PaneDirection::Right,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneNeighbor { neighbor } = success.result else {
            panic!("expected pane neighbor response");
        };
        assert_eq!(neighbor.pane_id, root_public);
        assert_eq!(neighbor.direction, PaneDirection::Right);
        assert_eq!(neighbor.neighbor_pane_id, Some(right_public));
    }

    #[test]
    fn api_pane_edges_reports_physical_layout_edges() {
        let mut app = app_with_linked_worktree();
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let right = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces[0].tabs[0].layout.focus_pane(root);
        crate::ui::compute_view_with_runtime_registry(
            &mut app.state,
            &crate::terminal::TerminalRuntimeRegistry::new(),
            ratatui::layout::Rect::new(0, 0, 100, 20),
        );
        let right_public = app.public_pane_id(0, right).unwrap();

        let response = app.handle_pane_edges(
            "req".into(),
            crate::api::schema::PaneEdgesParams {
                pane_id: Some(right_public.clone()),
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneEdges { edges } = success.result else {
            panic!("expected pane edges response");
        };
        assert_eq!(edges.pane_id, right_public);
        assert!(!edges.left);
        assert!(edges.right);
        assert!(edges.up);
        assert!(edges.down);
    }

    #[test]
    fn api_pane_resize_changes_target_ratio_without_changing_focus() {
        let mut app = app_with_linked_worktree();
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let right = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces[0].tabs[0].layout.focus_pane(right);
        crate::ui::compute_view_with_runtime_registry(
            &mut app.state,
            &crate::terminal::TerminalRuntimeRegistry::new(),
            ratatui::layout::Rect::new(0, 0, 100, 20),
        );
        let root_public = app.public_pane_id(0, root).unwrap();
        let right_public = app.public_pane_id(0, right).unwrap();

        let response = app.handle_pane_resize(
            "req".into(),
            crate::api::schema::PaneResizeParams {
                pane_id: Some(root_public.clone()),
                direction: PaneDirection::Right,
                amount: Some(0.1),
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneResize { resize } = success.result else {
            panic!("expected pane resize response");
        };
        assert!(resize.changed);
        assert_eq!(resize.reason, None);
        assert_eq!(resize.pane_id, root_public);
        assert_eq!(resize.focused_pane_id, right_public);
        assert_eq!(resize.layout.focused_pane_id, right_public);
        assert!((resize.layout.splits[0].ratio - 0.6).abs() < f32::EPSILON);
        assert_eq!(app.state.workspaces[0].focused_pane_id(), Some(right));
        assert!(matches!(
            &app.event_hub.events_after(0).last().expect("layout event").1.data,
            EventData::LayoutUpdated { layout }
                if layout.tab_id == app.public_tab_id(0, 0).unwrap()
                    && (layout.splits[0].ratio - 0.6).abs() < f32::EPSILON
        ));
    }

    #[test]
    fn api_pane_focus_direction_focuses_neighbor() {
        let mut app = app_with_linked_worktree();
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let right = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces[0].tabs[0].layout.focus_pane(root);
        crate::ui::compute_view_with_runtime_registry(
            &mut app.state,
            &crate::terminal::TerminalRuntimeRegistry::new(),
            ratatui::layout::Rect::new(0, 0, 100, 20),
        );
        let root_public = app.public_pane_id(0, root).unwrap();
        let right_public = app.public_pane_id(0, right).unwrap();

        let response = app.handle_pane_focus_direction(
            "req".into(),
            crate::api::schema::PaneFocusDirectionParams {
                pane_id: Some(root_public.clone()),
                direction: PaneDirection::Right,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneFocusDirection { focus } = success.result else {
            panic!("expected pane focus direction response");
        };
        assert!(focus.changed);
        assert_eq!(focus.reason, None);
        assert_eq!(focus.source_pane_id, root_public);
        assert_eq!(focus.focused_pane_id, Some(right_public.clone()));
        assert_eq!(focus.layout.focused_pane_id, right_public);
        assert_eq!(app.state.workspaces[0].focused_pane_id(), Some(right));
    }

    #[test]
    fn api_pane_focus_focuses_direct_target_across_tabs_and_workspaces() {
        let mut app = app_with_linked_worktree();
        app.state.workspaces.push(Workspace::test_new("other"));
        let target_tab_idx = app.state.workspaces[1].test_add_tab(Some("target"));
        app.state.workspaces[1].switch_tab(target_tab_idx);
        let target_pane = app.state.workspaces[1].tabs[target_tab_idx].root_pane;
        app.state.ensure_test_terminals();
        let target_public = app.public_pane_id(1, target_pane).unwrap();
        app.state.switch_workspace(0);
        assert_eq!(app.state.active, Some(0));

        let response = app.handle_pane_focus(
            "req".into(),
            crate::api::schema::PaneTarget {
                pane_id: target_public.clone(),
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneInfo { pane } = success.result else {
            panic!("expected pane info response");
        };
        assert_eq!(pane.pane_id, target_public);
        assert_eq!(app.state.active, Some(1));
        assert_eq!(app.state.workspaces[1].active_tab, target_tab_idx);
        assert_eq!(app.state.workspaces[1].focused_pane_id(), Some(target_pane));
        assert_eq!(app.state.mode, Mode::Terminal);
    }

    #[test]
    fn api_pane_focus_marks_already_focused_done_pane_seen() {
        let mut app = app_with_linked_worktree();
        app.state.active = Some(0);
        app.state.selected = 0;
        app.state.outer_terminal_focus = Some(false);

        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&pane_id]
            .attached_terminal_id
            .clone();
        app.state.terminals.get_mut(&terminal_id).unwrap().state = crate::detect::AgentState::Idle;
        app.state.workspaces[0].tabs[0]
            .panes
            .get_mut(&pane_id)
            .unwrap()
            .seen = false;
        app.state.workspaces[0].tabs[0].layout.focus_pane(pane_id);

        let public_pane_id = app.public_pane_id(0, pane_id).unwrap();
        let response = app.handle_pane_focus(
            "req".into(),
            PaneTarget {
                pane_id: public_pane_id,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneInfo { pane } = success.result else {
            panic!("expected pane info response");
        };
        assert_eq!(pane.agent_status, crate::api::schema::AgentStatus::Idle);
    }

    #[test]
    fn api_pane_focus_rejects_invalid_pane_id() {
        let mut app = app_with_linked_worktree();

        let response = app.handle_pane_focus(
            "req".into(),
            crate::api::schema::PaneTarget {
                pane_id: "pane_missing".into(),
            },
        );

        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "pane_not_found");
    }

    #[test]
    fn api_pane_focus_direction_no_neighbor_is_noop() {
        let mut app = app_with_linked_worktree();
        let root = app.state.workspaces[0].tabs[0].root_pane;
        app.state.workspaces[0].tabs[0].layout.focus_pane(root);
        crate::ui::compute_view_with_runtime_registry(
            &mut app.state,
            &crate::terminal::TerminalRuntimeRegistry::new(),
            ratatui::layout::Rect::new(0, 0, 100, 20),
        );
        let root_public = app.public_pane_id(0, root).unwrap();

        let response = app.handle_pane_focus_direction(
            "req".into(),
            crate::api::schema::PaneFocusDirectionParams {
                pane_id: Some(root_public.clone()),
                direction: PaneDirection::Left,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneFocusDirection { focus } = success.result else {
            panic!("expected pane focus direction response");
        };
        assert!(!focus.changed);
        assert_eq!(focus.reason, Some(PaneFocusDirectionReason::NoNeighbor));
        assert_eq!(focus.source_pane_id, root_public.clone());
        assert_eq!(focus.focused_pane_id, Some(root_public));
        assert_eq!(app.state.workspaces[0].focused_pane_id(), Some(root));
    }

    #[test]
    fn pane_metadata_tokens_patch_and_clear_through_dispatcher() {
        let (mut app, pane_id) = app_with_test_workspace();
        for (tokens, expected) in [
            (
                std::collections::HashMap::from([
                    ("summary".into(), Some("reviewing auth".into())),
                    ("model".into(), Some("opus".into())),
                ]),
                std::collections::HashMap::from([
                    ("summary".into(), "reviewing auth".into()),
                    ("model".into(), "opus".into()),
                ]),
            ),
            (
                std::collections::HashMap::from([
                    ("summary".into(), Some("done".into())),
                    ("model".into(), None),
                ]),
                std::collections::HashMap::from([("summary".into(), "done".into())]),
            ),
        ] {
            let mut params = metadata_params(pane_id.clone());
            params.title = None;
            params.tokens = tokens;
            let response = app.handle_api_request(crate::api::schema::Request {
                id: "set".into(),
                method: crate::api::schema::Method::PaneReportMetadata(params),
            });
            let success: SuccessResponse = serde_json::from_str(&response).unwrap();
            assert_eq!(success.result, ResponseResult::Ok {});

            let response = app.handle_api_request(crate::api::schema::Request {
                id: "get".into(),
                method: crate::api::schema::Method::PaneGet(PaneTarget {
                    pane_id: pane_id.clone(),
                }),
            });
            let success: SuccessResponse = serde_json::from_str(&response).unwrap();
            let ResponseResult::PaneInfo { pane } = success.result else {
                panic!("expected pane info");
            };
            assert_eq!(pane.tokens, expected);
        }
        let (_, internal_pane_id) = app.parse_pane_id(&pane_id).unwrap();
        let terminal_id = app.state.workspaces[0]
            .pane_state(internal_pane_id)
            .unwrap()
            .attached_terminal_id
            .clone();
        assert!(app.state.terminals[&terminal_id].agent_metadata.is_empty());
    }

    #[test]
    fn pane_tokens_are_independent_from_presentation_guards() {
        let (mut app, pane_id) = app_with_test_workspace();
        let (_, internal_pane_id) = app.parse_pane_id(&pane_id).unwrap();
        let terminal_id = app.state.workspaces[0]
            .pane_state(internal_pane_id)
            .unwrap()
            .attached_terminal_id
            .clone();
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_detected_state(Some(Agent::Claude), AgentState::Working);
        let mut params = metadata_params(pane_id);
        params.title = None;
        params.agent = Some("codex".into());
        params.tokens =
            std::collections::HashMap::from([("summary".into(), Some("global".into()))]);

        let response = app.handle_pane_report_metadata("guarded".into(), params);

        let _: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(
            app.state.terminals[&terminal_id].metadata_tokens.values(),
            std::collections::HashMap::from([("summary".into(), "global".into())])
        );
    }

    #[test]
    fn pane_metadata_uses_one_sequence_for_presentation_and_tokens() {
        let (mut app, pane_id) = app_with_test_workspace();
        let mut presentation = metadata_params(pane_id.clone());
        presentation.seq = Some(10);
        let response = app.handle_pane_report_metadata("presentation".into(), presentation);
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();

        let mut stale_token = metadata_params(pane_id.clone());
        stale_token.title = None;
        stale_token.tokens =
            std::collections::HashMap::from([("summary".into(), Some("stale".into()))]);
        stale_token.seq = Some(9);
        let response = app.handle_pane_report_metadata("stale".into(), stale_token);
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();

        let (_, internal_pane_id) = app.parse_pane_id(&pane_id).unwrap();
        let terminal_id = app.state.workspaces[0]
            .pane_state(internal_pane_id)
            .unwrap()
            .attached_terminal_id
            .clone();
        assert!(app.state.terminals[&terminal_id]
            .metadata_tokens
            .values()
            .is_empty());
    }

    #[test]
    fn pane_metadata_ignored_after_process_exit_does_not_poison_sequence() {
        let (mut app, pane_id) = app_with_test_workspace();
        let (_, internal_pane_id) = app.parse_pane_id(&pane_id).unwrap();
        let terminal_id = app.state.workspaces[0]
            .pane_state(internal_pane_id)
            .unwrap()
            .attached_terminal_id
            .clone();
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_detected_state(Some(Agent::Pi), AgentState::Idle);

        let mut initial = metadata_params(pane_id.clone());
        initial.source = "custom:pi-metadata".into();
        initial.agent = Some("pi".into());
        initial.seq = Some(100);
        let response = app.handle_pane_report_metadata("initial".into(), initial);
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();

        let mut initial_tokens = metadata_params(pane_id.clone());
        initial_tokens.source = "custom:pi-tokens".into();
        initial_tokens.agent = Some("pi".into());
        initial_tokens.title = None;
        initial_tokens.tokens =
            std::collections::HashMap::from([("generation".into(), Some("old".into()))]);
        initial_tokens.seq = Some(100);
        let response = app.handle_pane_report_metadata("initial-tokens".into(), initial_tokens);
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();

        let exit_at = std::time::Instant::now() + std::time::Duration::from_millis(1);
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_detected_state_with_screen_signals_at(
                Some(Agent::Pi),
                AgentState::Idle,
                false,
                false,
                false,
                true,
                exit_at,
            );
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_detected_state_with_screen_signals_at(
                None,
                AgentState::Unknown,
                false,
                false,
                false,
                false,
                exit_at + std::time::Duration::from_millis(1),
            );

        let mut stale = metadata_params(pane_id.clone());
        stale.source = "custom:pi-metadata".into();
        stale.agent = Some("pi".into());
        stale.title = Some("stale".into());
        stale.seq = Some(200);
        let response = app.handle_pane_report_metadata("stale".into(), stale);
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();

        let mut official = metadata_params(pane_id.clone());
        official.source = "herdr:pi".into();
        official.seq = Some(200);
        let response = app.handle_pane_report_metadata("official".into(), official);
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();

        let terminal = &app.state.terminals[&terminal_id];
        assert!(terminal.metadata_report_sequence_is_fresh("custom:pi-metadata", Some(1)));
        assert!(terminal.metadata_report_sequence_is_fresh("custom:pi-tokens", Some(1)));
        assert!(terminal.metadata_report_sequence_is_fresh("herdr:pi", Some(1)));

        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_detected_state_with_screen_signals_at(
                Some(Agent::Pi),
                AgentState::Idle,
                false,
                false,
                false,
                false,
                exit_at + std::time::Duration::from_millis(2),
            );
        let mut fresh = metadata_params(pane_id.clone());
        fresh.source = "custom:pi-metadata".into();
        fresh.agent = Some("pi".into());
        fresh.title = Some("fresh".into());
        fresh.seq = Some(1);
        let response = app.handle_pane_report_metadata("fresh".into(), fresh);
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();

        let mut fresh_tokens = metadata_params(pane_id);
        fresh_tokens.source = "custom:pi-tokens".into();
        fresh_tokens.agent = Some("pi".into());
        fresh_tokens.title = None;
        fresh_tokens.tokens =
            std::collections::HashMap::from([("generation".into(), Some("new".into()))]);
        fresh_tokens.seq = Some(1);
        let response = app.handle_pane_report_metadata("fresh-tokens".into(), fresh_tokens);
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();

        let terminal = &app.state.terminals[&terminal_id];
        assert_eq!(
            terminal.agent_metadata["custom:pi-metadata"]
                .title
                .as_deref(),
            Some("fresh")
        );
        assert_eq!(
            terminal
                .metadata_tokens
                .values()
                .get("generation")
                .map(String::as_str),
            Some("new")
        );
    }

    #[test]
    fn pane_report_metadata_accepts_documented_source_chars_and_max_ttl() {
        let (mut app, pane_id) = app_with_test_workspace();
        let mut params = metadata_params(pane_id);
        params.ttl_ms = Some(METADATA_TTL_MAX_MS);

        let response = app.handle_pane_report_metadata("req".into(), params);

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
    }

    #[test]
    fn pane_report_metadata_rejects_invalid_source_shape() {
        let (mut app, pane_id) = app_with_test_workspace();
        for source in ["", "user metadata", "user/metadata", "user:\u{7f}metadata"] {
            let mut params = metadata_params(pane_id.clone());
            params.source = source.into();

            let response = app.handle_pane_report_metadata("req".into(), params);

            assert_eq!(metadata_error_code(&response), "invalid_metadata_source");
        }
    }

    #[test]
    fn pane_report_metadata_rejects_long_source() {
        let (mut app, pane_id) = app_with_test_workspace();
        let mut params = metadata_params(pane_id);
        params.source = "a".repeat(METADATA_SOURCE_MAX_CHARS + 1);

        let response = app.handle_pane_report_metadata("req".into(), params);

        assert_eq!(metadata_error_code(&response), "invalid_metadata_source");
    }

    #[test]
    fn pane_report_metadata_rejects_invalid_applies_to_source() {
        let (mut app, pane_id) = app_with_test_workspace();
        let mut params = metadata_params(pane_id);
        params.applies_to_source = Some("herdr source".into());

        let response = app.handle_pane_report_metadata("req".into(), params);

        assert_eq!(metadata_error_code(&response), "invalid_metadata_source");
    }

    #[test]
    fn pane_report_metadata_rejects_ttl_outside_supported_range() {
        let (mut app, pane_id) = app_with_test_workspace();
        for ttl_ms in [0, METADATA_TTL_MAX_MS + 1] {
            let mut params = metadata_params(pane_id.clone());
            params.ttl_ms = Some(ttl_ms);

            let response = app.handle_pane_report_metadata("req".into(), params);

            assert_eq!(metadata_error_code(&response), "invalid_metadata_ttl");
        }
    }
}

#[cfg(test)]
#[path = "panes/read_continuity_tests.rs"]
mod read_continuity_tests;
