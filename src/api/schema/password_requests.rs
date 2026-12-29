use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(bound(deserialize = "S: Deserialize<'de>"))]
#[schemars(rename = "PasswordRequestAskParams")]
pub struct PasswordRequestAskParams<S = PasswordRequestSecretParams> {
    pub prompt: String,
    /// Checked requests made by the local Herdr executable.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "S")]
    pub secret: Option<S>,
}

// A missing field is optional. A present field must have its declared type.
pub(crate) fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

pub type PasswordRequestAskInput = PasswordRequestAskParams<PasswordRequestSecretInput>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum PasswordRequestSecretInput {
    SignIn(PasswordRequestSignInClaim),
    #[serde(deserialize_with = "password_claim_without_sign_in")]
    Password(PasswordRequestSecretParams),
}

fn password_claim_without_sign_in<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<PasswordRequestSecretParams, D::Error> {
    use serde_ignored::Path;

    // A failed sign-in claim must not fall through to a password claim.
    let mut has_sign_in = false;
    let claim = serde_ignored::deserialize(deserializer, |path| {
        if let Path::Map {
            parent: Path::Root,
            key,
        } = path
        {
            has_sign_in |= key == "sign_in";
        }
    })?;
    if has_sign_in {
        return Err(serde::de::Error::custom("sign_in requires a sign-in claim"));
    }
    Ok(claim)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub enum SignInKind {
    #[serde(rename = "sign-in")]
    SignIn,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PasswordRequestSignInClaim {
    pub kind: SignInKind,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "String", length(min = 1, max = 200))]
    pub purpose: Option<String>,
    pub sign_in: PasswordRequestSignInParams,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PasswordRequestSignInParams {
    /// Resolved absolute path of the executable, at most 4,096 UTF-8 bytes without parent components.
    pub path: String,
    /// Complete UTF-8 arguments, including the program name.
    #[schemars(length(min = 1))]
    pub argv: Vec<String>,
    /// Absolute working directory, at most 4,096 UTF-8 bytes without parent components.
    pub cwd: String,
    /// Absolute HTTPS URL without user information.
    #[schemars(regex(pattern = "^https://"), length(max = 2000))]
    pub link: String,
    /// Plain program output, up to 20 lines joined by LF, without other controls.
    #[schemars(length(max = 2000))]
    pub words: String,
    /// The tool expects one code on standard input.
    pub code_back: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SecretKind {
    Key,
    Password,
    Code,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(extend(
    "oneOf" = serde_json::json!([{"required": ["run"]}, {"required": ["save"]}]),
    "not" = serde_json::json!({"required": ["sign_in"]})
))]
pub struct PasswordRequestSecretParams {
    pub kind: SecretKind,
    #[schemars(regex(pattern = r"^[A-Za-z_][A-Za-z0-9_]{0,63}$"))]
    pub name: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "String", length(min = 1, max = 200))]
    pub purpose: Option<String>,
    /// One-based index. Include both step fields only on multi-value runs.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "u8", range(min = 1, max = 5))]
    pub step: Option<u8>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "u8", range(min = 2, max = 5))]
    pub steps: Option<u8>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "PasswordRequestRunParams")]
    pub run: Option<PasswordRequestRunParams>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "PasswordRequestSaveParams")]
    pub save: Option<PasswordRequestSaveParams>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordRequestRunParams {
    /// Resolved absolute path of the executable, at most 4,096 UTF-8 bytes without parent components.
    pub path: String,
    /// Complete UTF-8 arguments, including the program name.
    #[schemars(length(min = 1))]
    pub argv: Vec<String>,
    /// Absolute working directory, at most 4,096 UTF-8 bytes without parent components.
    pub cwd: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordRequestSaveParams {
    /// Resolved absolute path of the settings file, at most 4,096 UTF-8 bytes without parent components.
    pub file: String,
    /// Absolute project directory containing the file, at most 4,096 UTF-8 bytes without parent components.
    pub project: String,
    pub replaces: bool,
    pub creates: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordRequestTarget {
    pub request_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordGraceTarget {
    pub grace_id: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PasswordAnswerSource {
    #[default]
    Typed,
    Kept,
}

impl<'de> Deserialize<'de> for PasswordAnswerSource {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SourceVisitor;

        impl serde::de::Visitor<'_> for SourceVisitor {
            type Value = PasswordAnswerSource;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(r#"the string "typed" or "kept""#)
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "typed" => Ok(PasswordAnswerSource::Typed),
                    "kept" => Ok(PasswordAnswerSource::Kept),
                    _ => Err(E::custom("invalid password answer source")),
                }
            }
        }

        deserializer.deserialize_str(SourceVisitor)
    }
}

/// Catalog shape only. The credential-bearing input is decoded separately
/// at the WebSocket boundary and never populates a public API envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordRequestAnswerParams {
    pub request_id: String,
    #[serde(skip_serializing, deserialize_with = "discard_value")]
    #[schemars(with = "String")]
    password: (),
    #[serde(default)]
    pub with: PasswordAnswerSource,
    #[serde(default)]
    pub grace: bool,
}

/// Catalog shape only. The connection parses the password into wiping storage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordEntryTypeParams {
    pub pane_id: String,
    /// The `far_shell.command` the caller showed. Another one is refused.
    pub command: String,
    #[serde(skip_serializing, deserialize_with = "discard_value")]
    #[schemars(with = "String")]
    password: (),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordRequestRecordParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 200))]
    pub limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
}

pub(super) fn discard_value<'de, D: serde::Deserializer<'de>>(input: D) -> Result<(), D::Error> {
    serde::de::IgnoredAny::deserialize(input).map(|_| ())
}
