use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordRequestAskParams {
    pub prompt: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordRequestTarget {
    pub request_id: String,
}

/// Catalog shape only. The credential-bearing input is decoded separately
/// at the WebSocket boundary and never populates a public API envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordRequestAnswerParams {
    pub request_id: String,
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
