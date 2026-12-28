use serde::{Deserialize, Serialize};

use super::agents::AgentInfo;
use super::common::{ClientWindowTitleReason, NotificationShowReason};
use super::credentials::CredentialInfo;
use super::events::EventEnvelope;
use super::file_info::FileInfoDiagnostic;
use super::integrations::{
    IntegrationInstallResult, IntegrationTarget, IntegrationUninstallResult,
};
use super::panes::{
    LayoutDescription, PaneEdgesResult, PaneFileImage, PaneFileInfo, PaneFileText,
    PaneFocusDirectionResult, PaneInfo, PaneLayoutSnapshot, PaneMouseRouting, PaneMoveResult,
    PaneNeighborResult, PanePictureMediaType, PaneProcessInfo, PaneReadResult, PaneResizeResult,
    PaneSwapResult, PaneTextPoint, PaneTextRange, PaneZoomResult, Preface, PrefaceReason,
    PromptTrail, PromptTrailReason, TurnIndex,
};
use super::panes::{
    PaneChange, PaneChangeHunks, PaneChangeList, PaneCheckouts, PaneCommit, PaneCommitChange,
    PaneCommitFiles, PaneCommits, PaneFileArchive, PaneFileHistory, PaneFileLink, PaneFileOriginal,
    PaneFileRelated, PaneFileSearch, PaneFilesEntry, PaneLineChange, PaneNameFind,
    PaneNamedCommits, PaneWork, PaneWorkSearch, WrittenState,
};
use super::plugins::{
    InstalledPluginInfo, PluginActionInfo, PluginCommandLogInfo, PluginInvocationContext,
    PluginPaneInfo,
};
use super::search_sessions::SessionHit;
use super::server::{
    AgyAgentSettings, ClaudeAgentSettings, CodexAgentSettings, PiAgentSettings, PlaceInfo,
    ServerCapabilities,
};
use super::session::{deserialize_build_committed_at, SessionSnapshot};
use super::tabs::TabInfo;
use super::workspaces::WorkspaceInfo;
use super::worktrees::{WorktreeInfo, WorktreeSourceInfo};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SuccessResponse {
    pub id: String,
    pub result: ResponseResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ErrorResponse<B = ErrorBody> {
    pub id: String,
    #[schemars(with = "FileInfoErrorBody")]
    pub error: B,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ErrorBody {
    /// Stable machine-readable reason. Clients branch on this, never on
    /// `message`. Credential-registry refusals use the codes published in
    /// `CredentialRefusalCode`; any other code — including
    /// `internal_error` and `server_unavailable` — is trouble to retry, not
    /// a verdict about the caller's credential.
    pub code: String,
    /// Human-readable detail. Not contracted; never parse it.
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "ErrorBody")]
pub(crate) struct FileInfoErrorBody {
    #[serde(flatten)]
    pub error: ErrorBody,
    /// Location and reason for an `info_malformed` error, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "FileInfoDiagnostic")]
    pub data: Option<FileInfoDiagnostic>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseResult {
    Pong {
        version: String,
        protocol: u32,
        /// Git committer time in Unix seconds, omitted for unstamped builds.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_build_committed_at"
        )]
        #[schemars(with = "std::num::NonZeroU64")]
        build_committed_at: Option<std::num::NonZeroU64>,
        #[serde(default)]
        capabilities: Option<ServerCapabilities>,
        /// Display name the server declares (`websocket_api.name`, falling
        /// back to the machine hostname). Additive: absent from pongs of
        /// older servers, so the protocol version is unchanged. Display
        /// only, never identity.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Operator-declared route other machines use to open a shell on this
        /// server. Additive and absent when `websocket_api.reach` is unset or
        /// empty; it is never inferred from the hostname or display name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reach: Option<String>,
        /// Url this server declares clients should dial to reach it
        /// (`websocket_api.advertised_endpoint`), for when something else
        /// fronts the listener — a TLS terminating proxy, for instance. In
        /// the same canonical form the pairing payload carries. Additive and
        /// absent when nothing is declared, or when what is declared is not a
        /// url a client could dial; it is never synthesized from the address
        /// the connection arrived on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        advertised_endpoint: Option<String>,
        /// Live non-default herdr session name. The default session needs no
        /// `--session` argument and is represented by an absent field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        /// Absolute path of the running server executable. Reported live so
        /// clients do not depend on a remote shell's PATH or a stale config.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exe: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_close: Option<crate::app::auto_close::Status>,
    },
    AutoClosePlan {
        plan: crate::app::auto_close::Plan,
    },
    SessionSnapshot {
        snapshot: Box<SessionSnapshot>,
    },
    ServerLookupPlace {
        /// Ranked directories that exist, best first, at most the request's
        /// `limit`. Empty when nothing in this server's memory matched.
        places: Vec<PlaceInfo>,
    },
    ServerAgentSettings {
        pi: PiAgentSettings,
        claude: ClaudeAgentSettings,
        codex: CodexAgentSettings,
        agy: AgyAgentSettings,
    },
    ServerSearchSessions {
        sessions: Vec<SessionHit>,
        scanned: u64,
        partial: bool,
    },
    AttachmentCreated {
        /// Absolute, space-free path of the fully written attachment file.
        /// The success response is encoded only after the file is renamed
        /// into place, so this path always names a complete, readable file.
        path: String,
        /// Unix seconds after which the TTL sweep may remove the file.
        expires_at: u64,
    },
    AttachmentUploadStarted {
        /// Opaque, server-minted handle for the reserved partial file. Echo
        /// it on `attachment.append` and `attachment.commit`; never parse it.
        upload_id: String,
    },
    AttachmentAppended {
        /// Bytes on disk after this append — the offset the next chunk must
        /// declare, and the numerator of the client's progress.
        received: u64,
    },
    WorkspaceInfo {
        workspace: WorkspaceInfo,
    },
    WorkspaceCreated {
        workspace: WorkspaceInfo,
        tab: TabInfo,
        root_pane: PaneInfo,
    },
    WorkspaceList {
        workspaces: Vec<WorkspaceInfo>,
    },
    WorktreeList {
        source: WorktreeSourceInfo,
        worktrees: Vec<WorktreeInfo>,
    },
    WorktreeCreated {
        workspace: WorkspaceInfo,
        tab: TabInfo,
        root_pane: PaneInfo,
        worktree: WorktreeInfo,
    },
    WorktreeOpened {
        workspace: WorkspaceInfo,
        tab: TabInfo,
        root_pane: PaneInfo,
        worktree: WorktreeInfo,
        already_open: bool,
    },
    WorktreeRemoved {
        workspace_id: String,
        path: String,
        forced: bool,
    },
    TabInfo {
        tab: TabInfo,
    },
    TabCreated {
        tab: TabInfo,
        root_pane: PaneInfo,
    },
    TabList {
        tabs: Vec<TabInfo>,
    },
    AgentInfo {
        agent: AgentInfo,
    },
    AgentStarted {
        agent: AgentInfo,
        argv: Vec<String>,
    },
    AgentPrompted {
        agent: AgentInfo,
    },
    AgentList {
        agents: Vec<AgentInfo>,
    },
    AgentView {
        active: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    PaneInfo {
        pane: PaneInfo,
    },
    PaneList {
        panes: Vec<PaneInfo>,
    },
    /// What a pane's session record says was asked of it.
    ///
    /// `trail` and `reason` are always serialized and exactly one of them is
    /// ever set: a pane with no trail says why in `reason` rather than
    /// failing, because having no trail is an ordinary condition a client
    /// answers by reading the screen instead.
    PromptTrail {
        pane_id: String,
        terminal_id: String,
        trail: Option<PromptTrail>,
        reason: Option<PromptTrailReason>,
    },
    /// Bounded pi turn index, or exactly one prompt-trail refusal reason.
    TurnIndex {
        pane_id: String,
        terminal_id: String,
        index: Option<TurnIndex>,
        reason: Option<PromptTrailReason>,
    },
    /// A pane's preface, or exactly one reason it has none.
    Preface {
        pane_id: String,
        terminal_id: String,
        preface: Option<Preface>,
        reason: Option<PrefaceReason>,
    },
    /// Callers in private panes use the same fallback as unplaced callers.
    PaneCurrent {
        pane: PaneInfo,
        /// True when the server located the calling process in this pane.
        #[serde(default)]
        caller_placed: bool,
    },
    PaneSwap {
        swap: PaneSwapResult,
    },
    PaneMove {
        move_result: PaneMoveResult,
    },
    PaneZoom {
        zoom: PaneZoomResult,
    },
    PaneLayout {
        layout: PaneLayoutSnapshot,
    },
    PaneProcessInfo {
        process_info: PaneProcessInfo,
    },
    LayoutExport {
        layout: LayoutDescription,
    },
    LayoutApply {
        layout: LayoutDescription,
    },
    LayoutSplitRatioSet {
        layout: LayoutDescription,
    },
    PaneNeighbor {
        neighbor: PaneNeighborResult,
    },
    PaneEdges {
        edges: PaneEdgesResult,
    },
    PaneFocusDirection {
        focus: PaneFocusDirectionResult,
    },
    PaneResize {
        resize: PaneResizeResult,
    },
    PaneRead {
        read: PaneReadResult,
    },
    PaneFiles {
        files: Vec<PaneFilesEntry>,
        more: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        written: Option<WrittenState>,
        #[serde(skip_serializing_if = "Option::is_none")]
        retry_ms: Option<u64>,
    },
    PaneChanges(PaneChangeList),
    PaneChange(PaneChange),
    PaneChangeHunks(PaneChangeHunks),
    PaneCheckouts(PaneCheckouts),
    PaneWork(PaneWork),
    PaneWorkSearch(PaneWorkSearch),
    PaneCommits(PaneCommits),
    PaneNamedCommits(PaneNamedCommits),
    PaneCommit(PaneCommit),
    PaneCommitFiles(PaneCommitFiles),
    PaneCommitChange(PaneCommitChange),
    PaneLineChange(PaneLineChange),
    PaneFileSearch(PaneFileSearch),
    PaneTree(super::PaneTree),
    PaneFileRelated(PaneFileRelated),
    PaneFileHistory(PaneFileHistory),
    PaneNameFind(PaneNameFind),
    PanePicture {
        fingerprint: String,
        media_type: PanePictureMediaType,
        px: [u32; 2],
        data_b64: String,
    },
    PaneFile {
        file: PaneFileInfo,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_picture: Option<super::PromptPicture>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkout: Option<super::FileCheckout>,
        /// GitHub issues URL prefix for the opened file's checkout.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "String")]
        issue_base: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<PaneFileText>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<PaneFileImage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        original: Option<PaneFileOriginal>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        archive: Option<PaneFileArchive>,
        /// Sent in place of `archive` when the open accepts `entries`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        listing: Option<super::PaneFileListing>,
        /// Sent in place of `listing` for a single compressed file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        single: Option<super::PaneFileSingle>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_b64: Option<String>,
    },
    PaneFileLinks {
        version: String,
        links: Vec<PaneFileLink>,
        partial: bool,
        /// Repeat the same request after this many milliseconds while the scan is pending.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_ms: Option<u64>,
    },
    PaneFileStat {
        version: String,
        /// Absent for the file in a single compressed one until it was read.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        modified_ms: i64,
    },
    PaneFileChunk {
        offset: u64,
        bytes_b64: String,
        eof: bool,
    },
    PaneFileBytes {
        offset: u64,
        /// The size of the whole file.
        size: u64,
        bytes_b64: String,
    },
    PaneFileInfo(super::FormatInfo),
    PaneFileEntries {
        /// The kind of archive, an open set of words such as `zip`.
        container: String,
        /// How many entries the archive's index gives. Absent from a search,
        /// and for a container without an index.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
        entries: Vec<super::PaneFileEntry>,
        /// The folder, or the search, holds more than was sent.
        more: bool,
        /// The archive ended before its own end. Only the entries read until
        /// then are listed, counted and searched.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cut: bool,
    },
    PaneFileTicket {
        ticket: String,
        path: String,
        expires_ms: u64,
    },
    PaneSelection {
        pane_id: String,
        text: String,
    },
    PaneCopyMotion {
        pane_id: String,
        cursor: PaneTextPoint,
        content_revision: u64,
    },
    PaneCopySearch {
        pane_id: String,
        content_revision: u64,
        matches: Vec<PaneTextRange>,
        total: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_global: Option<u64>,
    },
    PaneSendMouse {
        delivered: bool,
        routing: PaneMouseRouting,
    },
    AgentExplain {
        explain: serde_json::Value,
    },
    SubscriptionStarted {},
    WaitMatched {
        event: EventEnvelope,
    },
    OutputMatched {
        pane_id: String,
        revision: u64,
        matched_line: Option<String>,
        read: PaneReadResult,
    },
    NotificationShow {
        shown: bool,
        reason: NotificationShowReason,
    },
    ClientWindowTitle {
        changed: bool,
        reason: ClientWindowTitleReason,
    },
    IntegrationList {
        integrations: Vec<super::integrations::IntegrationInfo>,
    },
    IntegrationInstall {
        target: IntegrationTarget,
        details: IntegrationInstallResult,
    },
    IntegrationUninstall {
        target: IntegrationTarget,
        details: IntegrationUninstallResult,
    },
    AgentManifestReload {
        manifests: Vec<AgentManifestInfo>,
    },
    AgentManifestStatus {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_check_unix: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_result: Option<String>,
        manifests: Vec<AgentManifestInfo>,
    },
    PluginLinked {
        plugin: InstalledPluginInfo,
    },
    PluginList {
        plugins: Vec<InstalledPluginInfo>,
    },
    PluginUnlinked {
        plugin_id: String,
        removed: bool,
    },
    PluginEnabled {
        plugin: InstalledPluginInfo,
    },
    PluginDisabled {
        plugin: InstalledPluginInfo,
    },
    PluginActionList {
        actions: Vec<PluginActionInfo>,
    },
    PluginActionInvoked {
        action: PluginActionInfo,
        context: PluginInvocationContext,
        log: PluginCommandLogInfo,
    },
    PaneLinkResolved {
        regions: Vec<super::panes::PaneLinkRegion>,
    },
    PaneLinkActivated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        handled: bool,
    },
    PluginLogList {
        logs: Vec<PluginCommandLogInfo>,
    },
    PluginPaneOpened {
        plugin_pane: PluginPaneInfo,
    },
    PluginPaneFocused {
        plugin_pane: PluginPaneInfo,
    },
    PluginPaneClosed {
        pane_id: String,
    },
    CredentialMinted {
        credential: CredentialInfo,
        /// The minted credential's token, returned exactly once — the
        /// registry stores only its fingerprint, so it cannot be re-read.
        token: String,
    },
    CredentialList {
        credentials: Vec<CredentialInfo>,
    },
    /// The credentials this request ended: one for `credential.revoke`,
    /// every limited credential for `credential.revoke_all`.
    CredentialRevoked {
        revoked: Vec<String>,
    },
    ConfigReload {
        status: crate::config::ConfigReloadStatus,
        diagnostics: Vec<String>,
    },
    /// Acknowledgement for the client-shell surface interest lease. This method is new on the
    /// endpoint protocol, so its revision-bearing result can establish an activation floor.
    ClientShellSurfaceSet {
        active: bool,
        projection_revision: u64,
    },
    PasswordRequestOpened {
        request_id: String,
        seconds: u64,
    },
    PasswordRequestEnded {
        request_id: String,
        outcome: crate::password_request::Outcome,
        /// Set only on the dedicated helper reply when the outcome is answered.
        #[serde(
            default,
            skip_serializing,
            deserialize_with = "super::password_requests::discard_value"
        )]
        #[schemars(!skip_serializing, with = "String", transform = omit_password_default)]
        password: (),
    },
    PasswordRequestRecord {
        entries: Vec<crate::password_request::RecordEntry>,
        #[serde(skip_serializing_if = "Option::is_none")]
        next: Option<String>,
    },
    PrivatePaneSpawned {
        workspace_id: String,
        tab_id: String,
        pane_id: String,
        private_instance: String,
    },
    PrivateRigs {
        rigs: Vec<crate::api::private_panes::Rig>,
    },
    Ok {},
    PaneHistory {
        /// Raw session logbook objects, including fields added by the writer.
        events: Vec<serde_json::Value>,
    },
}

fn omit_password_default(schema: &mut schemars::Schema) {
    schema.remove("default");
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentManifestInfo {
    pub agent: String,
    pub source: String,
    pub source_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_remote_version: Option<String>,
    pub local_override_shadowing_remote: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_update_result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_update_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_last_checked_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}
