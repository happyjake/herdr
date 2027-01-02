use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::cli::pane::bindings as binding;
use crate::cli::projection::{Field, Input};

use super::agents::AgentSessionInfo;
use super::common::{AgentStatus, PaneAgentState, ReadFormat, ReadSource, SplitDirection};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum PaneRightClickTarget {
    #[default]
    Herdr,
    Pane,
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneSplitParams => PaneSplitProjection {
        /// Local CLI provenance, not part of the advertised client-shell contract.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(skip)]
        pub caller_pane_id: Option<String> => Field::new(None::<String>),
        #[serde(skip)]
        #[schemars(skip)]
        pub peer: Option<crate::api::RequestPeer> => Field::new(None::<crate::api::RequestPeer>),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspace_id: Option<String> => Field::new(None::<String>),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub target_pane_id: Option<String> => binding::target(true),
        pub direction: SplitDirection => Field::new(SplitDirection::Right).input(binding::split_direction()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub ratio: Option<f32> => Field::new(None).input(binding::finite("ratio")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cwd: Option<String> => Field::new(None).input(binding::optional_text("cwd", "PATH").path()),
        #[serde(default)]
        pub focus: bool => Field::new(false).input(binding::boolean("focus", true)).input(binding::boolean("no-focus", false)),
        #[serde(default)]
        pub right_click: PaneRightClickTarget => Field::new(PaneRightClickTarget::Herdr).input(binding::right_click()),
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        pub env: HashMap<String, String> => Field::new(HashMap::new()).input(binding::environment()),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneInputSetParams => PaneInputProjection {
        pub pane_id: String => binding::input_target(),
        pub right_click: PaneRightClickTarget => Field::new(PaneRightClickTarget::Herdr).input(binding::right_click().required()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneLinkActivateParams {
    pub pane_id: String,
    pub viewport_row: u16,
    pub col: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_from_bottom: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaneDirection {
    Left,
    Right,
    Up,
    Down,
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
    pub struct PaneSwapParams => PaneSwapProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pane_id: Option<String> => binding::target(false),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub direction: Option<PaneDirection> => Field::new(None).input(binding::optional_direction().configure(|arg| arg.conflicts_with_all(["source-pane", "target-pane"]))),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub source_pane_id: Option<String> => Field::new(None).input(binding::optional_text("source-pane", "ID").configure(|arg| arg.requires("target-pane"))),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub target_pane_id: Option<String> => Field::new(None).input(binding::optional_text("target-pane", "ID").configure(|arg| arg.requires("source-pane"))),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneMoveParams => PaneMoveProjection {
        pub pane_id: String => Field::new(String::new()).input(binding::pane_id()),
        pub destination: PaneMoveDestination => binding::destination(),
        #[serde(default)]
        pub focus: bool => Field::new(true).input(binding::boolean("focus", true)).input(binding::boolean("no-focus", false)),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PaneMoveDestination {
    Tab {
        tab_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_pane_id: Option<String>,
        split: SplitDirection,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ratio: Option<f32>,
    },
    NewTab {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    NewWorkspace {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_label: Option<String>,
    },
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
    pub struct PaneZoomParams => PaneZoomProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pane_id: Option<String> => binding::target(true),
        #[serde(default)]
        pub mode: PaneZoomMode => Field::new(PaneZoomMode::Toggle)
            .input(Input::flag("toggle", |slot, _| { *slot = PaneZoomMode::Toggle; Ok(()) }).configure(|arg| arg.conflicts_with_all(["on", "off"])))
            .input(Input::flag("on", |slot, _| { *slot = PaneZoomMode::On; Ok(()) }).configure(|arg| arg.conflicts_with("off")))
            .input(Input::flag("off", |slot, _| { *slot = PaneZoomMode::Off; Ok(()) })),
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum PaneZoomMode {
    #[default]
    Toggle,
    On,
    Off,
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
    pub struct PaneLayoutParams => PaneLayoutProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pane_id: Option<String> => binding::target(false),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
    pub struct PaneProcessInfoParams => PaneProcessInfoProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pane_id: Option<String> => binding::target(false),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
pub struct LayoutExportParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LayoutApplyParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_label: Option<String>,
    #[serde(default)]
    pub focus: bool,
    pub root: LayoutNode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LayoutSetSplitRatioParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    pub path: Vec<bool>,
    pub ratio: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LayoutDescription {
    pub workspace_id: String,
    pub tab_id: String,
    pub zoomed: bool,
    pub focused_pane_id: String,
    pub root: LayoutNode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LayoutNode {
    Pane {
        #[serde(flatten)]
        pane: LayoutPane,
    },
    Split {
        direction: SplitDirection,
        ratio: f32,
        first: Box<LayoutNode>,
        second: Box<LayoutNode>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema, Default)]
pub struct LayoutPane {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneNeighborParams => PaneNeighborProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pane_id: Option<String> => binding::target(false),
        pub direction: PaneDirection => Field::new(PaneDirection::Left).input(binding::direction()),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
    pub struct PaneEdgesParams => PaneEdgesProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pane_id: Option<String> => binding::target(false),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneFocusDirectionParams => PaneFocusProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pane_id: Option<String> => binding::target(false),
        pub direction: PaneDirection => Field::new(PaneDirection::Left).input(binding::direction()),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneResizeParams => PaneResizeProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pane_id: Option<String> => binding::target(false),
        pub direction: PaneDirection => Field::new(PaneDirection::Left).input(binding::direction()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub amount: Option<f32> => Field::new(None).input(binding::finite("amount")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneEditScrollbackParams {
    pub pane_id: String,
    /// 1-based line of the scrollback dump to open the editor at, passed to
    /// the editor as the vi-family `+N` argument. Absent opens the dump the
    /// way the editor opens any file. A line past the end of the dump opens
    /// at its last line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneScrollParams {
    pub pane_id: String,
    pub offset_from_bottom: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneTextPoint {
    pub row: u32,
    pub col: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneSelectionReadParams {
    pub pane_id: String,
    pub anchor: PaneTextPoint,
    pub cursor: PaneTextPoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_revision: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaneCopyMotion {
    LineEnd,
    FirstNonBlank,
    NextWordStart,
    PreviousWordStart,
    NextWordEnd,
    NextBigWordStart,
    PreviousBigWordStart,
    NextBigWordEnd,
    PreviousParagraph,
    NextParagraph,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneCopyMotionParams {
    pub pane_id: String,
    pub cursor: PaneTextPoint,
    pub motion: PaneCopyMotion,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_revision: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaneCopySearchDirection {
    Forward,
    Backward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneTextRange {
    pub start: PaneTextPoint,
    pub end: PaneTextPoint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneCopySearchParams {
    pub pane_id: String,
    pub query: String,
    pub direction: PaneCopySearchDirection,
    pub cursor: PaneTextPoint,
    pub content_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<PaneTextRange>,
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
    pub struct PaneListParams => PaneListProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspace_id: Option<String> => Field::new(None).input(Input::value("workspace", "WORKSPACE_ID", |slot, value| { *slot = Some(crate::cli::normalize_workspace_id(value)); Ok(()) })),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
pub struct PaneHistoryParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = 500))]
    pub limit: Option<u32>,
}

impl PaneHistoryParams {
    pub(crate) const MAX_LIMIT: u32 = 500;
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
    pub struct PaneCurrentParams => PaneCurrentProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pane_id: Option<String> => binding::target(false),
        #[serde(skip)]
        #[schemars(skip)]
        pub peer: Option<crate::api::RequestPeer> => Field::new(None::<crate::api::RequestPeer>),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneRenameParams => PaneRenameProjection {
        pub pane_id: String => Field::new(String::new()).input(binding::pane_id()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub label: Option<String> => binding::label(),
        /// Who this name is from, when it is not from a person.
        ///
        /// Absent is the ordinary rename — someone typing a name, at the desk
        /// or anywhere else — and it clears any source the label was standing
        /// with. A blank or absent `label` clears the label, the source and the
        /// time together. Additive: a server that predates the field ignores
        /// it, keeps no source, and every name there reads as a person's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub source: Option<LabelSource> => Field::new(None::<LabelSource>),
        /// ISO 8601 timestamp of the newest prompt covered by a keep verdict.
        /// Requires the unchanged standing label. Updates provenance only;
        /// the label, its source and its write time remain unchanged.
        /// A different label is rejected with label_mismatch; older verdicts
        /// are ignored. Requires the pane_name_keep_verdicts capability.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub kept_through: Option<String> => Field::new(None::<String>),
    }
}

/// Who wrote a pane's label, when it was not a person.
///
/// Kept beside the label rather than derived, and never shown: it is there
/// so a client that names panes by itself can tell its own names from the
/// ones people and skills gave, and leave those alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LabelSource {
    /// A client's own automatic namer wrote it.
    Editor,
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneSetPinnedParams => PaneSetPinnedProjection {
        pub pane_id: String => Field::new(String::new()).input(binding::pane_id()),
        pub pinned: bool => Field::new(false),
    }
}

/// A user-kept to-do. Dates are whole unix seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFlag {
    pub note: Option<String>,
    pub due_at: Option<u64>,
    pub set_at: u64,
    pub announced_at: Option<u64>,
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneSetFlagParams => PaneSetFlagProjection {
        pub pane_id: String => Field::new(String::new()).input(binding::pane_id()),
        #[serde(default)]
        pub note: Option<String> => Field::new(None).input(binding::optional_text("note", "TEXT").once()),
        #[serde(default)]
        pub due_at: Option<u64> => Field::new(None).input(binding::flag_due()),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneSendTextParams => PaneSendTextProjection {
        /// Deliver synthetic input without advancing the input activity clock.
        /// Send only when the server advertises `input_activity`.
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub preserve_activity: bool => Field::new(false),
        pub pane_id: String => Field::new(String::new()).input(binding::pane_id()),
        pub text: String => Field::new(String::new()).input(binding::joined("text", "TEXT")),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneSendKeysParams => PaneSendKeysProjection {
        pub pane_id: String => Field::new(String::new()).input(binding::pane_id()),
        pub keys: Vec<String> => Field::new(Vec::new()).input(binding::keys()),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneSendInputParams => PaneRunProjection {
        /// Deliver synthetic input without advancing the input activity clock.
        /// Send only when the server advertises `input_activity`.
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub preserve_activity: bool => Field::new(false),
        pub pane_id: String => Field::new(String::new()).input(binding::pane_id()),
        #[serde(default, skip_serializing_if = "String::is_empty")]
        pub text: String => Field::new(String::new()).input(binding::joined("command", "COMMAND")),
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub keys: Vec<String> => Field::new(vec![String::from("Enter")]),
        /// Client-generated identity of this logical send. When present, an id
        /// the server already applied is acknowledged without writing again —
        /// the re-affirmation contract behind the `send_affirm` capability.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub send_id: Option<String> => Field::new(None::<String>),
    }
}

/// Mouse input addressed in zero-based terminal cells. Coordinates outside
/// the live pane grid are clamped to its last row or column before encoding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneSendMouseParams {
    pub pane_id: String,
    pub action: PaneMouseAction,
    pub row: u32,
    pub col: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaneMouseAction {
    Click,
    ScrollUp,
    ScrollDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaneMouseRouting {
    MouseReport,
    AlternateScroll,
    HostScroll,
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneReadParams => PaneReadProjection {
        pub pane_id: String => Field::new(String::new()).input(binding::pane_id()),
        pub source: ReadSource => Field::new(ReadSource::Recent).input(binding::read_source(true)),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub lines: Option<u32> => Field::new(None).input(binding::lines()),
        #[serde(default)]
        pub format: ReadFormat => binding::read_format(),
        #[serde(default = "super::default_true")]
        pub strip_ansi: bool => Field::new(true).input(binding::boolean("raw", false)),
        #[serde(skip)]
        #[schemars(skip)]
        pub(crate) intent: super::common::ReadIntent => Field::new(super::common::ReadIntent::Interactive),
        #[serde(skip)]
        #[schemars(skip)]
        pub(crate) span: Option<super::common::ReadSpan> => Field::new(None::<super::common::ReadSpan>),
        /// Shift the recent-source window up from the bottom anchor: physical
        /// rows for `recent`, logical lines for `recent_unwrapped`. Inside a
        /// logical line taller than the window, one step degrades to one
        /// window of physical rows so every prefix row stays reachable; page
        /// by the echoed `effective_offset` rather than assuming fixed units.
        /// Panes whose only history lives in the Windows console fallback echo
        /// `has_more: false` at offset zero and reject nonzero offsets.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub offset_from_bottom: Option<u64> => Field::new(None::<u64>),
        /// Ask for a continuity token over this reply's text, to send back
        /// as `continue_from` on a later read. Honored only for `format:
        /// ansi` with source `recent` or `recent_unwrapped`; ignored
        /// otherwise. Servers that predate it ignore it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub continuity: bool => Field::new(false),
        /// A token from an earlier `pane.read` reply's `continuity`. When
        /// the server proves that token's covered bytes lie inside this
        /// window, the reply leaves them out and answers `continued` with
        /// `text: ""`; otherwise the reply is the full window. Same
        /// format/source rule as `continuity`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub continue_from: Option<String> => Field::new(None::<String>),
        /// Ask for confirmed file marks over the full read window.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub named_files: bool => Field::new(false),
        /// With named files, ask for confirmed commit marks over the full window.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub named_commits: bool => Field::new(false),
        /// With named files, ask for confirmed folder marks over the full window.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub named_folders: bool => Field::new(false),
        /// With named files, mark pictures attached to sent prompts.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub prompt_pictures: bool => Field::new(false),
        #[serde(skip)]
        #[schemars(skip)]
        pub(crate) named_files_capture: Option<crate::api::named_files::ReadCapture> => Field::new(None::<crate::api::named_files::ReadCapture>),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneReportAgentParams => PaneReportAgentProjection {
        pub pane_id: String => Field::new(String::new()).input(binding::pane_id()),
        pub source: String => Field::new(String::new()).input(binding::source()),
        pub agent: String => Field::new(String::new()).input(binding::text("agent", "LABEL").required()),
        pub state: PaneAgentState => Field::new(PaneAgentState::Unknown).input(binding::state()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub message: Option<String> => Field::new(None).input(binding::optional_text("message", "TEXT")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub seq: Option<u64> => Field::new(None).input(binding::number("seq", "N")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent_session_id: Option<String> => Field::new(None).input(binding::optional_text("agent-session-id", "ID")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent_session_path: Option<String> => Field::new(None).input(binding::optional_text("agent-session-path", "PATH").path()),
        /// Command that resumes this agent's session after a Herdr restart. The
        /// first element must be a plain command name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub resume_argv: Option<Vec<String>> => Field::new(None).input(binding::resume()),
        /// With `state: idle`, the user cancelled the run rather than it
        /// finishing: the pane goes idle with no completion, toast, or sound.
        /// Ignored with any other state. Honored only by servers that declare
        /// `agent_report_cancelled`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub cancelled: bool => Field::new(false),
        /// The local-socket sender, filled in by the server; never read from
        /// or written to the wire.
        #[serde(skip)]
        #[schemars(skip)]
        pub peer: Option<crate::api::RequestPeer> => Field::new(None::<crate::api::RequestPeer>),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneReportAgentSessionParams => PaneReportSessionProjection {
        pub pane_id: String => Field::new(String::new()).input(binding::pane_id()),
        pub source: String => Field::new(String::new()).input(binding::source()),
        pub agent: String => Field::new(String::new()).input(binding::text("agent", "LABEL").required()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub seq: Option<u64> => Field::new(None).input(binding::number("seq", "N")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent_session_id: Option<String> => Field::new(None).input(binding::optional_text("agent-session-id", "ID")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent_session_path: Option<String> => Field::new(None).input(binding::optional_text("agent-session-path", "PATH").path()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub session_start_source: Option<String> => Field::new(None).input(binding::optional_text("session-start-source", "SOURCE")),
        /// Command that resumes this agent's session after a Herdr restart. The
        /// first element must be a plain command name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub resume_argv: Option<Vec<String>> => Field::new(None).input(binding::resume()),
        /// The local-socket sender, filled in by the server; never read from
        /// or written to the wire.
        #[serde(skip)]
        #[schemars(skip)]
        pub peer: Option<crate::api::RequestPeer> => Field::new(None::<crate::api::RequestPeer>),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneReportMetadataParams => PaneMetadataProjection {
        pub pane_id: String => Field::new(String::new()).input(binding::pane_id()),
        pub source: String => Field::new(String::new()).input(binding::source()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String> => Field::new(None).input(binding::optional_text("agent", "LABEL")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub applies_to_source: Option<String> => Field::new(None).input(binding::optional_text("applies-to-source", "ID")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub title: Option<String> => Field::new(None).input(binding::optional_text("title", "TEXT").configure(|arg| arg.conflicts_with("clear-title"))),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub display_agent: Option<String> => Field::new(None).input(binding::optional_text("display-agent", "TEXT").configure(|arg| arg.conflicts_with("clear-display-agent"))),
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        pub state_labels: HashMap<String, String> => Field::new(HashMap::new()).input(binding::state_label().configure(|arg| arg.conflicts_with("clear-state-labels"))),
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        #[schemars(schema_with = "super::common::metadata_token_patch_schema")]
        pub tokens: HashMap<String, Option<String>> => Field::new(HashMap::new()).input(binding::token()).input(binding::clear_token()),
        #[serde(default)]
        pub clear_title: bool => Field::new(false).input(binding::boolean("clear-title", true)),
        #[serde(default)]
        pub clear_display_agent: bool => Field::new(false).input(binding::boolean("clear-display-agent", true)),
        #[serde(default)]
        pub clear_state_labels: bool => Field::new(false).input(binding::boolean("clear-state-labels", true)),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub seq: Option<u64> => Field::new(None).input(binding::number("seq", "N")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(range(min = 1, max = 86_400_000))]
        pub ttl_ms: Option<u64> => Field::new(None).input(binding::number("ttl-ms", "N")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneClearAgentAuthorityParams {
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneReleaseAgentParams => PaneReleaseProjection {
        pub pane_id: String => Field::new(String::new()).input(binding::pane_id()),
        pub source: String => Field::new(String::new()).input(binding::source()),
        pub agent: String => Field::new(String::new()).input(binding::text("agent", "LABEL").required()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub seq: Option<u64> => Field::new(None).input(binding::number("seq", "N")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaneCloseBy {
    Desk,
    Phone,
    Cli,
    Api,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DebriefOutcome {
    Finished,
    Skipped,
    Abandoned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CloseDebrief {
    pub outcome: DebriefOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memories: Option<u64>,
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PaneCloseParams => PaneCloseProjection {
        pub pane_id: String => Field::new(String::new()).input(binding::pane_id()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub by: Option<PaneCloseBy> => Field::new(Some(PaneCloseBy::Cli)),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reason: Option<String> => Field::new(None::<String>),
    }
}

impl PaneCloseParams {
    pub fn new(pane_id: impl Into<String>) -> Self {
        Self {
            pane_id: pane_id.into(),
            by: None,
            reason: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneInfo {
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub private: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_rig: Option<crate::api::private_panes::PrivateRig>,
    /// Opaque identity for the lifetime of a private pane, including live upgrades.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_instance: Option<String>,
    /// Unix seconds of the last delivered input or observed foreground-job change.
    /// Output and terminal-generated responses do not advance this clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_or_command_at: Option<u64>,
    /// Always serialized: the last agent's kind after exit, or null until an agent ends.
    #[serde(default)]
    pub ended_agent: Option<String>,
    /// Always serialized: null means no starter; absence means an older server.
    #[serde(default)]
    pub started_by: Option<PaneStartedBy>,
    /// Always serialized: a launcher-supplied starter on another server, or null.
    #[serde(default)]
    pub claimed_starter: Option<ClaimedPaneStarter>,
    pub pane_id: String,
    /// Copyable <reach>/<pane_id> accepted wherever a pane ID is accepted.
    /// Omitted for private panes and servers without a usable websocket_api.reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_ref: Option<String>,
    pub terminal_id: String,
    pub workspace_id: String,
    pub tab_id: String,
    pub focused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_title_stripped: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_agent: Option<String>,
    pub agent_status: AgentStatus,
    /// The current idle completed work. Always serialized; null means no completion.
    #[serde(default)]
    pub completion_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub state_labels: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[schemars(schema_with = "super::common::metadata_token_values_schema")]
    pub tokens: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<AgentSessionInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll: Option<PaneScrollInfo>,
    /// Whether the pane's live terminal state currently reports mouse input.
    /// Additive: payloads from older servers omit this and deserialize false.
    #[serde(default)]
    pub mouse_tracking: bool,
    /// Whether the pane's live terminal state currently uses the alternate screen.
    /// Additive: payloads from older servers omit this and deserialize false.
    #[serde(default)]
    pub alternate_screen: bool,
    /// Unix seconds at which `agent_status` last changed for this pane.
    ///
    /// This server always sends it, so a client that has just connected can
    /// date a status it never watched change. Additive and optional rather
    /// than a plain integer: payloads from older servers omit it, and absent
    /// has to stay distinguishable from a real timestamp so a client renders
    /// no age instead of an age measured from the unix epoch.
    ///
    /// This always dates exactly the `agent_status` in the same payload, never
    /// some other status the pane held earlier.
    ///
    /// A pane's dates also name its transitions: every change of the reported
    /// status is dated later than anything the pane reported before, even when
    /// two changes fall inside one second, so a client can tell two
    /// transitions apart by their dates alone. A burst of changes can run the
    /// date a few seconds ahead of the wall clock until the clock passes it.
    /// The guarantee crosses a live handoff between servers that keep it; a
    /// handoff back to a server that predates it may reuse a date inside that
    /// run-ahead.
    ///
    /// The captured status and date remain the reported pair during a restore
    /// window, until classification or its 15-second deadline. Provisional
    /// readings and display-only changes do not publish another pair. A
    /// classification matching the captured status keeps its date, including
    /// after provisional readings of another status; this is not a transition.
    /// A differing classification publishes one new pair with a date past the
    /// published floor. A differing deadline resolution uses the deadline or
    /// the next date past that floor, whichever is later.
    ///
    /// An unresolved legacy window may already have published newer
    /// placeholders. Importing it rebases the captured pair once past that
    /// published floor. A marked window from this server preserves its pair
    /// across further handoffs; a settled legacy claim preserves its current
    /// reported pair. Desktop TUI snapshots independently use live detection.
    ///
    /// Every change of the reported status restamps this, including a Done to
    /// Idle change caused by the pane being seen at the desk rather than by
    /// the agent. A client that folds read-driven transitions without ageing
    /// its own rows should expect an age seeded from here to be at most as old
    /// as the last desk read of that pane, not to match its own stamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_status_changed_at: Option<u64>,
    /// Whether the user has pinned this pane, as `pane.set_pinned` and
    /// `herdr pane pin` set it.
    ///
    /// Always serialized, unlike the optional presentation fields: a client
    /// reads the absence of this key as a server that predates the pin and
    /// offers no pinning at all, so `false` has to stay distinguishable from
    /// "this server has no such notion".
    ///
    /// The pin is the user's own mark. It is theirs to set: read it freely,
    /// and write it only when the user asks for it.
    #[serde(default)]
    pub pinned: bool,
    /// Always serialized: null is unflagged; an absent key means no flag capability.
    #[serde(default)]
    pub flag: Option<PaneFlag>,
    /// Open password requests, soonest expiry first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub password_requests: Vec<crate::password_request::PasswordRequestInfo>,
    /// Active password graces, soonest expiry first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub password_graces: Vec<crate::password_request::PasswordGraceInfo>,
    /// The local SSH command when this pane is available for manual password entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub far_shell: Option<crate::password_prompt::FarShell>,
    /// Who wrote the standing `label`, when it was not a person.
    ///
    /// Always serialized, like `pinned` and for the same reason: a client
    /// reads the absence of this key as a server that keeps no provenance
    /// at all, so a null — a name a person or a skill gave — has to stay
    /// distinguishable from "this server has no such notion".
    #[serde(default)]
    pub label_source: Option<LabelSource>,
    /// Unix seconds at which the standing `label` was written.
    ///
    /// Always serialized, for the same reason. Null when no label stands,
    /// and on a label restored from a session captured before the write
    /// time was kept.
    #[serde(default)]
    pub label_at: Option<u64>,
    /// ISO 8601 timestamp of the newest prompt covered by a keep verdict for
    /// the standing label. Null before a verdict, or after a label or session change.
    #[serde(default)]
    pub name_kept_through: Option<String>,
    pub revision: u64,
}

/// The public pane that started this terminal, or a retained closed starter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum PaneStartedBy {
    Pane { pane_id: String },
    Closed { closed: Box<ClosedPaneStarter> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ClosedPaneStarter {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<PaneStartedBy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ClaimedPaneStarter {
    pub pane_ref: String,
}

/// What a pane's session record says was asked of it.
///
/// Read from the harness's own file of the conversation, never from the
/// screen: the person's words, or a supervising agent's, and never the
/// agent's tool traffic or its results. Human queued asks are prompts; the
/// newest compaction excerpt is separate summary evidence. Every field is
/// always serialized, so a client reads a null as a real absence rather
/// than as a server that has nothing to say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PromptTrail {
    /// The harness whose record this was read from.
    pub agent: PromptTrailAgent,
    /// The first real prompt of the conversation, cut to about four hundred
    /// code points. Null when the record holds no prompt at all.
    pub first: Option<TrailPrompt>,
    /// The same cleaned prompt as `first`, with room for more of its text.
    /// Always serialized. Null when the record holds no prompt at all.
    #[serde(default)]
    pub opening: Option<TrailOpening>,
    /// Copies of up to the first two pictures in the opening prompt, in record order.
    /// Agy copies can come from the validated conversation's upload directory.
    /// Null when not requested and empty when no pictures could be served.
    #[serde(default)]
    pub pictures: Option<Vec<TrailPicture>>,
    /// The last three real prompts, oldest first, each cut to about two
    /// hundred and forty code points. The first prompt appears here too
    /// while it is still among the last three.
    pub recent: Vec<TrailPrompt>,
    /// Up to nine real prompts immediately before `recent`, oldest first,
    /// cut to the same length. Together the windows hold min(count, 12)
    /// prompts; the first prompt appears in either window when it falls there.
    #[serde(default)]
    pub earlier: Vec<TrailPrompt>,
    /// A nonempty work or request section from the newest compaction summary.
    /// Null without an eligible section and always null for Codex.
    #[serde(default)]
    pub summary: Option<TrailSummary>,
    /// The title the harness wrote for this conversation, when it wrote one
    /// worth reading. Null for a harness that writes none, and for a
    /// fallback title that says nothing the prompts do not.
    pub title: Option<String>,
    /// Real prompts in the record, including human queued asks.
    pub count: u32,
    /// Unix seconds at which the newest real prompt arrived, as the harness
    /// dated it. Null when the record dates nothing.
    pub newest_at: Option<u64>,
}

/// The opening prompt, whole through 4,300 code points and split above that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TrailOpening {
    /// The whole prompt, or the first 4,000 code points trimmed at the cut.
    pub head: String,
    /// The last 300 code points trimmed at the cut, or null for a whole prompt.
    pub tail: Option<String>,
    /// The number of code points between the cuts, or zero for a whole prompt.
    pub omitted: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PanePromptTrailParams {
    pub pane_id: String,
    /// Include copies of the opening prompt's pictures.
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub pictures: bool,
}

/// A JPEG copy of an opening prompt picture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TrailPicture {
    pub media_type: TrailPictureMediaType,
    /// Standard padded base64, at most 400,000 characters.
    pub data: String,
    /// Copy width as displayed, at most 768 pixels.
    pub width: u32,
    /// Copy height as displayed, at most 768 pixels.
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub enum TrailPictureMediaType {
    #[serde(rename = "image/jpeg")]
    Jpeg,
}

/// One prompt of a trail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TrailPrompt {
    /// The prompt as it was asked, whitespace collapsed and cut to the
    /// length its place in the trail allows.
    pub text: String,
    /// Unix seconds at which the harness recorded it, when it recorded one.
    pub at: Option<u64>,
}

/// A compact excerpt of the newest harness-written compaction summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TrailSummary {
    /// Cleaned prose, at most 480 code points, excluding fenced code and
    /// sections titled All user messages, Files and Code Sections, or
    /// Key Technical Concepts.
    pub text: String,
    /// Unix seconds at which the harness recorded this summary, when known.
    pub at: Option<u64>,
    /// Which part of the summary supplied the excerpt.
    pub kind: TrailSummaryKind,
}

/// The selected source within a compaction summary, in preference order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TrailSummaryKind {
    Current,
    Request,
    /// Retained for wire compatibility; the server never produces this kind.
    Head,
}

/// A harness whose session record a trail can be read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PromptTrailAgent {
    Claude,
    Codex,
    Pi,
    Agy,
}

/// Why a pane has no trail. Never an error: a pane with no trail is an
/// ordinary pane, and a client reads it from the screen instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PromptTrailReason {
    /// The pane reports no agent session — a plain shell, or a pane whose
    /// harness never reported one.
    NoSession,
    /// The pane reports a session for a harness whose records this server
    /// does not read.
    UnsupportedAgent,
    /// The record the session names is not on this desk.
    NoRecord,
    /// The record is there but could not be read within its bounds.
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneScrollInfo {
    pub offset_from_bottom: u64,
    pub max_offset_from_bottom: u64,
    pub viewport_rows: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneProcessInfo {
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_process_group_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tty: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreground_processes: Vec<PaneProcessInfoProcess>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneProcessInfoProcess {
    pub pid: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv0: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmdline: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneSwapResult {
    pub changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<PaneSwapReason>,
    pub source_pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_pane_id: Option<String>,
    pub focused_pane_id: String,
    pub layout: PaneLayoutSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaneSwapReason {
    NoNeighbor,
    SamePane,
    NotFound,
    CrossTab,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneMoveResult {
    pub changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<PaneMoveReason>,
    pub previous_pane_id: String,
    pub previous_workspace_id: String,
    pub previous_tab_id: String,
    pub pane: Box<PaneInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_layout: Option<Box<PaneLayoutSnapshot>>,
    pub target_layout: Box<PaneLayoutSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_workspace: Option<super::WorkspaceInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_tab: Option<super::TabInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_tab_id: Option<String>,
    pub focused_pane_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaneMoveReason {
    SameTab,
    ZoomedTab,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneZoomResult {
    pub changed: bool,
    pub zoom_changed: bool,
    pub focus_changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<PaneZoomReason>,
    pub pane_id: String,
    pub focused_pane_id: String,
    pub zoomed: bool,
    pub layout: PaneLayoutSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaneZoomReason {
    SinglePane,
    AlreadyZoomed,
    AlreadyUnzoomed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneLayoutSnapshot {
    #[serde(flatten)]
    pub privacy: super::EventPrivacy,
    pub workspace_id: String,
    pub tab_id: String,
    pub zoomed: bool,
    pub area: PaneLayoutRect,
    pub focused_pane_id: String,
    pub panes: Vec<PaneLayoutPane>,
    pub splits: Vec<PaneLayoutSplit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneLayoutRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneLayoutPane {
    #[serde(flatten)]
    pub privacy: super::EventPrivacy,
    pub pane_id: String,
    pub focused: bool,
    pub rect: PaneLayoutRect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneLayoutSplit {
    pub id: String,
    pub direction: SplitDirection,
    pub ratio: f32,
    pub rect: PaneLayoutRect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneNeighborResult {
    pub pane_id: String,
    pub direction: PaneDirection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neighbor_pane_id: Option<String>,
    pub layout: PaneLayoutSnapshot,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneEdgesResult {
    pub pane_id: String,
    pub left: bool,
    pub right: bool,
    pub up: bool,
    pub down: bool,
    pub layout: PaneLayoutSnapshot,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFocusDirectionResult {
    pub changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<PaneFocusDirectionReason>,
    pub source_pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_pane_id: Option<String>,
    pub layout: PaneLayoutSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaneFocusDirectionReason {
    NoNeighbor,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneResizeResult {
    pub changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<PaneResizeReason>,
    pub pane_id: String,
    pub focused_pane_id: String,
    pub layout: PaneLayoutSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaneResizeReason {
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneReadResult {
    #[serde(flatten)]
    pub privacy: super::EventPrivacy,
    pub pane_id: String,
    pub workspace_id: String,
    pub tab_id: String,
    /// Current terminal width in columns. Older servers omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    pub source: ReadSource,
    pub format: ReadFormat,
    pub text: String,
    pub revision: u64,
    pub truncated: bool,
    /// Echoed on offset reads: the requested offset_from_bottom clamped at
    /// the top of scrollback. Absent when the request carried no offset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_offset: Option<u64>,
    /// Echoed on offset reads: whether content remains above the returned
    /// window. Absent when the request carried no offset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_more: Option<bool>,
    /// Whether the pane was on the alternate screen when this window was
    /// read, sampled with the window's text so no output lands between
    /// them. `pane.read` replies from servers advertising
    /// `capabilities.read_alternate_screen` always carry it; older servers
    /// and `agent.read` omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alternate_screen: Option<bool>,
    /// Present when the request asked `continuity` and the text has a
    /// covered part worth naming: everything after its first line feed,
    /// at least 256 bytes. Computed over the full window text, also on a
    /// `continued` reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuity: Option<PaneReadContinuity>,
    /// Present only when the request's `continue_from` was proved: `text`
    /// is then `""`, and the window's text is `before`, the token's covered
    /// bytes, then `after`. Every other field describes the full window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continued: Option<PaneReadContinued>,
    /// Complete placement list for the full read window, including continued text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pictures: Option<Vec<PanePicture>>,
    /// Complete file mark list for the full read window, including continued text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<NamedFileMark>>,
    /// Confirmed commit marks over the full window, including continued text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commits: Option<Vec<NamedCommitMark>>,
    /// Complete folder mark list for the full read window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folders: Option<Vec<NamedFileMark>>,
    /// Confirmed prompt picture labels in the full window, including continued text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_pictures: Option<Vec<PromptPictureMark>>,
    /// GitHub issues URL prefix for the pane's working checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub issue_base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_px: Option<[u32; 2]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PanePictureParams {
    pub pane_id: String,
    pub fingerprint: String,
    pub width_px: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFilesEntry {
    pub id: String,
    pub name: String,
    pub path: String,
    pub printed: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_ms: Option<i64>,
    pub seq: u64,
    pub gone: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub written: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub record: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneChangesParams {
    pub pane_id: String,
    #[serde(default)]
    pub count_only: bool,
    /// A checkout id this pane was given by `pane.checkouts`; the pane's own
    /// checkout when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneChangeOpenParams {
    pub pane_id: String,
    pub id: String,
}

pub type PaneChangeHunksParams = PaneChangeOpenParams;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChangeCheckout {
    pub id: String,
    pub name: String,
    pub branch: Option<String>,
    pub default_branch: Option<String>,
    pub on_default: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Edited,
    New,
    Deleted,
    Renamed,
    Submodule,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChangedFile {
    pub id: String,
    pub path: String,
    pub printed: String,
    pub kind: ChangeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binary: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub untracked: bool,
    pub uncommitted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub written: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WrittenState {
    None,
    Reading,
    Ready,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChangeListReason {
    NoCheckout,
    GitFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneChangeList {
    pub checkout: Option<ChangeCheckout>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<ChangedFile>>,
    pub total: usize,
    pub hidden: usize,
    pub partial: bool,
    pub age_ms: u64,
    pub took_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<ChangeListReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub written: Option<WrittenState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneChange {
    pub id: String,
    #[serde(flatten)]
    pub result: ChangeOpenResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ChangeOpenResult {
    Pending {
        pending: bool,
        retry_ms: u64,
    },
    Ready {
        path: String,
        kind: ChangeKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        patch: Option<String>,
        bytes: u64,
        truncated: bool,
        hash: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        binary: bool,
        /// The old gitlink commit for a submodule patch, when available.
        /// Ordinary binary patches omit this field.
        #[serde(skip_serializing_if = "Option::is_none")]
        from_commit: Option<String>,
        /// The new gitlink commit for a submodule patch, when available.
        /// Ordinary binary patches omit this field.
        #[serde(skip_serializing_if = "Option::is_none")]
        to_commit: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        age_ms: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        retry_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneChangeHunks {
    pub id: String,
    #[serde(flatten)]
    pub result: ChangeHunksResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ChangeHunksResult {
    Pending { pending: bool, retry_ms: u64 },
    Ready(Box<ChangeHunks>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChangeHunks {
    pub path: String,
    pub kind: ChangeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hunks: Option<Vec<ChangeHunk>>,
    pub total: u64,
    pub removed_bytes: u64,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub whole: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binary: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_commit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChangeHunk {
    pub old_start: u64,
    pub old_lines: u64,
    pub new_start: u64,
    pub new_lines: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub old_no_newline: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub new_no_newline: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed_cut: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileOpenParams {
    pub pane_id: String,
    pub file_id: String,
    /// An object place specifies exactly one of line, from_byte, and before_byte. Other fields are ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<PaneFilePlace>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_px: Option<u32>,
    /// Request the advertised preview level for additional file kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<u32>,
    /// Optional parts of the reply the client draws, read only beside
    /// `preview: 2`. The server ignores words it does not know.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accept: Vec<String>,
}

impl PaneFileOpenParams {
    pub fn accepts(&self, part: &str) -> bool {
        self.preview == Some(2) && self.accept.iter().any(|word| word == part)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileLinksParams {
    pub pane_id: String,
    pub file_id: String,
    pub version: String,
    pub start_byte: u64,
    pub end_byte: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileLink {
    pub id: String,
    #[serde(flatten)]
    pub part: NamedFilePart,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<NamedFileLocation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileStatParams {
    pub pane_id: String,
    pub file_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileChunkParams {
    pub pane_id: String,
    pub file_id: String,
    pub version: String,
    pub offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileBytesParams {
    pub pane_id: String,
    pub file_id: String,
    pub version: String,
    /// Any byte offset. One at or past the end of the file returns no bytes.
    pub offset: u64,
    /// The advertised limit when absent. A larger length is cut to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileTicketParams {
    pub pane_id: String,
    pub file_id: String,
    /// The version from an open when issuing a ticket. Provide exactly one of version and ticket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The existing ticket when renewing it. Provide exactly one of version and ticket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileTicketDropParams {
    pub ticket: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileSearchParams {
    pub pane_id: String,
    pub query: String,
    /// A checkout id this pane was given by `pane.checkouts`; the pane's own
    /// checkout when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileRelatedParams {
    pub pane_id: String,
    pub file_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CheckoutFile {
    pub id: String,
    pub path: String,
    pub printed: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FileSearchMatch {
    #[serde(flatten)]
    pub file: CheckoutFile,
    /// The pane's Named file id for the same path on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub named: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub written: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RelatedHistoryFile {
    #[serde(flatten)]
    pub file: CheckoutFile,
    pub count: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileSearch {
    pub checkout: Option<ChangeCheckout>,
    pub files: Vec<FileSearchMatch>,
    pub total: usize,
    pub partial: bool,
    pub age_ms: u64,
    pub took_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<ChangeListReason>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PaneTreeParams {
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    /// Include untracked and ignored entries in a checkout level.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all_files: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
/// Pending and failed replies omit the listing, its kind, folder, and counts.
pub struct PaneTree {
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub listing: Option<TreeListing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkout: Option<ChangeCheckout>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// True only while the listing is being prepared. Carries retry_ms.
    pub partial: bool,
    pub age_ms: u64,
    pub took_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// A settled failure has a reason and omits the listing and retry_ms.
    pub reason: Option<ChangeListReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TreeListing {
    Tree {
        folder: TreeFolder,
        entries: Vec<TreeEntry>,
    },
    Flat {
        folder: TreeFolder,
        files: Vec<FlatFile>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TreeFolder {
    /// Omitted at the checkout root and for a pane's own flat listing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TreeEntry {
    Folder {
        id: String,
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        changed: Option<usize>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        untracked: bool,
    },
    File {
        id: String,
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        change: Option<TreeChange>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        untracked: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TreeChange {
    pub kind: ChangeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FlatFile {
    pub id: String,
    pub name: String,
    pub folder: String,
    pub modified_ms: i64,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FileCheckout {
    pub id: String,
    pub name: String,
    pub branch: Option<String>,
    /// The opened file's slash-separated path relative to this checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneCheckoutsParams {
    pub pane_id: String,
}

/// One checkout a pane reaches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CheckoutEntry {
    pub id: String,
    /// The folder name of the repository's main checkout.
    pub repo: String,
    pub name: String,
    pub branch: Option<String>,
    pub default_branch: Option<String>,
    pub on_default: bool,
    /// Sent as true for the checkout that holds the pane's working folder.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own: bool,
    /// Sent as true for a repository's main checkout.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub main: bool,
    /// Sent as true for a settled work checkout of the asking pane.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work: bool,
    /// Commits on HEAD that the local default branch does not hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ahead: Option<u64>,
    /// As `pane.changes` with `count_only`; left out until counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneCheckouts {
    /// Left out, with `more`, until the list itself is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkouts: Option<Vec<CheckoutEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more: Option<usize>,
    /// Further Named repositories beyond reach. Sixteen means sixteen or more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut: Option<usize>,
    pub partial: bool,
    pub age_ms: u64,
    pub took_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneWorkParams {
    pub pane_id: String,
    #[serde(default)]
    pub count_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneWorkSearchParams {
    pub pane_id: String,
    pub query: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkSearchGroup {
    pub checkout: WorkCheckout,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<FileSearchMatch>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<ChangeListReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneWorkSearch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<WorkSearchGroup>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more: Option<usize>,
    pub partial: bool,
    pub age_ms: u64,
    pub took_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<ChangeListReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkReason {
    Own,
    Started,
    Named,
    Written,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkPane {
    pub id: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkCheckout {
    #[serde(flatten)]
    pub checkout: ChangeCheckout,
    pub repo: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkSection {
    pub checkout: WorkCheckout,
    pub why: Vec<WorkReason>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub panes: Vec<WorkPane>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ahead: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<ChangedFile>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cut: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<ChangeListReason>,
    /// Written rows included in total, including rows beyond the reply's file limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OutsideFile {
    pub id: String,
    pub name: String,
    pub path: String,
    pub written_ms: u64,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OutsideFiles {
    pub total: usize,
    pub files: Vec<OutsideFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cut: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct BlockedCheckout {
    pub name: String,
    pub path: String,
    pub why: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panes: Vec<WorkPane>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkFolder {
    pub name: String,
    pub path: String,
    /// Why the server cannot list this working folder. Omitted when it can.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneWork {
    /// Refused checkouts occupied by this pane or a pane it started, own first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked: Vec<BlockedCheckout>,
    /// The pane's working folder when it sits outside any checkout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<WorkFolder>,
    /// Whether Named has a file other than a session record, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub named: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sections: Option<Vec<WorkSection>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden: Option<usize>,
    /// Checkouts still waiting for discovery, facts or counts. Failed reads have settled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more: Option<usize>,
    /// The reply is missing requested information or showing a section whose answer needs a refresh.
    pub partial: bool,
    pub age_ms: u64,
    pub took_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_ms: Option<u64>,
    /// `no_checkout` when there is no work, or `git_failed` when reading the own checkout failed before its facts were known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<ChangeListReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub written: Option<WrittenState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outside: Option<OutsideFiles>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneCommitsParams {
    pub pane_id: String,
    /// A checkout id this pane was given by `pane.checkouts`; the pane's own
    /// checkout when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LandedCommit {
    pub id: String,
    pub short: String,
    pub subject: String,
    /// The committer's time, in seconds since 1970 UTC.
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneCommits {
    pub checkout: Option<ChangeCheckout>,
    /// Left out, with `more`, while the commits are not known yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed: Option<Vec<LandedCommit>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more: Option<bool>,
    pub partial: bool,
    pub age_ms: u64,
    pub took_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<ChangeListReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneCommitCardParams {
    pub pane_id: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NamedCommitMark {
    pub id: String,
    pub parts: Vec<NamedFilePart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneNamedCommits {
    pub groups: Vec<NamedCommitGroup>,
    pub pending: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_ms: Option<u64>,
    pub age_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NamedCommitGroup {
    pub checkout: CheckoutEntry,
    pub commits: Vec<LandedCommit>,
    pub more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum PaneCommitFiles {
    Pending {
        pending: bool,
        retry_ms: u64,
    },
    Ready {
        files: Vec<CommitFile>,
        total: usize,
        hidden: usize,
        more: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CommitFile {
    pub id: String,
    pub path: String,
    pub kind: ChangeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneCommit {
    pub id: String,
    #[serde(flatten)]
    pub result: CommitCardResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum CommitCardResult {
    Pending { pending: bool, retry_ms: u64 },
    Ready(Box<CommitCard>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CommitCard {
    pub short: String,
    pub subject: String,
    /// The whole message, subject included, cut at a line end within
    /// 65,536 bytes.
    pub message: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    pub at: i64,
    /// True when the local default branch holds the commit.
    pub landed: bool,
    /// GitHub issues URL prefix for the commit's checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub issue_base: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneLineChangeParams {
    pub pane_id: String,
    pub file_id: String,
    /// The line's number in the working file, from 1.
    pub line: u64,
    /// The version of the text the client shows.
    pub version: String,
}

/// A commit as a line's last change or a row of a file's history gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HistoryCommit {
    pub id: String,
    pub short: String,
    pub subject: String,
    /// The committer's time, in seconds since 1970 UTC.
    pub at: i64,
    /// True when the local default branch holds the commit.
    pub landed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum PaneLineChange {
    Pending {
        line: u64,
        pending: bool,
        retry_ms: u64,
    },
    /// The file is not one git tracks in a checkout the pane reaches.
    Unavailable {
        checkout: Option<ChangeCheckout>,
        reason: ChangeListReason,
    },
    /// The line is not committed yet.
    Uncommitted { line: u64, uncommitted: bool },
    Ready {
        line: u64,
        commit: HistoryCommit,
        /// The line's number in that commit's version of the file.
        line_then: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneCommitChangeParams {
    pub pane_id: String,
    /// A commit id this pane was given.
    pub id: String,
    pub file_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommitChangeKind {
    Edited,
    New,
    Deleted,
    Renamed,
    Submodule,
    /// The commit did not touch the file.
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneCommitChange {
    pub id: String,
    #[serde(flatten)]
    pub result: CommitChangeResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum CommitChangeResult {
    Pending { pending: bool, retry_ms: u64 },
    Ready(Box<CommitChange>),
}

/// What one commit did to one file, against its first parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CommitChange {
    /// The file's path in that commit.
    pub path: String,
    pub kind: CommitChangeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
    pub bytes: u64,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileHistoryParams {
    pub pane_id: String,
    pub file_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum PaneFileHistory {
    /// The file is not one git tracks in a checkout the pane reaches.
    Unavailable {
        checkout: Option<ChangeCheckout>,
        commits: Vec<HistoryCommit>,
        more: bool,
        partial: bool,
        age_ms: u64,
        took_ms: u64,
        reason: ChangeListReason,
    },
    Listed {
        /// Left out, with `more`, while the history is not known yet.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commits: Option<Vec<HistoryCommit>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        more: Option<bool>,
        partial: bool,
        age_ms: u64,
        took_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneNameFindParams {
    pub pane_id: String,
    pub name: String,
    pub file_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NameMatch {
    #[serde(flatten)]
    pub file: CheckoutFile,
    pub line: u64,
    /// The line without its line end, at most 240 bytes, cut around the name.
    pub text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub definition: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneNameFind {
    pub checkout: Option<ChangeCheckout>,
    pub matches: Vec<NameMatch>,
    /// Lines that hold the name, counted up to 10,000.
    pub total: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub total_capped: bool,
    pub partial: bool,
    pub age_ms: u64,
    pub took_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ChangeListReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileRelated {
    pub checkout: Option<ChangeCheckout>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pair: Option<Vec<CheckoutFile>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub together: Option<Vec<RelatedHistoryFile>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<Vec<CheckoutFile>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder_total: Option<usize>,
    pub partial: bool,
    pub age_ms: u64,
    pub took_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<ChangeListReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
#[schemars(transform = reject_conflicting_place_selectors)]
pub enum PaneFilePlace {
    Edge(PaneFileEdge),
    Line {
        line: std::num::NonZeroU64,
    },
    FromByte {
        from_byte: u64,
    },
    BeforeByte {
        before_byte: u64,
    },
    /// The server rejects conflicting selectors as invalid_params.
    #[serde(skip)]
    ConflictingSelectors,
}

fn reject_conflicting_place_selectors(schema: &mut schemars::Schema) {
    schema.insert(
        "not".into(),
        serde_json::json!({
            "type": "object",
            "anyOf": [
                {"required": ["line", "from_byte"]},
                {"required": ["line", "before_byte"]},
                {"required": ["from_byte", "before_byte"]}
            ]
        }),
    );
}

impl<'de> Deserialize<'de> for PaneFilePlace {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::{de::Error as _, Deserialize};
        use serde_json::Value;

        // Keep explicit null and invalid values present for the conflict check.
        fn present<'de, D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<Value>, D::Error> {
            Value::deserialize(deserializer).map(Some)
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Input {
            Edge(PaneFileEdge),
            Object {
                #[serde(default, deserialize_with = "present")]
                line: Option<Value>,
                #[serde(default, deserialize_with = "present")]
                from_byte: Option<Value>,
                #[serde(default, deserialize_with = "present")]
                before_byte: Option<Value>,
            },
        }

        let (line, from_byte, before_byte) = match Input::deserialize(deserializer)? {
            Input::Edge(edge) => return Ok(Self::Edge(edge)),
            Input::Object {
                line,
                from_byte,
                before_byte,
            } => (line, from_byte, before_byte),
        };
        match (line, from_byte, before_byte) {
            (Some(value), None, None) => {
                serde_json::from_value(value).map(|line| Self::Line { line })
            }
            (None, Some(value), None) => {
                serde_json::from_value(value).map(|from_byte| Self::FromByte { from_byte })
            }
            (None, None, Some(value)) => {
                serde_json::from_value(value).map(|before_byte| Self::BeforeByte { before_byte })
            }
            (None, None, None) => return Err(D::Error::custom("missing pane file place selector")),
            _ => return Ok(Self::ConflictingSelectors),
        }
        .map_err(D::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaneFileEdge {
    Start,
    End,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileInfo {
    #[serde(skip)]
    #[schemars(skip)]
    pub(crate) checkout: Option<Box<FileCheckout>>,
    #[serde(skip)]
    #[schemars(skip)]
    pub(crate) prompt_picture: Option<Box<PromptPicture>>,
    pub name: String,
    pub path: String,
    pub size: u64,
    pub modified_ms: i64,
    pub version: String,
    pub kind: PaneFileKind,
    pub media_type: String,
    pub exportable: bool,
    /// The format `pane.file.info` reads this file as, an opaque word.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Open this text file on its info, with the source second.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub info_first: bool,
    /// The media type of the 3D model a text file holds, for a client that accepts models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneFileKind {
    Text,
    Image,
    Svg,
    Other,
    Audio,
    Video,
    Pdf,
    Archive,
    Model,
    /// A future kind received by a client.
    #[serde(other, skip_serializing)]
    Unknown,
}

impl schemars::JsonSchema for PaneFileKind {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "PaneFileKind".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "description": "The file kind. Clients accept future kind strings.",
            "examples": ["text", "image", "svg", "other", "audio", "video", "pdf", "archive", "model"]
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileImage {
    pub media_type: PanePictureMediaType,
    pub px: [u32; 2],
    pub source_px: [u32; 2],
    pub data_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileOriginal {
    pub media_type: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub px: Option<[u32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animated: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneFileArchiveFormat {
    #[serde(rename = "zip")]
    Zip,
    #[serde(rename = "tar")]
    Tar,
    #[serde(rename = "tar.gz")]
    TarGz,
    /// A future format received by a client.
    #[serde(other, skip_serializing)]
    Unknown,
}

impl schemars::JsonSchema for PaneFileArchiveFormat {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "PaneFileArchiveFormat".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "description": "The archive format. Clients accept future format strings.",
            "examples": ["zip", "tar", "tar.gz"]
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileArchive {
    pub format: PaneFileArchiveFormat,
    pub entries: Vec<PaneFileArchiveEntry>,
    pub more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileArchiveEntry {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_ms: Option<i64>,
    pub dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileText {
    pub content: String,
    pub start_byte: u64,
    pub end_byte: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_line: Option<u64>,
    pub more_before: bool,
    pub more_after: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PromptPictureMark {
    pub id: String,
    pub parts: Vec<NamedFilePart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PromptPicture {
    pub index: usize,
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NamedFileMark {
    pub id: String,
    pub parts: Vec<NamedFilePart>,
    /// The path has a space between its two parts, on neither of their rows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub space_at_break: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<NamedFileLocation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NamedFilePart {
    /// Zero-based line in the plain full read window.
    pub line: usize,
    /// Inclusive UTF-16 offset on the line.
    pub start: usize,
    /// Exclusive UTF-16 offset on the line.
    pub end: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NamedFileLocation {
    /// One-based line.
    pub line: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub col: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum PanePicture {
    Placement(PlacedPicture),
    Evicted(EvictedPicture),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PlacedPicture {
    pub fingerprint: String,
    pub image_px: [u32; 2],
    pub line: u32,
    pub rows_above: u32,
    pub col: u16,
    pub cols: u32,
    pub rows: u32,
    pub crop: [u32; 4],
    pub z: i32,
    pub opaque: bool,
    pub kind: PanePictureKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PanePictureKind {
    Direct,
    Virtual,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EvictedPicture {
    #[serde(deserialize_with = "deserialize_evicted")]
    #[schemars(schema_with = "evicted_marker_schema")]
    pub evicted: bool,
    pub line: u32,
    pub rows_above: u32,
    pub col: u16,
    pub cols: u32,
    pub rows: u32,
}

fn deserialize_evicted<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<bool, D::Error> {
    if bool::deserialize(deserializer)? {
        Ok(true)
    } else {
        Err(serde::de::Error::custom("evicted must be true"))
    }
}

fn evicted_marker_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": "boolean", "const": true})
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub enum PanePictureMediaType {
    #[serde(rename = "image/jpeg")]
    Jpeg,
    #[serde(rename = "image/png")]
    Png,
}

/// A continuity token over a `pane.read` reply's covered text. Opaque to
/// clients; it carries no server state and stays valid across reconnects
/// and live handoffs to servers that support it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneReadContinuity {
    pub token: String,
}

/// The parts of a `pane.read` window around the covered bytes a
/// `continue_from` token named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneReadContinued {
    pub before: String,
    pub after: String,
    /// Length of the full window text in UTF-16 code units, so a client can
    /// check its reassembly.
    pub utf16_len: u64,
}

/// Inclusive display-cell columns on a pane's current viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneLinkRegion {
    pub row: u16,
    pub start_col: u16,
    pub end_col: u16,
}

/// Recent turns in a session record: a pi record's last-recorded branch,
/// or an agy conversation transcript. All nullable fields are serialized
/// so absence is distinct from an unsupported capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TurnIndex {
    /// The harness that wrote the record, such as `pi` or `agy`.
    pub agent: String,
    pub session_id: String,
    /// The last recorded entry: null in a record with no entries.
    pub leaf_id: Option<String>,
    /// Opaque record revision, for equality comparisons only.
    pub revision: String,
    pub partial: bool,
    /// At most the last 64 turns, oldest first.
    pub turns: Vec<IndexedTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct IndexedTurn {
    pub id: String,
    /// Start time in unix seconds.
    pub at: u64,
    pub start: TurnStart,
    pub prompt: Option<String>,
    pub end: TurnEnd,
    pub answer: Option<String>,
    pub answer_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnStart {
    Prompt,
    Wake,
    /// A background task finishing. The pi reader never emits it.
    Task,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnEnd {
    Answered,
    Aborted,
    Error,
    Open,
}

/// `pane.preface` parameters: where the client's oldest held screen line is,
/// and how many prompted turns it has room for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PanePrefaceParams {
    pub pane_id: String,
    /// `offset_from_bottom` of the oldest screen line the client holds,
    /// counted as `recent_unwrapped` offset pages count; null when the
    /// client holds the screen's top.
    pub top_offset: Option<u64>,
    /// The first lines the client holds, oldest first, beginning with the
    /// line at `top_offset`: 1 to 64 of them. The server finds the whole
    /// run near `top_offset` in case the tail has grown since, and requires
    /// it there exactly once. Null exactly when `top_offset` is.
    pub top_lines: Option<Vec<String>>,
    /// Prompted turns the client has room for, at most 200. Wake and task
    /// turns inside the kept span ride along under a separate server cap.
    pub max_turns: u32,
}

/// The turns of a pane's session record older than the oldest prompt the
/// client holds on screen, each a prompt and its final answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Preface {
    pub agent: String,
    pub session_id: String,
    /// Opaque record revision, for equality comparisons only.
    pub revision: String,
    /// Oldest first.
    pub turns: Vec<PrefaceTurn>,
    /// Turns older than the seam that were not sent.
    pub omitted: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrefaceTurn {
    pub id: String,
    /// Start time in unix seconds.
    pub at: u64,
    pub start: TurnStart,
    /// The whole prompt up to the server's byte cap; null for wake and
    /// task turns.
    pub prompt: Option<String>,
    pub end: TurnEnd,
    /// The whole final answer up to the server's byte cap; null unless
    /// the turn was answered.
    pub answer: Option<String>,
    /// Present and true when the byte cap cut the prompt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prompt_cut: bool,
    /// Present and true when the byte cap cut the answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub answer_cut: bool,
}

/// Why a pane has no preface: the prompt trail's reasons, plus the two a
/// seam adds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrefaceReason {
    NoSession,
    UnsupportedAgent,
    NoRecord,
    Unreadable,
    /// The client's oldest held line, or any record prompt below it, could
    /// not be found on the screen.
    SeamNotFound,
    /// The screen already reaches the record's first turn.
    NothingAbove,
}

impl From<PromptTrailReason> for PrefaceReason {
    fn from(reason: PromptTrailReason) -> Self {
        match reason {
            PromptTrailReason::NoSession => Self::NoSession,
            PromptTrailReason::UnsupportedAgent => Self::UnsupportedAgent,
            PromptTrailReason::NoRecord => Self::NoRecord,
            PromptTrailReason::Unreadable => Self::Unreadable,
        }
    }
}
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize, schemars::JsonSchema,
)]
pub struct PrivateSpawnParams {
    #[cfg(unix)]
    #[serde(skip)]
    pub(crate) local_caller: Option<crate::ipc::LocalCaller>,
    #[serde(skip)]
    pub(crate) prepared: Option<Box<crate::api::private_panes::PreparedSpawn>>,
    pub key: String,
    pub cwd: String,
    pub permissions: Option<String>,
    /// One of the rig's `efforts`. Left out or null, the agent starts at its own default.
    pub effort: Option<String>,
    #[serde(default)]
    pub focus: bool,
}
