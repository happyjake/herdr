use serde::{Deserialize, Serialize};

pub mod agents;
pub mod commands;
pub mod common;
pub mod credentials;
pub mod events;
pub mod file_entries;
pub mod file_info;
pub mod integrations;
pub(crate) mod operations;
pub mod panes;
mod password_requests;
pub mod plugins;
pub mod response;
pub mod search_sessions;
pub mod server;
pub mod session;
pub mod tabs;
pub mod workspaces;
pub mod worktrees;

pub use agents::*;
pub use commands::*;
pub use common::*;
pub use credentials::*;
pub use events::*;
pub use file_entries::*;
pub use file_info::*;
pub use integrations::*;
pub use panes::*;
pub use password_requests::*;
pub use plugins::*;
pub use response::*;
pub use search_sessions::*;
pub use server::*;
pub use session::*;
pub use tabs::*;
pub use workspaces::*;
pub use worktrees::*;

pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

/// Pane ID operands also accept a pane_ref such as alpha/w1:p1. The reach must
/// match this server exactly or the request fails with pane_on_other_server.
/// For pane.current, this check applies when the caller ID is used as a fallback.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Request {
    pub id: String,
    #[serde(flatten)]
    pub method: Method,
}

// Variant order and parameter types preserve the existing wire contract.
// Each row declares presentation impact, client-shell admission, and private resource access.
operations::define_operations! {
    Ping(PingParams) => "ping", false, false, Resources;
    ServerStop(EmptyParams) => "server.stop", false, false, Independent;
    ServerLiveHandoff(ServerLiveHandoffParams) => "server.live_handoff", false, false, Independent;
    ServerReloadConfig(EmptyParams) => "server.reload_config", true, true, Independent;
    ServerSshAgentRegister(ServerSshAgentRegisterParams) => "server.ssh_agent.register", false, false, Independent;
    ServerAgentManifests(EmptyParams) => "server.agent_manifests", false, false, Independent;
    ServerReloadAgentManifests(EmptyParams) => "server.reload_agent_manifests", true, false, Independent;
    NotificationShow(NotificationShowParams) => "notification.show", true, false, Resources;
    ProductAnnouncementDismiss(ProductAnnouncementDismissParams) => "product_announcement.dismiss", true, true, Independent;
    ReleaseNotesDismiss(ReleaseNotesDismissParams) => "release_notes.dismiss", true, true, Independent;
    CommandInvoke(CommandInvokeParams) => "command.invoke", true, true, Resources;
    ClientWindowTitleSet(ClientWindowTitleSetParams) => "client.window_title.set", false, false, Independent;
    ClientWindowTitleClear(EmptyParams) => "client.window_title.clear", false, false, Independent;
    ClientShellSurfaceSet(ClientShellSurfaceSetParams) => "client_shell.surface.set", false, true, Resources;
    SessionSnapshot(EmptyParams) => "session.snapshot", false, false, Resources;
    WorkspaceCreate(WorkspaceCreateParams) => "workspace.create", true, true, Resources;
    WorkspaceList(EmptyParams) => "workspace.list", false, false, Resources;
    WorkspaceGet(WorkspaceTarget) => "workspace.get", false, false, Resources;
    WorkspaceFocus(WorkspaceTarget) => "workspace.focus", true, true, Resources;
    WorkspaceRename(WorkspaceRenameParams) => "workspace.rename", true, true, Resources;
    WorkspaceMove(WorkspaceMoveParams) => "workspace.move", true, true, Resources;
    WorkspaceMoveBlock(WorkspaceMoveBlockParams) => "workspace.move_block", true, true, Resources;
    WorkspaceReportMetadata(WorkspaceReportMetadataParams) => "workspace.report_metadata", true, false, Resources;
    WorkspaceClose(WorkspaceCloseParams) => "workspace.close", true, true, Resources;
    WorktreeList(WorktreeListParams) => "worktree.list", false, true, Resources;
    WorktreeCreate(WorktreeCreateParams) => "worktree.create", true, true, Resources;
    WorktreeOpen(WorktreeOpenParams) => "worktree.open", true, true, Resources;
    WorktreeRemove(WorktreeRemoveParams) => "worktree.remove", true, true, Resources;
    TabCreate(TabCreateParams) => "tab.create", true, true, Resources;
    TabList(TabListParams) => "tab.list", false, false, Resources;
    TabGet(TabTarget) => "tab.get", false, false, Resources;
    TabFocus(TabTarget) => "tab.focus", true, true, Resources;
    TabRename(TabRenameParams) => "tab.rename", true, true, Resources;
    TabMove(TabMoveParams) => "tab.move", true, true, Resources;
    TabClose(TabTarget) => "tab.close", true, true, Resources;
    AgentList(EmptyParams) => "agent.list", false, false, Resources;
    AgentGet(AgentTarget) => "agent.get", false, false, Resources;
    AgentRead(AgentReadParams) => "agent.read", false, false, Resources;
    AgentExplain(AgentTarget) => "agent.explain", false, false, Resources;
    AgentSendKeys(AgentSendKeysParams) => "agent.send_keys", true, false, Resources;
    AgentRename(AgentRenameParams) => "agent.rename", true, false, Resources;
    AgentViewSet(AgentViewSetParams) => "agent.view.set", true, false, Resources;
    AgentViewClear(AgentViewClearParams) => "agent.view.clear", true, false, Resources;
    AgentFocus(AgentTarget) => "agent.focus", true, false, Resources;
    AgentStart(AgentStartParams) => "agent.start", true, false, Resources;
    AgentPrompt(AgentPromptParams) => "agent.prompt", true, false, Resources;
    AgentWait(AgentWaitParams) => "agent.wait", false, false, Events;
    PaneSplit(PaneSplitParams) => "pane.split", true, true, Resources;
    PaneSwap(PaneSwapParams) => "pane.swap", true, true, Resources;
    PaneMove(PaneMoveParams) => "pane.move", true, false, Resources;
    PaneZoom(PaneZoomParams) => "pane.zoom", true, true, Resources;
    PaneLayout(PaneLayoutParams) => "pane.layout", false, false, Resources;
    PaneProcessInfo(PaneProcessInfoParams) => "pane.process_info", false, false, Resources;
    LayoutExport(LayoutExportParams) => "layout.export", false, false, Resources;
    LayoutApply(LayoutApplyParams) => "layout.apply", true, false, Resources;
    LayoutSetSplitRatio(LayoutSetSplitRatioParams) => "layout.set_split_ratio", true, true, Resources;
    PaneNeighbor(PaneNeighborParams) => "pane.neighbor", false, false, Resources;
    PaneEdges(PaneEdgesParams) => "pane.edges", false, false, Resources;
    PaneFocusDirection(PaneFocusDirectionParams) => "pane.focus_direction", true, true, Resources;
    PaneResize(PaneResizeParams) => "pane.resize", true, true, Resources;
    PaneScroll(PaneScrollParams) => "pane.scroll", true, true, Resources;
    PaneClear(PaneTarget) => "pane.clear", true, true, Resources;
    PaneEditScrollback(PaneEditScrollbackParams) => "pane.edit_scrollback", true, true, Resources;
    PaneSelectionRead(PaneSelectionReadParams) => "pane.selection.read", false, true, Resources;
    PaneCopyMotion(PaneCopyMotionParams) => "pane.copy_motion", false, true, Resources;
    PaneCopySearch(PaneCopySearchParams) => "pane.copy_search", false, true, Resources;
    PaneList(PaneListParams) => "pane.list", false, false, Resources;
    PaneCurrent(PaneCurrentParams) => "pane.current", false, false, Resources;
    PaneGet(PaneTarget) => "pane.get", false, false, Resources;
    PaneFocus(PaneTarget) => "pane.focus", true, true, Resources;
    PaneInputSet(PaneInputSetParams) => "pane.input.set", true, true, Resources;
    PaneLinkActivate(PaneLinkActivateParams) => "pane.link.activate", false, true, Resources;
    PaneLinkResolve(PaneLinkActivateParams) => "pane.link.resolve", false, true, Resources;
    PaneRename(PaneRenameParams) => "pane.rename", true, true, Resources;
    PaneSendText(PaneSendTextParams) => "pane.send_text", false, false, Resources;
    PaneSendKeys(PaneSendKeysParams) => "pane.send_keys", false, false, Resources;
    PaneSendInput(PaneSendInputParams) => "pane.send_input", false, false, Resources;
    PaneRead(PaneReadParams) => "pane.read", false, false, Resources;
    PaneFiles(PaneTarget) => "pane.files", false, false, Resources;
    PaneChanges(PaneChangesParams) => "pane.changes", false, false, Resources;
    PaneChangeOpen(PaneChangeOpenParams) => "pane.change.open", false, false, Resources;
    PaneChangeHunks(PaneChangeHunksParams) => "pane.change.hunks", false, false, Resources;
    PaneCheckouts(PaneCheckoutsParams) => "pane.checkouts", false, false, Resources;
    PaneWork(PaneWorkParams) => "pane.work", false, false, Resources;
    PaneWorkSearch(PaneWorkSearchParams) => "pane.work.search", false, false, Resources;
    PaneCommits(PaneCommitsParams) => "pane.commits", false, false, Resources;
    PaneNamedCommits(PaneTarget) => "pane.commits.named", false, false, Resources;
    PaneCommitCard(PaneCommitCardParams) => "pane.commit.card", false, false, Resources;
    PaneCommitFiles(PaneCommitCardParams) => "pane.commit.files", false, false, Resources;
    PaneCommitChange(PaneCommitChangeParams) => "pane.commit.change", false, false, Resources;
    PaneLineChange(PaneLineChangeParams) => "pane.line.change", false, false, Resources;
    PanePicture(PanePictureParams) => "pane.picture", false, false, Resources;
    PaneFileOpen(PaneFileOpenParams) => "pane.file.open", false, false, Resources;
    PaneFileLinks(PaneFileLinksParams) => "pane.file.links", false, false, Resources;
    PaneFileStat(PaneFileStatParams) => "pane.file.stat", false, false, Resources;
    PaneFileChunk(PaneFileChunkParams) => "pane.file.chunk", false, false, Resources;
    PaneFileBytes(PaneFileBytesParams) => "pane.file.bytes", false, false, Resources;
    PaneFileInfo(PaneFileInfoParams) => "pane.file.info", false, false, Resources;
    PaneFileEntries(PaneFileEntriesParams) => "pane.file.entries", false, false, Resources;
    PaneFileTicket(PaneFileTicketParams) => "pane.file.ticket", false, false, Resources;
    PaneFileTicketDrop(PaneFileTicketDropParams) => "pane.file.ticket.drop", false, false, Bearer;
    PaneFileSearch(PaneFileSearchParams) => "pane.file.search", false, false, Resources;
    PaneTree(PaneTreeParams) => "pane.tree", false, false, Resources;
    PaneFileRelated(PaneFileRelatedParams) => "pane.file.related", false, false, Resources;
    PaneFileHistory(PaneFileHistoryParams) => "pane.file.history", false, false, Resources;
    PaneNameFind(PaneNameFindParams) => "pane.name.find", false, false, Resources;
    PaneReportAgent(PaneReportAgentParams) => "pane.report_agent", true, false, OwnReport;
    PaneReportAgentSession(PaneReportAgentSessionParams) => "pane.report_agent_session", true, false, OwnReport;
    PaneReportMetadata(PaneReportMetadataParams) => "pane.report_metadata", true, false, OwnReport;
    PaneClearAgentAuthority(PaneClearAgentAuthorityParams) => "pane.clear_agent_authority", true, false, OwnReport;
    PaneReleaseAgent(PaneReleaseAgentParams) => "pane.release_agent", true, false, OwnReport;
    PaneClose(PaneCloseParams) => "pane.close", true, true, Resources;
    PopupClose(EmptyParams) => "popup.close", true, false, Resources;
    EventsSubscribe(EventsSubscribeParams) => "events.subscribe", false, false, Events;
    EventsWait(EventsWaitParams) => "events.wait", false, false, Events;
    PaneWaitForOutput(PaneWaitForOutputParams) => "pane.wait_for_output", false, false, Events;
    IntegrationList(EmptyParams) => "integration.list", false, true, Independent;
    IntegrationInstall(IntegrationInstallParams) => "integration.install", false, true, Independent;
    IntegrationUninstall(IntegrationUninstallParams) => "integration.uninstall", false, false, Independent;
    PluginLink(PluginLinkParams) => "plugin.link", false, false, Resources;
    PluginList(PluginListParams) => "plugin.list", false, false, Resources;
    PluginUnlink(PluginUnlinkParams) => "plugin.unlink", true, false, Resources;
    PluginEnable(PluginSetEnabledParams) => "plugin.enable", false, false, Resources;
    PluginDisable(PluginSetEnabledParams) => "plugin.disable", true, false, Resources;
    PluginActionList(PluginActionListParams) => "plugin.action.list", false, false, Resources;
    PluginActionInvoke(PluginActionInvokeParams) => "plugin.action.invoke", true, false, Resources;
    PluginLogList(PluginLogListParams) => "plugin.log.list", false, false, Resources;
    PluginPaneOpen(PluginPaneOpenParams) => "plugin.pane.open", true, false, Resources;
    PluginPaneFocus(PluginPaneFocusParams) => "plugin.pane.focus", true, false, Resources;
    PluginPaneClose(PluginPaneCloseParams) => "plugin.pane.close", true, false, Resources;
    AttachmentCreate(AttachmentCreateParams) => "attachment.create", false, false, Resources;
    PaneSendMouse(PaneSendMouseParams) => "pane.send_mouse", true, false, Resources;
    CredentialMint(CredentialMintParams) => "credential.mint", false, false, Independent;
    CredentialList(CredentialActorParams) => "credential.list", false, false, Independent;
    CredentialRevoke(CredentialRevokeParams) => "credential.revoke", false, false, Independent;
    CredentialRevokeAll(CredentialActorParams) => "credential.revoke_all", false, false, Independent;
    PaneSetPinned(PaneSetPinnedParams) => "pane.set_pinned", false, false, Resources;
    ServerLookupPlace(ServerLookupPlaceParams) => "server.lookup_place", false, false, Resources;
    AttachmentBegin(AttachmentBeginParams) => "attachment.begin", false, false, Resources;
    AttachmentAppend(AttachmentAppendParams) => "attachment.append", false, false, Bearer;
    AttachmentCommit(AttachmentCommitParams) => "attachment.commit", false, false, Bearer;
    PanePromptTrail(PanePromptTrailParams) => "pane.prompt_trail", false, false, Resources;
    PaneTurnIndex(PaneTarget) => "pane.turn_index", false, false, Resources;
    PanePreface(PanePrefaceParams) => "pane.preface", false, false, Resources;
    ServerSearchSessions(ServerSearchSessionsParams) => "server.search_sessions", false, false, Resources;
    PaneSetFlag(PaneSetFlagParams) => "pane.set_flag", false, false, Resources;
    PaneClearFlag(PaneTarget) => "pane.clear_flag", false, false, Resources;
    ServerAgentSettings(EmptyParams) => "server.agent_settings", false, false, Independent;
    AutoClosePlan(EmptyParams) => "auto_close.plan", false, false, Resources;
    PasswordRequestAsk(PasswordRequestAskInput) => "password_request.ask", false, false, Resources;
    PasswordRequestAnswer(PasswordRequestAnswerParams) => "password_request.answer", false, false, Resources;
    PasswordRequestDecline(PasswordRequestTarget) => "password_request.decline", false, false, Resources;
    PasswordRequestMarkRead(PasswordRequestTarget) => "password_request.mark_read", false, false, Resources;
    PasswordRequestRecord(PasswordRequestRecordParams) => "password_request.record", false, false, Independent;
    PaneSpawnPrivate(PrivateSpawnParams) => "pane.spawn_private", true, true, Launcher;
    ServerPrivateRigs(EmptyParams) => "server.private_rigs", false, true, Launcher;
    PaneHistory(PaneHistoryParams) => "pane.history", false, false, Resources;
    PasswordGraceEnd(PasswordGraceTarget) => "password_grace.end", false, false, Resources;
    PasswordEntryType(PasswordEntryTypeParams) => "password_entry.type", false, false, Resources;
    @internal {
        // Only the Linux and macOS requester check builds this one.
        #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
        InternalPasswordRequestAsk {
            ask: crate::password_request::Transfer<crate::password_request::Ask>,
        } => "internal.password_request_ask", Resources;
        InternalPasswordRequestResolve {
            resolution: crate::password_request::Transfer<crate::password_request::Resolution>,
        } => "internal.password_request_resolve", Resources;
        InternalPasswordGraceEnd { grace_id: String } => "internal.password_grace_end", Resources;
        InternalPasswordEntryType {
            pane_id: String,
            command: String,
            password: crate::password_request::Transfer<crate::password_request::Password>,
        } => "internal.password_entry_type", Resources;
        // In-process only; absent from wire schemas and advertised operations.
        InternalActiveSessions { deadline: std::time::Instant } => "internal.active_sessions", Resources;
        InternalPaneFiles {
            pane_id: String,
            capture: crate::api::named_files::PaneFilesCapture,
        } => "internal.pane_files", Resources;
        InternalPaneChanges {
            pane_id: String,
            capture: crate::api::named_files::PaneChangesCapture,
        } => "internal.pane_changes", Resources;
        InternalNamedFile {
            pane_id: String,
            file_id: String,
            audit: crate::api::named_files::LookupAudit,
            found: std::sync::Arc<std::sync::OnceLock<(bool, Option<crate::api::named_files::FileLookup>)>>,
        } => "internal.named_file", Resources;
        InternalAttachmentOwner {
            owner: crate::api::attachment::scoped::Owner,
            capture: crate::api::attachment::scoped::Capture,
        } => "internal.attachment_owner", Resources;
    }
}

#[cfg(test)]
mod tests;
