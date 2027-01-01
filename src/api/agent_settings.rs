//! User-level launch defaults, read without starting agents or touching panes.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{
    de::{
        value::{MapAccessDeserializer, SeqAccessDeserializer},
        IgnoredAny, MapAccess, SeqAccess, Visitor,
    },
    Deserialize, Deserializer,
};

use super::pi_models::PiModel;
use super::schema::{
    AgentDefault, AgentPermissionsDefault, AgentSettings, AgentSettingsReason, AgyAgentSettings,
    ClaudeAgentSettings, CodexAgentSettings, CodexModel, PiAgentSettings, ResponseResult,
    SuccessResponse,
};

const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;
const MAX_CODEX_CACHE_BYTES: u64 = 8 * 1024 * 1024;
const CLAUDE_MODEL_ALIASES: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];

pub(super) fn handle_settings(id: String) -> String {
    let agy = AgyAgentSettings {
        models: super::agy_models::models(),
    };
    let result = read_settings_with(
        crate::worktree::home_dir().as_deref(),
        |key| std::env::var_os(key),
        agy,
        super::pi_models::listing,
    );
    serde_json::to_string(&SuccessResponse {
        id: id.clone(),
        result,
    })
    .unwrap_or_else(|_| {
        super::server::error_response_json(
            id,
            "internal_error",
            "failed to encode agent settings".into(),
        )
    })
}

// Deserialize only the allowlisted fields. In particular, never retain or log
// arbitrary settings values or parser diagnostics, which can contain credentials.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiFile {
    default_provider: Option<String>,
    default_model: Option<String>,
    default_thinking_level: Option<String>,
    enabled_models: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeFile {
    model: Option<String>,
    effort_level: Option<String>,
}

#[derive(Deserialize)]
struct ClaudePermissionsFile {
    permissions: Option<JsonObject<ClaudePermissions>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudePermissions {
    default_mode: Option<String>,
}

#[derive(Deserialize)]
struct CodexFile {
    model: Option<String>,
    model_reasoning_effort: Option<String>,
    #[serde(default, deserialize_with = "read_permission_string")]
    approval_policy: Option<String>,
    #[serde(default, deserialize_with = "read_permission_string")]
    sandbox_mode: Option<String>,
}

fn read_permission_string<'de, D: Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    input.deserialize_any(PermissionString)
}

// Consume other valid settings shapes without keeping their contents.
struct PermissionString;

impl<'de> Visitor<'de> for PermissionString {
    type Value = Option<String>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a permission setting")
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Some(value.to_owned()))
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_seq<S: SeqAccess<'de>>(self, seq: S) -> Result<Self::Value, S::Error> {
        IgnoredAny::deserialize(SeqAccessDeserializer::new(seq))?;
        Ok(None)
    }

    fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
        IgnoredAny::deserialize(MapAccessDeserializer::new(map))?;
        Ok(None)
    }
}

#[derive(Deserialize)]
struct CodexCache {
    models: Option<Vec<JsonObject<CodexCacheModel>>>,
}

#[derive(Deserialize)]
struct CodexCacheModel {
    slug: Option<String>,
    display_name: Option<String>,
    visibility: Option<String>,
    supported_reasoning_levels: Option<Vec<JsonObject<CodexCacheLevel>>>,
}

#[derive(Deserialize)]
struct CodexCacheLevel {
    effort: Option<String>,
}

// Serde's struct deserializer can accept positional arrays. Expose
// values from named properties only, including in nested objects.
struct JsonObject<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for JsonObject<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = JsonObject<T>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(JsonObject)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}

/// pi's agent directory as pi resolves it for this server, or None when
/// there is none.
pub(super) fn pi_agent_dir() -> Option<PathBuf> {
    pi_config_dir(
        crate::worktree::home_dir().as_deref(),
        std::env::var_os("PI_CODING_AGENT_DIR"),
    )
    .ok()
    .flatten()
}

/// The settings files as read, with no agy models and no pi listing.
#[cfg(test)]
fn read_settings(home: Option<&Path>, env: impl Fn(&str) -> Option<OsString>) -> ResponseResult {
    read_settings_with(home, env, AgyAgentSettings { models: Vec::new() }, |_| None)
}

/// `pi_listing` gives the models pi can run with the agent directory it is
/// handed; it is asked only when `enabledModels` is not empty.
fn read_settings_with(
    home: Option<&Path>,
    env: impl Fn(&str) -> Option<OsString>,
    agy: AgyAgentSettings,
    pi_listing: impl FnOnce(&Path) -> Option<Vec<PiModel>>,
) -> ResponseResult {
    let pi_dir = pi_config_dir(home, env("PI_CODING_AGENT_DIR"));
    let claude_dir = claude_config_dir(home, env("CLAUDE_CONFIG_DIR"));
    let codex_dir = codex_config_dir(home, env("CODEX_HOME"));
    let pi = pi_dir.and_then(|dir| {
        let file = read_json::<PiFile>(
            dir.as_ref().map(|dir| dir.join("settings.json")).as_deref(),
            MAX_SETTINGS_BYTES,
        )?;
        Ok((dir, file))
    });
    let (pi, models) = match pi {
        Ok((dir, file)) => {
            let model = match (file.default_provider, file.default_model) {
                (Some(provider), Some(model)) => Some(format!("{provider}/{model}")),
                (_, model) => model,
            };
            let patterns = file.enabled_models.unwrap_or_default();
            let listing = match dir {
                Some(dir) if !patterns.is_empty() => pi_listing(&dir),
                _ => None,
            };
            (
                Ok(AgentDefault {
                    model,
                    effort: file.default_thinking_level,
                    permissions: None,
                }),
                super::pi_models::scope(&patterns, listing.as_deref()),
            )
        }
        Err(reason) => (Err(reason), Vec::new()),
    };
    let claude = read_claude_default(claude_dir.map(|dir| dir.join("settings.json")).as_deref());
    let codex = read_file(
        codex_dir
            .as_ref()
            .map(|dir| dir.join("config.toml"))
            .as_deref(),
        MAX_SETTINGS_BYTES,
    )
    .and_then(|text| {
        toml::from_str::<CodexFile>(&text).map_err(|_| AgentSettingsReason::Unreadable)
    })
    .map(|file| AgentDefault {
        model: file.model,
        effort: file.model_reasoning_effort,
        permissions: match (file.approval_policy, file.sandbox_mode) {
            (None, None) => None,
            (approval, sandbox) => Some(AgentPermissionsDefault {
                approval,
                sandbox,
                mode: None,
            }),
        },
    });
    ResponseResult::ServerAgentSettings {
        pi: PiAgentSettings {
            settings: settings(pi),
            models,
        },
        claude: ClaudeAgentSettings {
            settings: settings(claude),
            models: CLAUDE_MODEL_ALIASES.map(str::to_owned).into(),
        },
        codex: CodexAgentSettings {
            settings: settings(codex),
            models: read_codex_models(codex_dir.as_deref()),
        },
        agy,
    }
}

fn read_claude_default(path: Option<&Path>) -> Result<AgentDefault, AgentSettingsReason> {
    let text = read_file(path, MAX_SETTINGS_BYTES)?;
    let file: ClaudeFile = parse_json(&text)?;
    // Read permissions separately so the model and effort parser can skip
    // values that exceed JSON number or nesting limits during decoding.
    let permissions = parse_json::<ClaudePermissionsFile>(&text)
        .ok()
        .and_then(|file| file.permissions)
        .and_then(|JsonObject(permissions)| permissions.default_mode)
        .map(|mode| AgentPermissionsDefault {
            approval: None,
            sandbox: None,
            mode: Some(mode),
        });
    Ok(AgentDefault {
        model: file.model,
        effort: file.effort_level,
        permissions,
    })
}

fn read_codex_models(dir: Option<&Path>) -> Vec<CodexModel> {
    let path = dir.map(|dir| dir.join("models_cache.json"));
    let Ok(cache) = read_json::<CodexCache>(path.as_deref(), MAX_CODEX_CACHE_BYTES) else {
        return Vec::new();
    };
    cache
        .models
        .unwrap_or_default()
        .into_iter()
        .filter(|JsonObject(model)| model.visibility.as_deref() == Some("list"))
        .filter_map(|JsonObject(model)| {
            let id = model.slug?;
            Some(CodexModel {
                name: model.display_name.unwrap_or_else(|| id.clone()),
                id,
                efforts: model
                    .supported_reasoning_levels
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|JsonObject(level)| level.effort)
                    .collect(),
            })
        })
        .collect()
}

fn pi_config_dir(
    home: Option<&Path>,
    override_dir: Option<OsString>,
) -> Result<Option<PathBuf>, AgentSettingsReason> {
    let Some(path) = config_dir(home, override_dir, ".pi/agent") else {
        return Ok(None);
    };
    // Pi calls normalizePath with its default options: shell-drive syntax on
    // Windows, tilde expansion, then lowercase file:// URLs. No trimming or @ removal.
    let path = crate::platform::normalize_pi_settings_shell_path(&path);
    if let Ok(rest) = path.strip_prefix("~") {
        return Ok(home.map(|home| {
            // Node's path.join normalizes dot segments before filesystem access.
            let mut result = PathBuf::new();
            for component in home.join(rest).components() {
                match component {
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => {
                        result.pop();
                    }
                    _ => result.push(component.as_os_str()),
                }
            }
            result
        }));
    }
    let Some(input) = path.to_str().filter(|input| input.starts_with("file://")) else {
        return Ok(Some(path));
    };
    let url = url::Url::parse(input).map_err(|_| AgentSettingsReason::Unreadable)?;
    let bytes = url.path().as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%' {
            let hex = |offset| {
                bytes
                    .get(offset)
                    .and_then(|byte| char::from(*byte).to_digit(16))
            };
            let high = hex(index + 1).ok_or(AgentSettingsReason::Unreadable)?;
            let low = hex(index + 2).ok_or(AgentSettingsReason::Unreadable)?;
            let byte = (high * 16 + low) as u8;
            // Node's fileURLToPath rejects encoded separators before decoding.
            if byte == b'/' || byte == std::path::MAIN_SEPARATOR as u8 {
                return Err(AgentSettingsReason::Unreadable);
            }
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(byte);
            index += 1;
        }
    }
    let decoded = String::from_utf8(decoded).map_err(|_| AgentSettingsReason::Unreadable)?;
    crate::platform::pi_settings_file_url_path(url.host_str(), decoded)
        .map(Some)
        .ok_or(AgentSettingsReason::Unreadable)
}

fn config_dir(
    home: Option<&Path>,
    override_dir: Option<OsString>,
    fallback: &str,
) -> Option<PathBuf> {
    override_dir
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|home| home.join(fallback)))
}

pub(super) fn claude_config_dir(
    home: Option<&Path>,
    override_dir: Option<OsString>,
) -> Option<PathBuf> {
    config_dir(home, override_dir, ".claude")
}

pub(super) fn codex_config_dir(
    home: Option<&Path>,
    override_dir: Option<OsString>,
) -> Option<PathBuf> {
    config_dir(home, override_dir, ".codex")
}

fn settings(result: Result<AgentDefault, AgentSettingsReason>) -> AgentSettings {
    match result {
        Ok(default) => AgentSettings {
            default: Some(default),
            reason: None,
        },
        Err(reason) => AgentSettings {
            default: None,
            reason: Some(reason),
        },
    }
}

fn read_file(path: Option<&Path>, max_bytes: u64) -> Result<String, AgentSettingsReason> {
    let path = path.ok_or(AgentSettingsReason::NoSettings)?;
    // Reject special files before opening, and bound the actual read too so
    // growth after the metadata check cannot bypass the limit.
    let metadata = std::fs::metadata(path).map_err(read_reason)?;
    if !metadata.is_file() || metadata.len() > max_bytes {
        return Err(AgentSettingsReason::Unreadable);
    }
    let file = std::fs::File::open(path).map_err(read_reason)?;
    if !file.metadata().map_err(read_reason)?.is_file() {
        return Err(AgentSettingsReason::Unreadable);
    }
    let mut text = String::new();
    file.take(max_bytes + 1)
        .read_to_string(&mut text)
        .map_err(read_reason)?;
    if text.len() as u64 > max_bytes {
        return Err(AgentSettingsReason::Unreadable);
    }
    Ok(text)
}

fn read_reason(error: std::io::Error) -> AgentSettingsReason {
    match error.kind() {
        std::io::ErrorKind::NotFound => AgentSettingsReason::NoSettings,
        _ if crate::platform::path_cannot_exist(&error) => AgentSettingsReason::NoSettings,
        _ => AgentSettingsReason::Unreadable,
    }
}

fn read_json<T: serde::de::DeserializeOwned>(
    path: Option<&Path>,
    max_bytes: u64,
) -> Result<T, AgentSettingsReason> {
    let text = read_file(path, max_bytes)?;
    parse_json(&text)
}

fn parse_json<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, AgentSettingsReason> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // Serde structs also accept positional arrays; settings require named keys.
    if !text.trim_start().starts_with('{') {
        return Err(AgentSettingsReason::Unreadable);
    }
    serde_json::from_str(text).map_err(|_| AgentSettingsReason::Unreadable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture {
        home: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let home = std::env::temp_dir().join(format!(
                "agent-settings-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&home).unwrap();
            Self { home }
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.home.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }

        fn read(&self) -> serde_json::Value {
            serde_json::to_value(read_settings(Some(&self.home), |_| None)).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    const CODEX_CONFIG: &str = "model = 'chosen'\nmodel_reasoning_effort = 'high'\n";
    const LISTED_CODEX_CACHE: &str = r#"{"models":[{"slug":"listed","visibility":"list"}]}"#;

    #[test]
    fn agent_settings_lists_only_visible_codex_models_in_cache_order() {
        let fixture = Fixture::new();
        fixture.write(
            ".codex/models_cache.json",
            r#"{
                "identity":{"token":"cache-secret"},
                "models":[
                    {"slug":"second","display_name":"Second","visibility":"list",
                     "default_reasoning_level":"ignored","description":"model-secret",
                     "supported_reasoning_levels":[{"effort":"high","description":"effort-secret"},
                                                  {},{"effort":"low"}]},
                    {"slug":"hidden","visibility":"hide"},
                    {"slug":"no-visibility"},
                    {"visibility":"list","display_name":"No Slug"},
                    {"slug":"first","visibility":"list"}
                ]
            }"#,
        );
        assert_eq!(
            fixture.read()["codex"]["models"],
            serde_json::json!([
                {"id":"second","name":"Second","efforts":["high","low"]},
                {"id":"first","name":"first","efforts":[]}
            ])
        );
    }

    #[test]
    fn agent_settings_keeps_codex_defaults_when_cache_is_unavailable() {
        let fixture = Fixture::new();
        fixture.write(".codex/config.toml", CODEX_CONFIG);
        let cache = ".codex/models_cache.json";
        let expected = serde_json::json!({
            "default":{"model":"chosen","effort":"high","permissions":null},
            "reason":null,
            "models":[]
        });
        for (case, contents) in [
            ("missing", None),
            ("malformed", Some(r#"{"models":["malformed-secret""#)),
            ("missing models", Some(r#"{"identity":{}}"#)),
            ("wrong shape", Some(r#"{"models":{}}"#)),
            (
                "positional model",
                Some(r#"{"models":[["model","name","list",[]]]}"#),
            ),
            (
                "positional level",
                Some(
                    r#"{"models":[{"slug":"model","visibility":"list","supported_reasoning_levels":[["high"]]}]}"#,
                ),
            ),
            (
                "no listed models",
                Some(r#"{"models":[{"slug":"hidden","visibility":"hide"}]}"#),
            ),
        ] {
            if let Some(contents) = contents {
                fixture.write(cache, contents);
            }
            let codex = &fixture.read()["codex"];
            assert_eq!(codex["reason"], expected["reason"], "{case}");
            assert_eq!(codex, &expected, "{case}");
        }
        let cache_path = fixture.home.join(cache);
        std::fs::write(&cache_path, [0xff]).unwrap();
        assert_eq!(fixture.read()["codex"]["models"], expected["models"]);
        std::fs::remove_file(&cache_path).unwrap();
        std::fs::create_dir(&cache_path).unwrap();
        assert_eq!(fixture.read()["codex"]["models"], expected["models"]);
    }

    #[test]
    fn agent_settings_lists_codex_models_when_config_is_unavailable() {
        let fixture = Fixture::new();
        fixture.write(".codex/models_cache.json", LISTED_CODEX_CACHE);
        for (config, reason) in [(None, "no_settings"), (Some("model = ["), "unreadable")] {
            if let Some(config) = config {
                fixture.write(".codex/config.toml", config);
            }
            let result = fixture.read();
            assert_eq!(result["codex"]["default"], serde_json::Value::Null);
            assert_eq!(result["codex"]["reason"], reason);
            assert_eq!(
                result["codex"]["models"],
                serde_json::json!([{"id":"listed","name":"listed","efforts":[]}])
            );
        }
    }

    #[test]
    fn agent_settings_bounds_codex_model_cache_separately() {
        let fixture = Fixture::new();
        fixture.write(".codex/config.toml", CODEX_CONFIG);
        let cache = ".codex/models_cache.json";
        let at_limit = format!(
            "{LISTED_CODEX_CACHE}{}",
            " ".repeat(8 * 1024 * 1024 - LISTED_CODEX_CACHE.len())
        );
        fixture.write(cache, &at_limit);
        let good = fixture.read();
        assert_eq!(
            good["codex"]["models"],
            serde_json::json!([{"id":"listed","name":"listed","efforts":[]}])
        );
        fixture.write(cache, &(at_limit + " "));
        let oversized = fixture.read();
        assert_eq!(oversized["codex"]["models"], serde_json::json!([]));
        assert_eq!(oversized["codex"]["default"], good["codex"]["default"]);
        assert_eq!(oversized["codex"]["reason"], serde_json::Value::Null);
    }

    #[test]
    fn agent_settings_reads_codex_permission_strings_without_losing_other_defaults() {
        use serde_json::{json, Value};

        let fixture = Fixture::new();
        for (fields, permissions) in [
            ("", Value::Null),
            (
                "approval_policy = 'custom-policy'\nsandbox_mode = 'custom-sandbox'\n",
                json!({"approval":"custom-policy","sandbox":"custom-sandbox","mode":null}),
            ),
            (
                "sandbox_mode = 'custom-sandbox'\n[approval_policy.granular]\nrules = true\n",
                json!({"approval":null,"sandbox":"custom-sandbox","mode":null}),
            ),
            (
                "approval_policy = 'custom-policy'\nsandbox_mode = 17\n",
                json!({"approval":"custom-policy","sandbox":null,"mode":null}),
            ),
            (
                "approval_policy = ['ignored']\nsandbox_mode = true\n",
                Value::Null,
            ),
        ] {
            fixture.write(".codex/config.toml", &format!("{CODEX_CONFIG}{fields}"));
            assert_eq!(
                fixture.read()["codex"],
                json!({
                    "default":{"model":"chosen","effort":"high","permissions":permissions},
                    "reason":null,
                    "models":[]
                }),
                "{fields}"
            );
        }
    }

    #[test]
    fn agent_settings_reads_only_claude_permission_mode_and_leaves_pi_permissions_null() {
        use serde_json::{json, Value};

        let fixture = Fixture::new();
        fixture.write(
            ".pi/agent/settings.json",
            r#"{"defaultModel":"chosen","permissions":{"defaultMode":"ignored"}}"#,
        );
        for (settings, permissions) in [
            ("", Value::Null),
            (r#","permissions":{"allow":["ignored"]}"#, Value::Null),
            (
                r#","permissions":{"defaultMode":"custom-mode","allow":["ignored"]}"#,
                json!({"approval":null,"sandbox":null,"mode":"custom-mode"}),
            ),
            (
                r#","permissions":{"defaultMode":{"description":"ignored"}}"#,
                Value::Null,
            ),
            (r#","permissions":{"defaultMode":true}"#, Value::Null),
            (r#","permissions":["ignored"]"#, Value::Null),
        ] {
            fixture.write(
                ".claude/settings.json",
                &format!(r#"{{"model":"chosen","effortLevel":"high"{settings}}}"#),
            );
            let answer = fixture.read();
            assert_eq!(
                answer["pi"]["default"].get("permissions"),
                Some(&Value::Null)
            );
            assert_eq!(answer["claude"]["reason"], Value::Null, "{settings}");
            assert_eq!(
                answer["claude"]["default"],
                json!({"model":"chosen","effort":"high","permissions":permissions}),
                "{settings}"
            );
        }
    }

    #[test]
    fn agent_settings_keeps_claude_defaults_with_out_of_range_or_deep_permission_values() {
        use serde_json::{json, Value};

        let fixture = Fixture::new();
        let deep_value = format!("{}0{}", "[".repeat(256), "]".repeat(256));
        for (case, mode) in [
            ("number out of range", "1e400"),
            ("deeply nested value", deep_value.as_str()),
        ] {
            fixture.write(
                ".claude/settings.json",
                &format!(
                    r#"{{"model":"chosen","effortLevel":"high","permissions":{{"defaultMode":{mode}}}}}"#
                ),
            );
            let answer = fixture.read();
            assert_eq!(answer["claude"]["reason"], Value::Null, "{case}");
            assert_eq!(
                answer["claude"]["default"],
                json!({"model":"chosen","effort":"high","permissions":null}),
                "{case}"
            );
        }
    }

    #[test]
    fn agent_settings_always_lists_claude_aliases() {
        use serde_json::{json, Value};

        let fixture = Fixture::new();
        for (settings, reason) in [
            (None, json!("no_settings")),
            (Some("{}"), Value::Null),
            (Some("{"), json!("unreadable")),
        ] {
            if let Some(settings) = settings {
                fixture.write(".claude/settings.json", settings);
            }
            assert_eq!(fixture.read()["claude"]["reason"], reason);
            assert_eq!(
                fixture.read()["claude"]["models"],
                json!(["fable", "opus", "sonnet", "haiku"])
            );
        }
    }

    #[test]
    fn agent_settings_reads_only_named_user_fields_in_file_order() {
        let fixture = Fixture::new();
        fixture.write(
            ".pi/agent/settings.json",
            r#"{
            "defaultProvider":"provider", "defaultModel":"model", "defaultThinkingLevel":"high",
            "enabledModels":["provider/second", "provider/first", "provider/second"],
            "apiKey":"pi-secret", "env":{"TOKEN":"env-secret"}
        }"#,
        );
        fixture.write(
            ".claude/settings.json",
            r#"{
            "model":"sonnet", "effortLevel":"max", "env":{"API_KEY":"claude-secret"}
        }"#,
        );
        fixture.write(
            ".codex/config.toml",
            "model = 'model'\nmodel_reasoning_effort = 'high'\n[env]\nTOKEN = 'codex-secret'\n",
        );
        assert_eq!(
            fixture.read(),
            serde_json::json!({
                "type":"server_agent_settings",
                "pi":{"default":{"model":"provider/model", "effort":"high", "permissions":null}, "reason":null, "models":["provider/second", "provider/first"]},
                "claude":{"default":{"model":"sonnet", "effort":"max", "permissions":null},
                          "reason":null, "models":["fable", "opus", "sonnet", "haiku"]},
                "codex":{"default":{"model":"model", "effort":"high", "permissions":null}, "reason":null, "models":[]},
                "agy":{"models":[]}
            })
        );
    }

    #[test]
    fn agent_settings_lists_the_models_pi_patterns_name_in_pi_listing() {
        let fixture = Fixture::new();
        fixture.write(
            "pi-config/settings.json",
            r#"{"enabledModels":["zai/glm-5.4", "local/*", "gone/model", "local/default"]}"#,
        );
        let asked = std::cell::RefCell::new(Vec::new());
        let result = serde_json::to_value(read_settings_with(
            Some(&fixture.home),
            |key| (key == "PI_CODING_AGENT_DIR").then(|| "~/pi-config".into()),
            AgyAgentSettings { models: Vec::new() },
            |dir| {
                asked.borrow_mut().push(dir.to_path_buf());
                Some(
                    [
                        ("local", "default"),
                        ("local", "hy4-flash"),
                        ("zai", "glm-5.4"),
                    ]
                    .into_iter()
                    .map(|(provider, id)| PiModel {
                        provider: provider.into(),
                        id: id.into(),
                    })
                    .collect(),
                )
            },
        ))
        .unwrap();
        assert_eq!(
            result["pi"]["models"],
            serde_json::json!(["zai/glm-5.4", "local/default", "local/hy4-flash"])
        );
        assert_eq!(asked.into_inner(), [fixture.home.join("pi-config")]);
    }

    #[test]
    fn agent_settings_asks_for_no_pi_listing_without_patterns() {
        let fixture = Fixture::new();
        let read = |fixture: &Fixture| {
            serde_json::to_value(read_settings_with(
                Some(&fixture.home),
                |_| None,
                AgyAgentSettings { models: Vec::new() },
                |_| panic!("listed pi models with no pattern to expand"),
            ))
            .unwrap()
        };
        assert_eq!(read(&fixture)["pi"]["models"], serde_json::json!([]));
        fixture.write(".pi/agent/settings.json", r#"{"defaultModel":"model"}"#);
        assert_eq!(read(&fixture)["pi"]["models"], serde_json::json!([]));
        fixture.write(".pi/agent/settings.json", r#"{"enabledModels":[]}"#);
        assert_eq!(read(&fixture)["pi"]["models"], serde_json::json!([]));
    }

    #[test]
    fn agent_settings_distinguishes_absent_files_from_absent_fields_and_bad_files() {
        let fixture = Fixture::new();
        let paths = [
            ("pi", ".pi/agent/settings.json", "{}", "{"),
            ("claude", ".claude/settings.json", "{}", "{"),
            ("codex", ".codex/config.toml", "", "model = ["),
        ];
        let missing = fixture.read();
        for (agent, path, empty, malformed) in paths {
            assert_eq!(missing[agent]["default"], serde_json::Value::Null);
            assert_eq!(missing[agent]["reason"], "no_settings");
            fixture.write(path, empty);
            let present = fixture.read();
            assert_eq!(
                present[agent]["default"],
                serde_json::json!({"model":null, "effort":null, "permissions":null})
            );
            assert_eq!(present[agent]["reason"], serde_json::Value::Null);
            fixture.write(path, malformed);
            let bad = fixture.read();
            assert_eq!(bad[agent]["default"], serde_json::Value::Null);
            assert_eq!(bad[agent]["reason"], "unreadable");
            fixture.write(path, empty);
        }
        assert_eq!(missing["pi"]["models"], serde_json::json!([]));
        assert_eq!(fixture.read()["pi"]["models"], serde_json::json!([]));
        fixture.write(".pi/agent/settings.json", r#"{"defaultModel":"model"}"#);
        fixture.write(".claude/settings.json", r#"{"effortLevel":"high"}"#);
        fixture.write(".codex/config.toml", "model = 'model'\n");
        assert_eq!(
            fixture.read(),
            serde_json::json!({
                "type":"server_agent_settings",
                "pi":{"default":{"model":"model", "effort":null, "permissions":null}, "reason":null, "models":[]},
                "claude":{"default":{"model":null, "effort":"high", "permissions":null},
                          "reason":null, "models":["fable", "opus", "sonnet", "haiku"]},
                "codex":{"default":{"model":"model", "effort":null, "permissions":null}, "reason":null, "models":[]},
                "agy":{"models":[]}
            })
        );
        fixture.write(
            ".pi/agent/settings.json",
            r#"{"defaultProvider":"provider", "defaultThinkingLevel":"low"}"#,
        );
        assert_eq!(
            fixture.read()["pi"]["default"],
            serde_json::json!({"model":null, "effort":"low", "permissions":null})
        );
    }

    #[test]
    fn agent_settings_honors_each_agent_config_directory() {
        let fixture = Fixture::new();
        fixture.write("pi-config/settings.json", r#"{"defaultModel":"chosen"}"#);
        fixture.write("claude-config/settings.json", r#"{"model":"chosen"}"#);
        fixture.write("codex-config/config.toml", "model = 'chosen'\n");
        fixture.write("codex-config/models_cache.json", LISTED_CODEX_CACHE);
        // A configured directory must win even when the conventional file exists.
        fixture.write(".pi/agent/settings.json", r#"{"defaultModel":"ignored"}"#);
        fixture.write(".claude/settings.json", r#"{"model":"ignored"}"#);
        fixture.write(".codex/config.toml", "model = 'ignored'\n");
        fixture.write(
            ".codex/models_cache.json",
            r#"{"models":[{"slug":"ignored","visibility":"list"}]}"#,
        );
        let result = serde_json::to_value(read_settings(Some(&fixture.home), |key| match key {
            "PI_CODING_AGENT_DIR" => Some("~/pi-config".into()),
            "CLAUDE_CONFIG_DIR" => Some(fixture.home.join("claude-config").into_os_string()),
            "CODEX_HOME" => Some(fixture.home.join("codex-config").into_os_string()),
            _ => None,
        }))
        .unwrap();
        for agent in ["pi", "claude", "codex"] {
            assert_eq!(result[agent]["default"]["model"], "chosen");
        }
        assert_eq!(
            result["codex"]["models"],
            serde_json::json!([{"id":"listed","name":"listed","efforts":[]}])
        );
        let missing = serde_json::to_value(read_settings(Some(&fixture.home), |_| {
            Some(fixture.home.join("absent-config").into_os_string())
        }))
        .unwrap();
        for agent in ["pi", "claude", "codex"] {
            assert_eq!(missing[agent]["reason"], "no_settings");
        }
        assert_eq!(missing["codex"]["models"], serde_json::json!([]));
        let empty_overrides =
            serde_json::to_value(read_settings(Some(&fixture.home), |_| Some("".into()))).unwrap();
        for agent in ["pi", "claude", "codex"] {
            assert_eq!(empty_overrides[agent]["default"]["model"], "ignored");
        }
        assert_eq!(
            empty_overrides["codex"]["models"],
            serde_json::json!([{"id":"ignored","name":"ignored","efforts":[]}])
        );
    }

    #[test]
    fn agent_settings_reads_pi_file_url_overrides_with_percent_encoding() {
        let fixture = Fixture::new();
        fixture.write(".pi/agent/settings.json", r#"{"defaultModel":"ignored"}"#);
        for directory in ["pi-config", "pi config", "pi%config"] {
            fixture.write(
                &format!("{directory}/settings.json"),
                r#"{"defaultModel":"chosen"}"#,
            );
            let path = fixture
                .home
                .join(directory)
                .to_str()
                .unwrap()
                .replace('\\', "/");
            let path = path.replace('%', "%25").replace(' ', "%20");
            let slash = if path.starts_with('/') { "" } else { "/" };
            for authority in ["", "localhost", "LOCALHOST"] {
                let url = format!("file://{authority}{slash}{path}");
                for url in [url.clone(), format!("{url}?ignored#fragment")] {
                    let result = serde_json::to_value(read_settings(Some(&fixture.home), |key| {
                        (key == "PI_CODING_AGENT_DIR").then(|| url.clone().into())
                    }))
                    .unwrap();
                    assert_eq!(
                        result["pi"],
                        serde_json::json!({
                            "default":{"model":"chosen", "effort":null, "permissions":null}, "reason":null, "models":[]
                        })
                    );
                }
            }
        }
    }

    #[test]
    fn agent_settings_matches_pi_directory_normalization_forms() {
        let fixture = Fixture::new();
        fixture.write("settings.json", r#"{"defaultModel":"chosen"}"#);
        fixture.write("pi-config/settings.json", r#"{"defaultModel":"chosen"}"#);
        let path = fixture.home.to_str().unwrap().replace('\\', "/");
        let slash = if path.starts_with('/') { "" } else { "/" };
        let url = format!("file://{slash}{path}/missing/%2e%2e/pi-config");
        let read = |directory: &str| {
            serde_json::to_value(read_settings(Some(&fixture.home), |key| {
                (key == "PI_CODING_AGENT_DIR").then(|| directory.into())
            }))
            .unwrap()
        };
        let mut directories = vec![
            "~".to_string(),
            "~//pi-config".into(),
            "~/missing/../pi-config".into(),
            url.clone(),
        ];
        if cfg!(windows) {
            let drive = &path[..1];
            let rest = &path[2..];
            for prefix in ["", "mnt/", "cygdrive/", "MNT/", "CYGDRIVE/"] {
                directories.push(format!("/{prefix}{drive}{rest}/pi-config"));
            }
        }
        for directory in directories {
            assert_eq!(read(&directory)["pi"]["default"]["model"], "chosen");
        }
        for directory in [
            url.replacen("file://", "FILE://", 1),
            url.replacen("file://", "file:", 1),
            format!(" {url}"),
            format!("@{url}"),
            "~user/pi-config".into(),
        ] {
            assert_eq!(read(&directory)["pi"]["reason"], "no_settings");
        }
    }

    #[test]
    fn agent_settings_rejects_invalid_pi_file_urls_without_losing_other_agents() {
        let fixture = Fixture::new();
        fixture.write(".claude/settings.json", r#"{"model":"kept"}"#);
        fixture.write(".codex/config.toml", "model = 'kept'\n");
        for directory in [
            "file:///config%2fprivate",
            "file:///config%2Fprivate",
            "file:///config%",
            "file:///config%zz",
            "file:///config%FF",
            "file:///config%C0%AF",
            "file://user:secret@localhost/config",
            "file://localhost:80/config",
        ] {
            let result = serde_json::to_value(read_settings(Some(&fixture.home), |key| {
                (key == "PI_CODING_AGENT_DIR").then(|| directory.into())
            }))
            .unwrap();
            assert_eq!(
                result,
                serde_json::json!({
                    "type":"server_agent_settings",
                    "pi":{"default":null, "reason":"unreadable", "models":[]},
                    "claude":{"default":{"model":"kept", "effort":null, "permissions":null},
                              "reason":null, "models":["fable", "opus", "sonnet", "haiku"]},
                    "codex":{"default":{"model":"kept", "effort":null, "permissions":null}, "reason":null, "models":[]},
                    "agy":{"models":[]}
                })
            );
        }
    }

    #[test]
    fn agent_settings_limits_each_file_without_losing_other_agents() {
        let fixture = Fixture::new();
        let files = [
            (
                "pi",
                ".pi/agent/settings.json",
                r#"{"defaultModel":"model"}"#,
            ),
            ("claude", ".claude/settings.json", r#"{"model":"model"}"#),
            ("codex", ".codex/config.toml", "model = 'model'\n"),
        ];
        for (_, path, content) in files {
            fixture.write(path, content);
        }
        let good = fixture.read();
        for (agent, path, content) in files {
            let at_limit = format!("{content}{}", " ".repeat(1024 * 1024 - content.len()));
            fixture.write(path, &at_limit);
            assert_eq!(fixture.read(), good);
            fixture.write(path, &(at_limit + " "));
            let bad = fixture.read();
            assert_eq!(bad[agent]["reason"], "unreadable");
            assert_eq!(bad[agent]["default"], serde_json::Value::Null);
            assert_eq!(bad["pi"]["models"], serde_json::json!([]));
            for (other, _, _) in files {
                if other != agent {
                    assert_eq!(bad[other], good[other]);
                }
            }
            fixture.write(path, content);
        }
    }

    #[test]
    fn agent_settings_rejects_non_files_invalid_utf8_and_invalid_field_types() {
        let fixture = Fixture::new();
        for (agent, path, invalid) in [
            ("pi", ".pi/agent/settings.json", r#"{"enabledModels":[1]}"#),
            (
                "claude",
                ".claude/settings.json",
                r#"{"model":{"token":"private"}}"#,
            ),
            (
                "codex",
                ".codex/config.toml",
                "model_reasoning_effort = 1\n",
            ),
        ] {
            fixture.write(path, invalid);
            assert_eq!(fixture.read()[agent]["reason"], "unreadable");
            std::fs::write(fixture.home.join(path), [0xff]).unwrap();
            assert_eq!(fixture.read()[agent]["reason"], "unreadable");
            std::fs::remove_file(fixture.home.join(path)).unwrap();
            std::fs::create_dir(fixture.home.join(path)).unwrap();
            assert_eq!(fixture.read()[agent]["reason"], "unreadable");
        }
    }

    #[test]
    fn agent_settings_reads_json_objects_with_a_byte_order_mark_but_never_arrays() {
        let fixture = Fixture::new();
        fixture.write(
            ".pi/agent/settings.json",
            "\u{feff}{\"defaultModel\":\"model\"}",
        );
        assert_eq!(fixture.read()["pi"]["default"]["model"], "model");
        fixture.write(
            ".pi/agent/settings.json",
            r#"["provider","model","high",["model"]]"#,
        );
        fixture.write(".claude/settings.json", r#"["model","high"]"#);
        for agent in ["pi", "claude"] {
            assert_eq!(fixture.read()[agent]["reason"], "unreadable");
        }
    }
}
