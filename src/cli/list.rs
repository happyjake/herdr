use std::path::{Component, Path, PathBuf};

use clap::{Arg, ArgAction, ArgMatches, ValueHint};
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use super::projection::ParseError;
use crate::api::schema::{AgentInfo, PaneInfo, WorkspaceInfo};

#[derive(Clone, Copy)]
pub(super) enum ListKind {
    Pane,
    Workspace,
    Agent,
}

impl ListKind {
    fn key(self) -> &'static str {
        match self {
            Self::Pane => "panes",
            Self::Workspace => "workspaces",
            Self::Agent => "agents",
        }
    }

    fn default_fields(self) -> &'static [&'static str] {
        match self {
            Self::Pane => &["pane_id", "agent_status", "agent", "label", "cwd"],
            Self::Workspace => &[
                "workspace_id",
                "number",
                "label",
                "pane_count",
                "tab_count",
                "agent_status",
            ],
            Self::Agent => &[
                "name",
                "agent",
                "agent_status",
                "pane_id",
                "workspace_id",
                "cwd",
            ],
        }
    }

    fn item_schema(self) -> schemars::Schema {
        match self {
            Self::Pane => schemars::schema_for!(PaneInfo),
            Self::Workspace => schemars::schema_for!(WorkspaceInfo),
            Self::Agent => schemars::schema_for!(AgentInfo),
        }
    }

    pub(super) fn arguments(self) -> Vec<Arg> {
        let mut args = vec![
            Arg::new("brief")
                .long("brief")
                .action(ArgAction::SetTrue)
                .group("list-layout")
                .help("Print tab-separated rows without a header"),
            Arg::new("table")
                .long("table")
                .action(ArgAction::SetTrue)
                .group("list-layout")
                .help("Print aligned columns with a header"),
            Arg::new("fields")
                .long("fields")
                .value_name("LIST")
                .allow_hyphen_values(true)
                .requires("list-layout")
                .help("Select comma-separated fields, including dotted paths"),
        ];
        if !matches!(self, Self::Agent) {
            args.push(
                Arg::new("label")
                    .long("label")
                    .value_name("TEXT")
                    .allow_hyphen_values(true)
                    .help("Match a label by case-insensitive substring"),
            );
        }
        if !matches!(self, Self::Workspace) {
            args.extend([
                Arg::new("cwd").long("cwd").value_name("PATH").value_hint(ValueHint::DirPath)
                    .allow_hyphen_values(true)
                    .help("Match a working directory at or below this path"),
                Arg::new("agent-session").long("agent-session").value_name("TEXT")
                    .allow_hyphen_values(true)
                    .help("Match the agent session value or record path by case-insensitive substring"),
            ]);
        }
        args
    }
}

enum Layout {
    Brief,
    Table,
}

pub(super) struct ListOptions {
    kind: ListKind,
    layout: Option<Layout>,
    fields: Option<Vec<String>>,
    label: Option<String>,
    cwd: Option<Directory>,
    agent_session: Option<String>,
}

impl ListOptions {
    pub(super) fn from_matches(kind: ListKind, matches: &ArgMatches) -> Result<Self, ParseError> {
        let get = |id| {
            matches
                .try_get_one::<String>(id)
                .ok()
                .flatten()
                .map(String::as_str)
        };
        let layout = if matches.get_flag("brief") {
            Some(Layout::Brief)
        } else if matches.get_flag("table") {
            Some(Layout::Table)
        } else {
            None
        };
        let fields = get("fields")
            .map(|fields| {
                let schema = kind.item_schema();
                let root = schema.as_value();
                fields
                    .split(',')
                    .map(str::trim)
                    .map(|field| {
                        if field.split('.').any(str::is_empty)
                            || !schema_has_field(root, root, field)
                        {
                            return Err(ParseError::Usage(format!("unknown field: {field:?}")));
                        }
                        Ok(field.to_owned())
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        Ok(Self {
            kind,
            layout,
            fields,
            label: get("label").map(str::to_lowercase),
            cwd: get("cwd").map(Directory::from_argument).transpose()?,
            agent_session: get("agent-session").map(str::to_lowercase),
        })
    }

    pub(super) fn print(&self, mut response: Value) -> std::io::Result<i32> {
        match self.render(&mut response)? {
            Some(output) => {
                if !output.is_empty() {
                    print!("{output}");
                }
                Ok(0)
            }
            None => super::print_response(&response),
        }
    }

    fn render(&self, response: &mut Value) -> std::io::Result<Option<String>> {
        let has_filters =
            self.label.is_some() || self.cwd.is_some() || self.agent_session.is_some();
        if response.get("error").is_some() || (!has_filters && self.layout.is_none()) {
            return Ok(None);
        }
        let key = self.kind.key();
        let rows = response
            .get_mut("result")
            .and_then(|result| result.get_mut(key))
            .and_then(Value::as_array_mut)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("list response is missing a {key} array"),
                )
            })?;
        if has_filters {
            rows.retain(|row| self.includes(row));
        }
        Ok(self.layout.as_ref().map(|layout| {
            let fields = match &self.fields {
                Some(fields) => fields.iter().map(String::as_str).collect(),
                None => self.kind.default_fields().to_vec(),
            };
            format_rows(layout, &fields, rows)
        }))
    }

    fn includes(&self, row: &Value) -> bool {
        let contains = |value: &Value, needle: &str| {
            value
                .as_str()
                .is_some_and(|text| text.to_lowercase().contains(needle))
        };
        self.label
            .as_ref()
            .is_none_or(|label| contains(&row["label"], label))
            && self.cwd.as_ref().is_none_or(|path| {
                ["cwd", "foreground_cwd"].iter().any(|key| {
                    row[*key]
                        .as_str()
                        .is_some_and(|cwd| path.contains(Path::new(cwd)))
                })
            })
            && self.agent_session.as_ref().is_none_or(|session| {
                let reference = &row["agent_session"];
                contains(&reference["value"], session)
                    || contains(&reference["record_path"], session)
            })
    }
}

struct Directory {
    native: Option<PathBuf>,
    windows: Option<(String, PathBuf)>,
}

impl Directory {
    fn from_argument(value: &str) -> std::io::Result<Self> {
        let home_relative = value
            .strip_prefix("~//")
            .map(|rest| format!("~/{}", rest.trim_start_matches('/')));
        let path = crate::worktree::expand_tilde_path(home_relative.as_deref().unwrap_or(value));
        let directory = Self::from_path(&path);
        if directory
            .native
            .as_ref()
            .is_some_and(|path| !path.has_root())
            && !super::target::is_remote()
        {
            return Ok(Self::from_path(&std::env::current_dir()?.join(path)));
        }
        Ok(directory)
    }

    fn from_path(path: &Path) -> Self {
        if let Some(text) = path.to_str() {
            let bytes = text.as_bytes();
            let drive =
                matches!(bytes, [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic());
            let explicit_windows = drive || text.starts_with(r"\\");
            if explicit_windows || text.starts_with("//") {
                let slashes = text.replace('\\', "/");
                if let Some((root, tail)) = windows_root(&slashes, drive) {
                    let root = if drive {
                        root.to_ascii_uppercase()
                    } else {
                        root.to_owned()
                    };
                    return Self {
                        native: (!explicit_windows).then(|| clean_path(path)),
                        windows: Some((
                            root,
                            clean_path(Path::new(if tail.is_empty() { "/" } else { tail })),
                        )),
                    };
                }
            }
        }
        Self {
            native: Some(clean_path(path)),
            windows: None,
        }
    }

    fn contains(&self, candidate: &Path) -> bool {
        let candidate = Self::from_path(candidate);
        // Slash-only UNC spellings can be Unix paths. Compare native
        // components first when both paths admit that interpretation.
        if let (Some(directory), Some(path)) = (&self.native, &candidate.native) {
            return path.has_root() == directory.has_root() && path.starts_with(directory);
        }
        self.windows
            .as_ref()
            .zip(candidate.windows.as_ref())
            .is_some_and(|((root, path), (candidate_root, candidate))| {
                root == candidate_root && candidate.starts_with(path)
            })
    }
}

// Keep the drive or UNC share separate so a foreign path stays rooted on any client.
fn windows_root(path: &str, drive: bool) -> Option<(&str, &str)> {
    if drive {
        return Some(path.split_at(2));
    }
    let (host, rest) = path.strip_prefix("//")?.split_once('/')?;
    let share = rest.split('/').next()?;
    (!host.is_empty() && !share.is_empty()).then(|| path.split_at(3 + host.len() + share.len()))
}

fn clean_path(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(clean.components().next_back(), Some(Component::Normal(_))) =>
            {
                clean.pop();
            }
            Component::ParentDir if clean.has_root() => {}
            _ => clean.push(component.as_os_str()),
        }
    }
    clean
}

fn field_value<'a>(row: &'a Value, field: &str) -> Option<&'a Value> {
    field.split('.').try_fold(row, |value, key| value.get(key))
}

fn schema_has_field(root: &Value, schema: &Value, path: &str) -> bool {
    if schema.as_bool() == Some(true) {
        return true;
    }
    if let Some(target) = schema
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| reference.strip_prefix('#'))
        .and_then(|pointer| root.pointer(pointer))
    {
        return schema_has_field(root, target, path);
    }
    if ["anyOf", "oneOf"].iter().any(|key| {
        schema[*key].as_array().is_some_and(|branches| {
            branches
                .iter()
                .any(|branch| schema_has_field(root, branch, path))
        })
    }) {
        return true;
    }
    let (key, remaining) = path
        .split_once('.')
        .map_or((path, None), |(key, rest)| (key, Some(rest)));
    let property = schema["properties"].get(key).or_else(|| {
        let pattern = schema["propertyNames"]["pattern"].as_str();
        if pattern.is_some_and(|pattern| {
            !regex::Regex::new(pattern).is_ok_and(|regex| regex.is_match(key))
        }) {
            return None;
        }
        schema
            .get("additionalProperties")
            .filter(|value| value.as_bool() != Some(false))
    });
    property.is_some_and(|schema| remaining.is_none_or(|rest| schema_has_field(root, schema, rest)))
}

fn format_rows(layout: &Layout, fields: &[&str], rows: &[Value]) -> String {
    let mut output = String::new();
    let cells = |row: &Value| {
        fields
            .iter()
            .map(|field| cell(field_value(row, field)))
            .collect::<Vec<_>>()
    };
    if matches!(layout, Layout::Brief) {
        for row in rows {
            output.push_str(&cells(row).join("\t"));
            output.push('\n');
        }
        return output;
    }

    let headers: Vec<_> = fields.iter().map(|field| escape_controls(field)).collect();
    let mut widths: Vec<_> = headers.iter().map(|field| field.width()).collect();
    let rows: Vec<_> = rows.iter().map(cells).collect();
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.width());
        }
    }
    let mut write_row = |row: &[&str]| {
        for (index, (cell, width)) in row.iter().zip(&widths).enumerate() {
            if index > 0 {
                output.push_str("  ");
            }
            output.push_str(cell);
            output.extend(std::iter::repeat_n(' ', width - cell.width()));
        }
        output.push('\n');
    };
    write_row(&headers.iter().map(String::as_str).collect::<Vec<_>>());
    for row in &rows {
        write_row(&row.iter().map(String::as_str).collect::<Vec<_>>());
    }
    output
}

fn cell(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => escape_controls(text),
        Some(value) => escape_controls(&value.to_string()),
    }
}

fn escape_controls(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            ch if ch.is_control() => escaped.extend(ch.escape_unicode()),
            ch => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn options(kind: ListKind, name: &str, args: &[&str]) -> ListOptions {
        try_options(kind, name, args).unwrap()
    }

    fn try_options(kind: ListKind, name: &str, args: &[&str]) -> Result<ListOptions, ParseError> {
        let matches = crate::cli::spec::command().try_get_matches_from(
            ["herdr", name, "list"]
                .into_iter()
                .chain(args.iter().copied()),
        )?;
        ListOptions::from_matches(
            kind,
            matches
                .subcommand_matches(name)
                .unwrap()
                .subcommand_matches("list")
                .unwrap(),
        )
    }

    #[test]
    fn lists_preserve_default_json_and_use_their_own_brief_columns() {
        for (kind, name, mut response, expected) in [
            (
                ListKind::Pane,
                "pane",
                json!({"id":"cli:pane:list","result":{"type":"pane_list","panes":[
                    {"pane_id":"p1","agent_status":"idle","agent":null,"label":"Build","cwd":"/project"}
                ]}}),
                "p1\tidle\t\tBuild\t/project\n",
            ),
            (
                ListKind::Workspace,
                "workspace",
                json!({"id":"cli:workspace:list","result":{"type":"workspace_list","workspaces":[
                    {"workspace_id":"w1","number":1,"label":"Build","pane_count":2,"tab_count":1,"agent_status":"idle"}
                ]}}),
                "w1\t1\tBuild\t2\t1\tidle\n",
            ),
            (
                ListKind::Agent,
                "agent",
                json!({"id":"cli:agent:list","result":{"type":"agent_list","agents":[
                    {"name":"builder","agent":"claude","agent_status":"working","pane_id":"p1","workspace_id":"w1"}
                ]}}),
                "builder\tclaude\tworking\tp1\tw1\t\n",
            ),
        ] {
            let original = response.to_string();
            assert_eq!(
                options(kind, name, &[]).render(&mut response).unwrap(),
                None
            );
            assert_eq!(response.to_string(), original);
            assert_eq!(
                options(kind, name, &["--brief"])
                    .render(&mut response)
                    .unwrap()
                    .as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn pane_list_intersects_label_directory_and_session_filters() {
        let mut response = json!({"result":{"panes":[
            {"pane_id":"match","label":"Build API","cwd":"/other","foreground_cwd":"/project/sub",
             "agent_session":{"value":"session-a","record_path":"/records/TASK.jsonl"}},
            {"pane_id":"exact","label":"Build tests","cwd":"/project",
             "agent_session":{"value":"task-b"}},
            {"pane_id":"sibling","label":"Build","cwd":"/project-other","agent_session":{"value":"task-c"}},
            {"pane_id":"label","label":"Deploy","cwd":"/project","agent_session":{"value":"task-d"}},
            {"pane_id":"session","label":"Build","cwd":"/project","agent_session":{"value":"other"}}
        ]}});
        let list = options(
            ListKind::Pane,
            "pane",
            &[
                "--workspace",
                "w1",
                "--label",
                "bUiLd",
                "--cwd",
                "/project/",
                "--agent-session",
                "tAsK",
                "--brief",
                "--fields",
                "agent_session.value,pane_id,agent_session.record_path",
            ],
        );
        assert_eq!(
            list.render(&mut response).unwrap().as_deref(),
            Some("session-a\tmatch\t/records/TASK.jsonl\ntask-b\texact\t\n")
        );
    }

    #[test]
    fn workspace_list_filters_and_aligns_columns_by_display_width() {
        let mut response = json!({"result":{"workspaces":[
            {"label":"猫基盤","number":2,"worktree":{"checkout_path":"/tree"}},
            {"label":"基盤","number":3},
            {"label":"unrelated-long-label","number":10}
        ]}});
        let list = options(
            ListKind::Workspace,
            "workspace",
            &[
                "--label",
                "基盤",
                "--table",
                "--fields",
                "label,number,worktree.checkout_path",
            ],
        );
        assert_eq!(
            list.render(&mut response).unwrap().unwrap(),
            concat!(
                "label   number  worktree.checkout_path\n",
                "猫基盤  2       /tree                 \n",
                "基盤    3                             \n",
            )
        );
    }

    #[test]
    fn agent_list_filters_json_using_foreground_cwd_and_both_session_values() {
        let mut response = json!({"id":"cli:agent:list","result":{"type":"agent_list","agents":[
            {"pane_id":"p1","cwd":"/project","agent_session":{"record_path":"/records/TEST.jsonl"}},
            {"pane_id":"p2","foreground_cwd":"/project/child","agent_session":{"value":"test"}},
            {"pane_id":"p3","foreground_cwd":"/project-sibling","agent_session":{"value":"test"}},
            {"pane_id":"p4","cwd":"/project"}
        ]}});
        let list = options(
            ListKind::Agent,
            "agent",
            &["--cwd", "/project", "--agent-session", "TeSt"],
        );
        assert!(list.render(&mut response).unwrap().is_none());
        assert_eq!(
            response,
            json!({"id":"cli:agent:list","result":{"type":"agent_list","agents":[
                {"pane_id":"p1","cwd":"/project","agent_session":{"record_path":"/records/TEST.jsonl"}},
                {"pane_id":"p2","foreground_cwd":"/project/child","agent_session":{"value":"test"}}
            ]}})
        );
    }

    #[test]
    fn list_layouts_keep_valid_columns_even_when_there_are_no_values() {
        let mut response = json!({"result":{"workspaces":[]}});
        for (flag, expected) in [
            ("--table", "number  worktree.checkout_path\n"),
            ("--brief", ""),
        ] {
            let list = options(
                ListKind::Workspace,
                "workspace",
                &[flag, "--fields", "number,worktree.checkout_path"],
            );
            assert_eq!(
                list.render(&mut response).unwrap().as_deref(),
                Some(expected)
            );
        }
        let invalid = try_options(
            ListKind::Workspace,
            "workspace",
            &["--brief", "--fields", "worktree.typo"],
        );
        assert!(matches!(invalid, Err(ParseError::Usage(message))
            if message.contains("worktree.typo")));
        assert_eq!(
            crate::cli::workspace::run_workspace_command(
                &["list", "--brief", "--fields", "worktree.typo"].map(str::to_owned)
            )
            .unwrap(),
            2
        );

        let mut response = json!({"result":{"panes":[
            {"pane_id":"p1","label":"line one\nline two\tend","focused":true,"future":{"flag":true}}
        ]}});
        assert!(matches!(
            try_options(ListKind::Pane, "pane", &["--brief", "--fields", "future.flag"]),
            Err(ParseError::Usage(message)) if message.contains("future.flag")
        ));
        let list = options(
            ListKind::Pane,
            "pane",
            &[
                "--brief",
                "--fields",
                "focused,agent_session.record_path,label",
            ],
        );
        assert_eq!(
            list.render(&mut response).unwrap().as_deref(),
            Some("true\t\tline one\\nline two\\tend\n")
        );
    }

    #[test]
    fn list_commands_reject_incompatible_options_without_transport() {
        for (run, unsupported) in [
            (
                crate::cli::pane::run_pane_command as fn(&[String]) -> std::io::Result<i32>,
                "--limit",
            ),
            (crate::cli::workspace::run_workspace_command, "--cwd"),
            (crate::cli::agent::run_agent_command, "--label"),
        ] {
            for args in [
                ["list", "--brief", "--table"],
                ["list", "--fields", "pane_id"],
                ["list", unsupported, "text"],
            ] {
                assert_eq!(run(&args.map(str::to_owned)).unwrap(), 2, "{args:?}");
            }
        }
    }

    #[test]
    fn unknown_list_fields_fail_before_transport() {
        use crate::api::client::{ApiClient, ConnectionTarget};

        let socket = std::env::temp_dir()
            .join(crate::terminal::TerminalId::alloc().as_str())
            .join("api.sock");
        let client = ApiClient::for_target(ConnectionTarget::SocketPath(socket));
        crate::cli::target::with_test_client(client, || {
            for (run, field) in [
                (
                    crate::cli::pane::run_pane_command as fn(&[String]) -> std::io::Result<i32>,
                    "pane_id.typo",
                ),
                (
                    crate::cli::workspace::run_workspace_command,
                    "worktree.typo",
                ),
                (crate::cli::agent::run_agent_command, "agent_session.typo"),
            ] {
                let args = ["list", "--brief", "--fields", field].map(str::to_owned);
                assert_eq!(run(&args).unwrap(), 2, "{field}");
            }
        });
        for field in [
            "-unknown",
            "tokens.bad key",
            "state_labels.working.deeper",
            "tokens.",
        ] {
            assert!(
                matches!(
                    try_options(ListKind::Pane, "pane", &["--brief", "--fields", field]),
                    Err(ParseError::Usage(message)) if message.contains(field)
                ),
                "{field}"
            );
        }
    }

    #[test]
    fn list_map_fields_are_valid_without_matching_rows_or_keys() {
        let flags = [
            "--table",
            "--fields",
            "tokens.branch,tokens.pr,state_labels.working",
        ];
        let list = options(ListKind::Pane, "pane", &flags);
        let mut empty = json!({"result":{"panes":[]}});
        assert_eq!(
            list.render(&mut empty).unwrap().as_deref(),
            Some("tokens.branch  tokens.pr  state_labels.working\n")
        );
        let flags = [
            "--brief",
            "--fields",
            "tokens.branch,tokens.pr,state_labels.working",
        ];
        let list = options(ListKind::Pane, "pane", &flags);
        let mut panes = json!({"result":{"panes":[
            {"tokens":{"branch":"feature"}}, {"state_labels":{"working":"running"}}, {}
        ]}});
        assert_eq!(
            list.render(&mut panes).unwrap().as_deref(),
            Some("feature\t\t\n\t\trunning\n\t\t\n")
        );
    }

    #[test]
    fn list_text_options_accept_hyphen_leading_values() {
        let cwd = std::env::current_dir().unwrap();
        let mut panes = json!({"result":{"panes":[
            {"pane_id":"p1","label":"api -v2",
             "agent_session":{"value":"run-3c48"}, "cwd":cwd.join("-build"),
             "tokens":{"-label":"marker"}}
        ]}});
        let list = options(
            ListKind::Pane,
            "pane",
            &[
                "--brief",
                "--fields",
                "tokens.-label",
                "--label",
                "-v2",
                "--agent-session",
                "-3c48",
                "--cwd",
                "-build",
            ],
        );
        assert_eq!(
            list.render(&mut panes).unwrap().as_deref(),
            Some("marker\n")
        );
    }

    #[test]
    fn table_measures_escaped_terminal_controls() {
        let mut panes = json!({"result":{"panes":[
            {"label":"\u{1b}[32m猫\u{1b}[0m\u{85}\u{7f}\u{0}", "pane_id":"p1"},
            {"label":"plain", "pane_id":"p2"}
        ]}});
        let list = options(
            ListKind::Pane,
            "pane",
            &["--table", "--fields", "label,pane_id"],
        );
        let escaped = r"\u{1b}[32m猫\u{1b}[0m\u{85}\u{7f}\u{0}";
        let label_width = 38;
        assert_eq!(
            list.render(&mut panes).unwrap().unwrap(),
            format!(
                "{:<label_width$}  pane_id\n{escaped}  p1     \n{:<label_width$}  p2     \n",
                "label", "plain"
            )
        );

        let mut agents = json!({"result":{"agents":[{"state_labels":{"working":"run\u{9b}"}}]}});
        let list = options(
            ListKind::Agent,
            "agent",
            &["--brief", "--fields", "state_labels"],
        );
        assert_eq!(
            list.render(&mut agents).unwrap().as_deref(),
            Some(concat!(r#"{"working":"run\u{9b}"}"#, "\n"))
        );
    }

    #[test]
    fn list_cwd_resolves_local_relative_paths_and_cleans_parent_components() {
        let cwd = std::env::current_dir().unwrap();
        let sibling = cwd.with_file_name(format!(
            "{}-other",
            cwd.file_name().unwrap().to_string_lossy()
        ));
        let mut response = json!({"result":{"panes":[
            {"pane_id":"root","cwd":cwd},
            {"pane_id":"child","cwd":cwd.join("child")},
            {"pane_id":"sibling","cwd":sibling},
            {"pane_id":"reported-relative","cwd":"child"}
        ]}});
        for query in [PathBuf::from("."), cwd.join("sub").join("..")] {
            let list = options(
                ListKind::Pane,
                "pane",
                &[
                    "--cwd",
                    query.to_str().unwrap(),
                    "--brief",
                    "--fields",
                    "pane_id",
                ],
            );
            assert_eq!(
                list.render(&mut response).unwrap().as_deref(),
                Some("root\nchild\n")
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn list_cwd_treats_repeated_unix_root_separators_as_native() {
        let response = json!({"result":{"panes":[
            {"pane_id":"child","cwd":"/project/root/child"},
            {"pane_id":"repeated-root","cwd":"//project/root/other"},
            {"pane_id":"sibling","cwd":"/project/root-other/child"}
        ]}});
        for directory in ["//project/root", "/project/root"] {
            let list = options(
                ListKind::Pane,
                "pane",
                &["--cwd", directory, "--brief", "--fields", "pane_id"],
            );
            assert_eq!(
                list.render(&mut response.clone()).unwrap().as_deref(),
                Some("child\nrepeated-root\n"),
                "{directory}"
            );
        }
    }

    #[test]
    fn forwarded_list_keeps_windows_shares_rooted_at_their_own_boundary() {
        use crate::api::client::ApiClient;

        crate::cli::target::with_test_client(ApiClient::local(), || {
            let response = json!({"result":{"panes":[
                {"pane_id":"child","cwd":r"\\host\share\child"},
                {"pane_id":"other","cwd":"//host/share/other"},
                {"pane_id":"sibling","cwd":r"\\host\share-other\child"},
                {"pane_id":"same-path-on-client","cwd":std::env::current_dir().unwrap()}
            ]}});
            for directory in [r"\\host\share\folder\..", "//host/share/folder/.."] {
                let list = options(
                    ListKind::Pane,
                    "pane",
                    &["--cwd", directory, "--brief", "--fields", "pane_id"],
                );
                assert_eq!(
                    list.render(&mut response.clone()).unwrap().as_deref(),
                    Some("child\nother\n"),
                    "{directory}"
                );
            }
            let list = options(
                ListKind::Pane,
                "pane",
                &["--cwd", ".", "--brief", "--fields", "pane_id"],
            );
            assert_eq!(
                list.render(&mut response.clone()).unwrap().as_deref(),
                Some("")
            );
        });
    }

    #[test]
    fn agent_list_accepts_windows_directory_paths_from_a_server() {
        let mut response = json!({"result":{"agents":[
            {"pane_id":"p1","cwd":r"C:\project\child"},
            {"pane_id":"p2","cwd":r"C:\project-other"},
            {"pane_id":"p3","cwd":r"D:\project\child"},
        ]}});
        let list = options(
            ListKind::Agent,
            "agent",
            &["--cwd", r"C:\project", "--brief", "--fields", "pane_id"],
        );
        assert_eq!(list.render(&mut response).unwrap().as_deref(), Some("p1\n"));
        let list = options(
            ListKind::Agent,
            "agent",
            &[
                "--cwd",
                r"C:\project\child\..",
                "--brief",
                "--fields",
                "pane_id",
            ],
        );
        assert_eq!(list.render(&mut response).unwrap().as_deref(), Some("p1\n"));
    }

    #[test]
    fn list_cwd_expands_the_client_home_directory() {
        let Some(home) = crate::worktree::home_dir() else {
            return;
        };
        let Some(outside_home) = home.parent() else {
            return;
        };
        let response = json!({"result":{"agents":[
            {"pane_id":"p1","cwd":home.join("project").join("child")},
            {"pane_id":"p2","cwd":home.join("project-other")},
            {"pane_id":"outside-home","cwd":outside_home},
        ]}});
        for (directory, expected) in [
            ("~/project", "p1\n"),
            ("~//project", "p1\n"),
            ("~", "p1\np2\n"),
            ("~//", "p1\np2\n"),
        ] {
            let list = options(
                ListKind::Agent,
                "agent",
                &["--cwd", directory, "--brief", "--fields", "pane_id"],
            );
            assert_eq!(
                list.render(&mut response.clone()).unwrap().as_deref(),
                Some(expected),
                "{directory}"
            );
        }
        #[cfg(windows)]
        {
            let list = options(
                ListKind::Agent,
                "agent",
                &["--cwd", r"~\project", "--brief", "--fields", "pane_id"],
            );
            assert_eq!(
                list.render(&mut response.clone()).unwrap().as_deref(),
                Some("p1\n")
            );
        }
    }
}
