use std::cell::OnceCell;
use std::path::{Path, PathBuf};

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
                .requires("list-layout")
                .help("Select comma-separated fields, including dotted paths"),
        ];
        if !matches!(self, Self::Agent) {
            args.push(
                Arg::new("label")
                    .long("label")
                    .value_name("TEXT")
                    .help("Match a label by case-insensitive substring"),
            );
        }
        if !matches!(self, Self::Workspace) {
            args.extend([
                Arg::new("cwd").long("cwd").value_name("PATH").value_hint(ValueHint::DirPath)
                    .help("Match a working directory at or below this path"),
                Arg::new("agent-session").long("agent-session").value_name("TEXT")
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
    cwd: Option<PathBuf>,
    agent_session: Option<String>,
}

impl ListOptions {
    pub(super) fn from_matches(kind: ListKind, matches: &ArgMatches) -> Self {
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
        Self {
            kind,
            layout,
            fields: get("fields").map(|fields| {
                fields
                    .split(',')
                    .map(|field| field.trim().to_owned())
                    .collect()
            }),
            label: get("label").map(str::to_lowercase),
            cwd: get("cwd").map(expand_home),
            agent_session: get("agent-session").map(str::to_lowercase),
        }
    }

    pub(super) fn print(&self, mut response: Value) -> std::io::Result<i32> {
        match self.render(&mut response) {
            Ok(Some(output)) => {
                if !output.is_empty() {
                    print!("{output}");
                }
                Ok(0)
            }
            Ok(None) => super::print_response(&response),
            Err(ParseError::Usage(message)) => {
                eprintln!("{message}");
                Ok(2)
            }
            Err(ParseError::Io(error)) => Err(error),
            Err(ParseError::Clap(error)) => super::print_clap_error(&error),
        }
    }

    fn render(&self, response: &mut Value) -> Result<Option<String>, ParseError> {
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
        // Optional fields can be absent even before filtering. The local schema
        // describes those keys, and the returned rows can expose newer keys.
        let fields = match &self.fields {
            Some(fields) => {
                let schema = OnceCell::new();
                for field in fields {
                    if !rows.iter().any(|row| field_value(row, field).is_some()) {
                        let root = schema.get_or_init(|| self.kind.item_schema()).as_value();
                        if !schema_has_field(root, root, field) {
                            return Err(ParseError::Usage(format!("unknown field: {field:?}")));
                        }
                    }
                }
                fields.iter().map(String::as_str).collect::<Vec<_>>()
            }
            None => self.kind.default_fields().to_vec(),
        };
        if has_filters {
            rows.retain(|row| self.includes(row));
        }
        Ok(self
            .layout
            .as_ref()
            .map(|layout| format_rows(layout, &fields, rows)))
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
                ["cwd", "foreground_cwd"]
                    .iter()
                    .any(|key| row[*key].as_str().is_some_and(|cwd| cwd_matches(cwd, path)))
            })
            && self.agent_session.as_ref().is_none_or(|session| {
                let reference = &row["agent_session"];
                contains(&reference["value"], session)
                    || contains(&reference["record_path"], session)
            })
    }
}

fn expand_home(path: &str) -> PathBuf {
    if let Some(relative) = path.strip_prefix("~/") {
        if let Some(home) = crate::worktree::home_dir() {
            return home.join(relative.trim_start_matches('/'));
        }
    }
    PathBuf::from(path)
}

fn cwd_matches(cwd: &str, directory: &Path) -> bool {
    // A forwarded list can contain Windows paths on a Unix client.
    if let Some(directory) = directory
        .to_str()
        .filter(|path| windows_path(path) && windows_path(cwd))
    {
        return Path::new(&cwd.replace('\\', "/")).starts_with(directory.replace('\\', "/"));
    }
    Path::new(cwd).starts_with(directory)
}

fn windows_path(path: &str) -> bool {
    matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
        || path.starts_with(r"\\")
}

fn field_value<'a>(row: &'a Value, field: &str) -> Option<&'a Value> {
    field.split('.').try_fold(row, |value, key| value.get(key))
}

fn schema_has_field(root: &Value, schema: &Value, path: &str) -> bool {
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
    schema["properties"]
        .get(key)
        .is_some_and(|property| remaining.is_none_or(|rest| schema_has_field(root, property, rest)))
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

    let mut widths: Vec<_> = fields.iter().map(|field| field.width()).collect();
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
    write_row(fields);
    for row in &rows {
        write_row(&row.iter().map(String::as_str).collect::<Vec<_>>());
    }
    output
}

fn cell(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text
            .replace('\t', "\\t")
            .replace('\n', "\\n")
            .replace('\r', "\\r"),
        Some(value) => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn options(kind: ListKind, name: &str, args: &[&str]) -> ListOptions {
        let matches = crate::cli::spec::command()
            .try_get_matches_from(
                ["herdr", name, "list"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .unwrap();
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
        let invalid = options(
            ListKind::Workspace,
            "workspace",
            &["--brief", "--fields", "worktree.typo"],
        );
        assert!(
            matches!(invalid.render(&mut response), Err(ParseError::Usage(message))
            if message.contains("worktree.typo"))
        );
        assert_eq!(invalid.print(response).unwrap(), 2);

        let mut response = json!({"result":{"panes":[
            {"pane_id":"p1","label":"line one\nline two\tend","future":{"flag":true}}
        ]}});
        let list = options(
            ListKind::Pane,
            "pane",
            &[
                "--brief",
                "--fields",
                "future.flag,agent_session.record_path,label",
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
    }

    #[test]
    fn list_cwd_expands_the_client_home_directory() {
        let Some(home) = crate::worktree::home_dir() else {
            return;
        };
        let mut response = json!({"result":{"agents":[
            {"pane_id":"p1","cwd":home.join("project").join("child")},
            {"pane_id":"p2","cwd":home.join("project-other")},
        ]}});
        let list = options(
            ListKind::Agent,
            "agent",
            &["--cwd", "~/project", "--brief", "--fields", "pane_id"],
        );
        assert_eq!(list.render(&mut response).unwrap().as_deref(), Some("p1\n"));
    }
}
