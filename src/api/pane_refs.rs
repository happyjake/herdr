//! Normalize only typed pane operands, before dispatch. All existing lookups,
//! event matching and authorization continue to see plain pane IDs.
use std::cell::OnceCell;

use super::schema::{
    AgentViewBuiltinField, AgentViewField, AgentViewFilter, AgentViewValue, ErrorBody, EventMatch,
    LayoutNode, Method, PaneMoveDestination, Subscription,
};
use super::{server_reach::usable_reach, SharedServerReach};

fn pane_id(id: &str) -> bool {
    let Some((workspace, pane)) = id.strip_prefix('w').and_then(|s| s.split_once(":p")) else {
        return false;
    };
    let digits = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b"123456789ABCDEFGHJKMNPQRSTVWXYZ0".contains(&b))
    };
    digits(workspace) && digits(pane)
}

pub(crate) fn parse_qualified(reference: &str) -> Option<(&str, &str)> {
    let (reach, id) = reference.split_once('/')?;
    (usable_reach(reach) && pane_id(id)).then_some((reach, id))
}

pub(crate) fn resolve_target(
    target: &mut String,
    reach: Option<&SharedServerReach>,
) -> Result<(), ErrorBody> {
    resolver(reach)(target)
}

// Read the declaration once per request, and only for a qualified operand.
fn resolver(
    reach: Option<&SharedServerReach>,
) -> impl Fn(&mut String) -> Result<(), ErrorBody> + '_ {
    let current = OnceCell::new();
    move |target| {
        let Some((name, id)) = parse_qualified(target) else {
            return Ok(());
        };
        let here = current
            .get_or_init(|| reach.and_then(|r| r.with_pane_reach(str::to_owned)))
            .as_deref();
        if here != Some(name) {
            let declaration = match here {
                Some(local) => format!("is {local}"),
                None => "has not declared its own name (websocket_api.reach)".into(),
            };
            return Err(ErrorBody {
                code: "pane_on_other_server".into(),
                message: format!(
                    "{id} is on {name}; this server {declaration}. Run the command there."
                ),
            });
        }
        target.replace_range(..=name.len(), "");
        Ok(())
    }
}

pub(crate) fn resolve(
    method: &mut Method,
    reach: Option<&SharedServerReach>,
) -> Result<(), ErrorBody> {
    let check = resolver(reach);
    let optional = |target: &mut Option<String>| match target {
        Some(id) => check(id),
        None => Ok(()),
    };
    match method {
        Method::AgentGet(p) => check(&mut p.target),
        Method::AgentRead(p) => check(&mut p.target),
        Method::AgentExplain(p) => check(&mut p.target),
        Method::AgentSendKeys(p) => check(&mut p.target),
        Method::AgentRename(p) => check(&mut p.target),
        Method::AgentFocus(p) => check(&mut p.target),
        Method::AgentStart(p) => check(&mut p.pane_id),
        Method::AgentPrompt(p) => check(&mut p.target),
        Method::AgentWait(p) => check(&mut p.target),
        Method::PaneZoom(p) => optional(&mut p.pane_id),
        Method::PaneLayout(p) => optional(&mut p.pane_id),
        Method::PaneProcessInfo(p) => optional(&mut p.pane_id),
        Method::LayoutExport(p) => optional(&mut p.pane_id),
        Method::LayoutSetSplitRatio(p) => optional(&mut p.pane_id),
        Method::PaneNeighbor(p) => optional(&mut p.pane_id),
        Method::PaneEdges(p) => optional(&mut p.pane_id),
        Method::PaneFocusDirection(p) => optional(&mut p.pane_id),
        Method::PaneResize(p) => optional(&mut p.pane_id),
        Method::PaneScroll(p) => check(&mut p.pane_id),
        Method::PaneClear(p) => check(&mut p.pane_id),
        Method::PaneEditScrollback(p) => check(&mut p.pane_id),
        Method::PaneSelectionRead(p) => check(&mut p.pane_id),
        Method::PaneCopyMotion(p) => check(&mut p.pane_id),
        Method::PaneCopySearch(p) => check(&mut p.pane_id),
        // pane.current resolves its hint only if process placement fails.
        Method::PaneCurrent(_) => Ok(()),
        Method::PaneGet(p) => check(&mut p.pane_id),
        Method::PaneFocus(p) => check(&mut p.pane_id),
        Method::PaneInputSet(p) => check(&mut p.pane_id),
        Method::PaneLinkActivate(p) => check(&mut p.pane_id),
        Method::PaneLinkResolve(p) => check(&mut p.pane_id),
        Method::PaneRename(p) => check(&mut p.pane_id),
        Method::PaneSendText(p) => check(&mut p.pane_id),
        Method::PaneSendKeys(p) => check(&mut p.pane_id),
        Method::PaneSendInput(p) => check(&mut p.pane_id),
        Method::PaneRead(p) => check(&mut p.pane_id),
        Method::PaneFiles(p) => check(&mut p.pane_id),
        Method::PaneChanges(p) => check(&mut p.pane_id),
        Method::PaneChangeOpen(p) => check(&mut p.pane_id),
        Method::PaneChangeHunks(p) => check(&mut p.pane_id),
        Method::PaneCheckouts(p) => check(&mut p.pane_id),
        Method::PaneWork(p) => check(&mut p.pane_id),
        Method::PaneWorkSearch(p) => check(&mut p.pane_id),
        Method::PaneCommits(p) => check(&mut p.pane_id),
        Method::PaneNamedCommits(p) => check(&mut p.pane_id),
        Method::PaneCommitCard(p) => check(&mut p.pane_id),
        Method::PaneCommitFiles(p) => check(&mut p.pane_id),
        Method::PaneCommitChange(p) => check(&mut p.pane_id),
        Method::PaneLineChange(p) => check(&mut p.pane_id),
        Method::PanePicture(p) => check(&mut p.pane_id),
        Method::PaneFileOpen(p) => check(&mut p.pane_id),
        Method::PaneFileLinks(p) => check(&mut p.pane_id),
        Method::PaneFileStat(p) => check(&mut p.pane_id),
        Method::PaneFileChunk(p) => check(&mut p.pane_id),
        Method::PaneFileBytes(p) => check(&mut p.pane_id),
        Method::PaneFileInfo(p) => check(&mut p.pane_id),
        Method::PaneFileEntries(p) => check(&mut p.pane_id),
        Method::PaneFileTicket(p) => check(&mut p.pane_id),
        Method::PaneFileSearch(p) => check(&mut p.pane_id),
        Method::PaneTree(p) => check(&mut p.pane_id),
        Method::PaneFileRelated(p) => check(&mut p.pane_id),
        Method::PaneFileHistory(p) => check(&mut p.pane_id),
        Method::PaneNameFind(p) => check(&mut p.pane_id),
        Method::PaneReportAgent(p) => check(&mut p.pane_id),
        Method::PaneReportAgentSession(p) => check(&mut p.pane_id),
        Method::PaneReportMetadata(p) => check(&mut p.pane_id),
        Method::PaneClearAgentAuthority(p) => check(&mut p.pane_id),
        Method::PaneReleaseAgent(p) => check(&mut p.pane_id),
        Method::PaneClose(p) => check(&mut p.pane_id),
        Method::PaneWaitForOutput(p) => check(&mut p.pane_id),
        Method::PluginPaneOpen(p) => optional(&mut p.target_pane_id),
        Method::PluginPaneFocus(p) => check(&mut p.pane_id),
        Method::PluginPaneClose(p) => check(&mut p.pane_id),
        Method::AttachmentCreate(p) => optional(&mut p.for_pane),
        Method::PaneSendMouse(p) => check(&mut p.pane_id),
        Method::PaneSetPinned(p) => check(&mut p.pane_id),
        Method::AttachmentBegin(p) => optional(&mut p.for_pane),
        Method::PanePromptTrail(p) => check(&mut p.pane_id),
        Method::PaneTurnIndex(p) => check(&mut p.pane_id),
        Method::PanePreface(p) => check(&mut p.pane_id),
        Method::PaneSetFlag(p) => check(&mut p.pane_id),
        Method::PaneClearFlag(p) => check(&mut p.pane_id),
        Method::PasswordRequestRecord(p) => optional(&mut p.pane_id),
        Method::PaneHistory(p) => optional(&mut p.pane_id),
        Method::PasswordEntryType(p) => check(&mut p.pane_id),
        Method::InternalPasswordEntryType { pane_id, .. } => check(pane_id),
        Method::CommandInvoke(p) => {
            optional(&mut p.pane_id)?;
            if let Some(selection) = &mut p.selection {
                check(&mut selection.pane_id)?;
            }
            Ok(())
        }
        Method::WorkspaceCreate(p) => optional(&mut p.caller_pane_id),
        Method::WorktreeCreate(p) => optional(&mut p.caller_pane_id),
        Method::TabCreate(p) => optional(&mut p.caller_pane_id),
        Method::PaneSplit(p) => {
            optional(&mut p.target_pane_id)?;
            optional(&mut p.caller_pane_id)
        }
        Method::PaneSwap(p) => {
            optional(&mut p.pane_id)?;
            optional(&mut p.source_pane_id)?;
            optional(&mut p.target_pane_id)
        }
        Method::PaneMove(p) => {
            check(&mut p.pane_id)?;
            if let PaneMoveDestination::Tab { target_pane_id, .. } = &mut p.destination {
                optional(target_pane_id)?;
            }
            Ok(())
        }
        Method::PluginActionInvoke(p) => {
            if let Some(context) = &mut p.context {
                optional(&mut context.focused_pane_id)?;
            }
            Ok(())
        }
        Method::LayoutApply(p) => {
            let mut nodes = vec![&mut p.root];
            while let Some(node) = nodes.pop() {
                match node {
                    LayoutNode::Pane { pane } => optional(&mut pane.pane_id)?,
                    LayoutNode::Split { first, second, .. } => {
                        nodes.extend([first.as_mut(), second.as_mut()])
                    }
                }
            }
            Ok(())
        }
        Method::EventsSubscribe(p) => {
            for subscription in &mut p.subscriptions {
                match subscription {
                    Subscription::PaneOutputMatched { pane_id, .. }
                    | Subscription::PaneAgentStatusChanged { pane_id, .. }
                    | Subscription::PaneScrollChanged { pane_id } => check(pane_id)?,
                    _ => (),
                }
            }
            Ok(())
        }
        Method::EventsWait(p) => match &mut p.match_event {
            EventMatch::PaneCreated { pane_id, .. } => optional(pane_id),
            EventMatch::PaneClosed { pane_id }
            | EventMatch::PaneFocused { pane_id }
            | EventMatch::PaneMoved { pane_id }
            | EventMatch::PaneOutputChanged { pane_id, .. }
            | EventMatch::PaneExited { pane_id }
            | EventMatch::PaneAgentDetected { pane_id, .. }
            | EventMatch::PaneAgentStatusChanged { pane_id, .. } => check(pane_id),
            _ => Ok(()),
        },
        Method::AgentViewSet(p) => {
            let mut filters: Vec<_> = p.filter.iter_mut().collect();
            while let Some(filter) = filters.pop() {
                let (field, values) = match filter {
                    AgentViewFilter::All { filters: children }
                    | AgentViewFilter::Any { filters: children } => {
                        filters.extend(children);
                        continue;
                    }
                    AgentViewFilter::Not { filter } => {
                        filters.push(filter);
                        continue;
                    }
                    AgentViewFilter::Eq { field, value } => (field, std::slice::from_mut(value)),
                    AgentViewFilter::In { field, values } => (field, values.as_mut_slice()),
                    AgentViewFilter::Exists { .. } => continue,
                };
                if matches!(
                    field,
                    AgentViewField::Builtin(AgentViewBuiltinField::PaneId)
                ) {
                    for value in values {
                        if let AgentViewValue::String(id) = value {
                            check(id)?;
                        }
                    }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::parse_qualified;

    #[test]
    fn qualified_pane_refs_require_a_reach_and_public_pane_id() {
        assert_eq!(
            parse_qualified("alpha.dev-2/w1:pAZ"),
            Some(("alpha.dev-2", "w1:pAZ"))
        );
        for invalid in [
            "w1:p1",
            "/w1:p1",
            "alpha//w1:p1",
            " alpha/w1:p1",
            "alpha-/w1:p1",
            "alpha/w1:pI",
            "alpha/w1:t1",
        ] {
            assert_eq!(parse_qualified(invalid), None, "{invalid}");
        }
    }
}
