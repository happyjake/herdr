use crate::api::schema::{ErrorBody, ErrorResponse, ResponseResult, SuccessResponse};

pub(crate) fn encode_success(id: String, result: ResponseResult) -> String {
    serde_json::to_string(&SuccessResponse { id, result }).unwrap()
}

pub(crate) fn encode_error(id: String, code: &str, message: impl Into<String>) -> String {
    encode_error_body(
        id,
        ErrorBody {
            code: code.into(),
            message: message.into(),
        },
    )
}

pub(crate) fn encode_command_error(id: String, code: &str, error: std::io::Error) -> String {
    if error
        .get_ref()
        .is_some_and(|e| e.is::<crate::api::private_panes::PrivatePaneOperation>())
    {
        super::private_panes::refused(id)
    } else {
        encode_error(id, code, error.to_string())
    }
}

pub(super) fn encode_error_body(id: String, error: ErrorBody) -> String {
    serde_json::to_string(&ErrorResponse { id, error }).unwrap()
}
