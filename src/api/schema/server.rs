use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
pub struct PingParams {}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct ServerLiveHandoffParams => ServerLiveHandoffProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub import_exe: Option<String> => crate::cli::projection::Field::new(None).input(
            crate::cli::projection::Input::value("import-exe", "path", |slot, value| {
                *slot = Some(value.to_owned());
                Ok(())
            }).path()
        ),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub expected_protocol: Option<u32> => crate::cli::projection::Field::new(None).input(
            crate::cli::projection::Input::value("expected-protocol", "n", |slot, value| {
                *slot = Some(value.parse::<u32>().map_err(|_| {
                    crate::cli::projection::ParseError::Usage(format!("invalid expected protocol: {value}"))
                })?);
                Ok(())
            })
        ),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub expected_version: Option<String> => crate::cli::projection::Field::new(None).input(
            crate::cli::projection::Input::value("expected-version", "version", |slot, value| {
                *slot = Some(value.to_owned());
                Ok(())
            })
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ServerSshAgentRegisterParams {
    /// Absolute remote-host agent socket. Registration lasts until this API connection closes.
    pub socket_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ServerLookupPlaceParams {
    /// What to look up. Text starting with `/` or `~` is a literal path,
    /// checked for existence; anything else is a place name, matched
    /// case-insensitively against the directories this server remembers.
    pub query: String,
    /// How many places to answer with, capped at eight. Absent means the
    /// cap. Zero is refused rather than answered, which is what the
    /// declared minimum says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub limit: Option<u32>,
}

/// Search cached agent sessions. All filters are optional; an empty query browses.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ServerSearchSessionsParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terms: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Include folded children and records never hosted by this server. Defaults to false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_headless: Option<bool>,
    /// Defaults to 50 and is capped at 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Reserved; accepted and ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding: Option<Vec<f64>>,
}

/// Which of the server's memories held a place. Never a disk search: a
/// directory nobody has opened here is not a place this server can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlaceSource {
    /// A directory one of this server's own workspaces stands in, live or
    /// in the persisted layout.
    Workspace,
    /// The z frecency database.
    Z,
    /// The Claude Code project list.
    Claude,
    /// The working directory of a live tmux pane.
    Tmux,
    /// The working directory a recent agent session started in.
    Session,
    /// The checkout a directory that is gone belonged to, as an agent
    /// session there recorded it: the repository a removed worktree was
    /// added from. Only ever the first answer to a literal path that no
    /// longer exists.
    Project,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PlaceInfo {
    /// Absolute path of a directory that exists on this server.
    pub path: String,
    /// The memory this place came out of.
    pub source: PlaceSource,
}

/// User-level defaults only; absent fields remain explicit nulls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentDefault {
    #[serde(deserialize_with = "required_nullable")]
    #[schemars(schema_with = "nullable_schema::<String>")]
    pub model: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    #[schemars(schema_with = "nullable_schema::<String>")]
    pub effort: Option<String>,
    /// User-level permission strings, if any were configured.
    #[serde(default)]
    pub permissions: Option<AgentPermissionsDefault>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentPermissionsDefault {
    #[serde(deserialize_with = "required_nullable")]
    #[schemars(schema_with = "nullable_schema::<String>")]
    pub approval: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    #[schemars(schema_with = "nullable_schema::<String>")]
    pub sandbox: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    #[schemars(schema_with = "nullable_schema::<String>")]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentSettingsReason {
    NoSettings,
    Unreadable,
}

/// Exactly one of `default` and `reason` is non-null.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentSettings {
    #[serde(deserialize_with = "required_nullable")]
    #[schemars(schema_with = "nullable_schema::<AgentDefault>")]
    pub default: Option<AgentDefault>,
    #[serde(deserialize_with = "required_nullable")]
    #[schemars(schema_with = "nullable_schema::<AgentSettingsReason>")]
    pub reason: Option<AgentSettingsReason>,
}

// Keep null in the schema without Option's implicit key optionality.
fn nullable_schema<T: schemars::JsonSchema>(
    generator: &mut schemars::SchemaGenerator,
) -> schemars::Schema {
    <Option<T> as schemars::JsonSchema>::json_schema(generator)
}

fn required_nullable<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PiAgentSettings {
    #[serde(flatten)]
    pub settings: AgentSettings,
    /// The models `enabledModels` names, as `provider/id` in pattern order,
    /// expanded against `pi --list-models`; empty when unset or unreadable.
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ClaudeAgentSettings {
    #[serde(flatten)]
    pub settings: AgentSettings,
    /// Herdr's Claude Code aliases, independent of the settings file.
    #[serde(default)]
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CodexAgentSettings {
    #[serde(flatten)]
    pub settings: AgentSettings,
    /// Listed models in cache order. Empty when the cache is unavailable.
    #[serde(default)]
    pub models: Vec<CodexModel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CodexModel {
    /// The slug accepted by Codex's `-m` flag.
    pub id: String,
    /// The display name, or the slug if the cache omits it.
    pub name: String,
    /// Supported reasoning efforts in cache order.
    pub efforts: Vec<String>,
}

/// One model agy offers: the id its `--model` flag takes and the name agy
/// shows for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgyModel {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgyAgentSettings {
    /// Every model `agy models` listed, in its order. Empty while agy is not
    /// installed, cannot list, or has not answered since the server started.
    pub models: Vec<AgyModel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AttachmentCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_pane: Option<String>,
    /// Attachment bytes encoded as standard base64 (RFC 4648, padding
    /// accepted). At most `capabilities.file_attachments.chunk_bytes`
    /// decoded, so the request still fits the unchanged message cap.
    pub bytes_b64: String,
    /// The file's own name, as the client knows it. Absent keeps the photo
    /// contract exactly: the bytes must sniff as JPEG, PNG, or WebP, and the
    /// server names the file alone. Present accepts any bytes verbatim and
    /// carries the sanitized name into the stored file's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AttachmentBeginParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_pane: Option<String>,
    /// The file's own name, sanitized by the server into the stored name.
    pub name: String,
    /// Total bytes the upload will carry. Refused up front when it is over
    /// `capabilities.file_attachments.max_bytes` or the scratch volume has
    /// no room for it.
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AttachmentAppendParams {
    /// The `upload_id` `attachment.begin` minted. Opaque: echo it back.
    pub upload_id: String,
    /// Byte offset this chunk starts at, which must equal the bytes already
    /// on disk — the partial file is the whole upload state.
    pub offset: u64,
    /// Chunk bytes encoded as standard base64, at most
    /// `capabilities.file_attachments.chunk_bytes` decoded.
    pub bytes_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AttachmentCommitParams {
    /// The `upload_id` `attachment.begin` minted.
    pub upload_id: String,
    /// Total bytes the finished file must hold. A partial of any other size
    /// is refused and left alone.
    pub size: u64,
}

/// What a chunked upload may carry on this server. Absent from the pong
/// capabilities of a server that predates files, which takes photos only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FileAttachmentsCapability {
    /// Largest total size `attachment.begin` accepts.
    pub max_bytes: u64,
    /// Largest decoded payload one `attachment.create` or
    /// `attachment.append` may carry, so a client sizes its chunks from the
    /// server instead of hard-coding the message cap.
    pub chunk_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ServerCapabilities {
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub private_panes: bool,
    /// Supports connection-scoped password requests and WebSocket answers.
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub password_requests: bool,
    /// Supports the checked `secret` form of `password_request.ask`.
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub secret_requests: bool,
    /// Supports sign-in claims through `password_request.ask`.
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub sign_in_requests: bool,
    /// Supports keeping and reusing answers to eligible password requests.
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub password_keep: bool,
    /// Supports password requests detected at the pane PTY and SSH password entry.
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub password_prompts: bool,
    /// Pane input timestamps and `preserve_activity` on agent.prompt, pane.send_text
    /// and pane.send_input. Clients must omit the flag without this capability.
    #[serde(default)]
    pub input_activity: bool,
    pub live_handoff: bool,
    #[serde(default)]
    pub detached_server_daemon: bool,
    /// Stable client-owned endpoint generation supported by this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_protocol_generation: Option<u32>,
    /// Whether this server supports explicit client-shell surface interest.
    #[serde(default)]
    pub surface_interest: bool,
    /// Whether this server supports endpoint health probes.
    #[serde(default)]
    pub health_check: bool,
    /// Supports connection-scoped `server.ssh_agent.register` on the local JSON API.
    #[serde(default)]
    pub ssh_agent_registration: bool,
    /// Whether `pane.send_input` dedupes by `send_id`, so a client may
    /// safely re-issue an unacked send after a reconnect. Additive: absent
    /// (false) in pongs of servers that predate it.
    #[serde(default)]
    pub send_affirm: bool,
    /// Whether this server serves requests that arrive on a connection while
    /// one of that connection's streams is running, so a client may subscribe
    /// once and keep issuing requests on the same connection.
    ///
    /// It describes the server, not one connection: transports that frame
    /// messages (WebSocket) honor it, while the Unix socket cannot multiplex
    /// and still ends the connection on payload during a stream. Reported
    /// identically on every transport, because the pong payload is contracted
    /// to be byte-identical across them. Additive: absent (false) in pongs of
    /// servers that predate it.
    #[serde(default)]
    pub stream_multiplex: bool,
    /// Whether this server keeps a credential registry: the
    /// pairing's managing credential plus any minted limited credentials,
    /// with `credential.mint`, `credential.list`, `credential.revoke`, and
    /// `credential.revoke_all`. Additive: absent (false) in pongs of servers
    /// that predate it, which refuse the verbs as unparseable methods.
    #[serde(default)]
    pub credential_registry: bool,
    /// Whether this server stores any file as an attachment — a `name` on
    /// `attachment.create`, plus `attachment.begin`/`append`/`commit` for a
    /// file beyond one message — and the sizes it accepts. Additive: absent
    /// in pongs of servers that predate it, which take photos only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_attachments: Option<FileAttachmentsCapability>,
    /// Supports named file marks on opt-in pane reads when enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named_files: Option<NamedFilesCapability>,
    /// Whether `pane.report_agent` honors `cancelled`: an idle report for a
    /// run the user cancelled, which settles without a completion. Additive:
    /// absent (false) in pongs of servers that predate it, which ignore the
    /// field and read the report as a finished run, so an integration sends
    /// `cancelled` only to a server that declares this.
    #[serde(default)]
    pub agent_report_cancelled: bool,
    /// Whether `agent.prompt` honors delivery-time identity and status
    /// expectations (`expect_terminal`, `expect_agent`, `expect_session`,
    /// `if_status`) instead of ignoring unknown fields. Additive: absent
    /// (false) in pongs of servers that predate it.
    #[serde(default)]
    pub agent_prompt_expectations: bool,
    /// Whether pane.rename accepts kept_through without rewriting the label.
    /// Clients must omit kept_through unless this capability is advertised.
    #[serde(default)]
    pub pane_name_keep_verdicts: bool,
    /// Supports `pane.turn_index` for pi session records, and for agy
    /// conversation transcripts on servers that read them.
    #[serde(default)]
    pub turn_index: bool,
    /// Supports `server.agent_settings` for user-level agent defaults.
    #[serde(default)]
    pub agent_settings: bool,
    /// Supports `pane.preface`: a pane's earlier turns quoted from its
    /// session record. Additive: absent (false) in pongs of servers that
    /// predate it.
    #[serde(default)]
    pub preface: bool,
    /// `pane.read` honors `continuity` and `continue_from` on ANSI reads of
    /// `recent` and `recent_unwrapped`. Additive: absent (false) in pongs of
    /// servers that predate it, which ignore both fields.
    #[serde(default)]
    pub read_continuity: bool,
    /// Every `pane.read` reply carries `alternate_screen`, sampled with the
    /// window's text. Additive: absent (false) in pongs of servers that
    /// predate it, whose replies omit the field.
    #[serde(default)]
    pub read_alternate_screen: bool,
    /// Supports matching newly observed lines with `pane.wait_for_output` and `new_only`.
    #[serde(default)]
    pub wait_for_output_new_only: bool,
    /// Accepts claimed_starter on tab.create, workspace.create, and worktree.create.
    #[serde(default)]
    pub claimed_starters: bool,
    /// ANSI pane reads include Kitty picture placements and support fetching their payloads.
    #[serde(default)]
    pub pane_pictures: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NamedFilesCapability {
    pub chunk_bytes: u64,
    pub max_bytes: u64,
    /// The server supports `pane.files`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files: bool,
    /// The server supports `pane.changes` and `pane.change.open`. Offered on macOS and Linux.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changes: bool,
    /// The server supports `pane.change.hunks` and changed-file ids in named-file requests.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub change_marks: bool,
    /// The server supports `pane.file.search` and `pane.file.related`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub file_search: bool,
    /// The server supports `pane.checkouts`, `pane.commits`, `pane.commit.card`
    /// and `checkout_id` in `pane.changes` and `pane.file.search`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checkouts: bool,
    /// The server supports `pane.work` and marks work checkouts in `pane.checkouts`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work: bool,
    /// Live project and folder access, blocked checkout reports, and all-files tree listings.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reach: bool,
    /// The server supports `pane.work.search`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work_search: bool,
    /// The server supports marked commit hashes, their files and their previews.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub named_commits: bool,
    /// Sent prompt pictures can be marked and opened by id.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prompt_pictures: bool,
    /// File listings can mark writes from the pane family's session records.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub written: bool,
    /// Checkout tree levels, Named folders and relative checkout paths.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tree: bool,
    /// The server supports `pane.line.change`, `pane.commit.change` and
    /// `pane.file.history`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history: bool,
    /// The server supports `pane.name.find`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub find_name: bool,
    /// Highest preview level supported by `pane.file.open`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<u32>,
    /// Lifetime of a file ticket from issue or renewal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket_ttl_ms: Option<u64>,
    /// The server supports `pane.file.stat`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stat: bool,
    /// The server supports the two byte places in `pane.file.open`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub byte_places: bool,
    /// The server supports `pane.file.links` for text previews.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub file_links: bool,
    /// The server supports `pane.file.bytes`. The value is the most bytes one request returns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// The server supports `pane.file.info`, and `pane.file.open` names a
    /// file's format when its `accept` holds `info`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub info: bool,
    /// The server supports `tree_text` on `pane.file.info`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub info_tree_text: bool,
    /// The server supports `pane.file.entries`, and the methods that read a
    /// file take the id of an archive's entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries: Option<ArchiveEntriesCapability>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ArchiveEntriesCapability {
    /// The most entries one reply lists.
    pub folder: u64,
    /// The size in bytes of the largest entry that opens.
    pub max_bytes: u64,
    /// How many archives deep an entry may sit. The file on disk is the first.
    pub depth: u64,
}
