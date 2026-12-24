use std::io;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    api_response_outcome, dispatch_to_app_with_timeout, error_response_json, parse_api_request,
    write_message_allow_disconnect, ApiRequestSender, ApiTransport, LocalStream, Method, Request,
};
use crate::api::credentials::CredentialContext;
use crate::api::schema::{PasswordRequestAskParams, PasswordRequestTarget};
use crate::password_request::{Password, Resolution, SecretBytes, Transfer};

/// Inspect one complete JSON object without decoding or copying its params.
/// This separates password-bearing messages before ordinary request parsing.
#[derive(Deserialize)]
struct Envelope<'a> {
    id: String,
    method: String,
    #[serde(borrow)]
    params: Option<&'a RawValue>,
}

impl Envelope<'_> {
    fn parse(text: &str) -> Option<Envelope<'_>> {
        if !text.starts_with('{') {
            return None;
        }
        serde_json::from_str(text).ok()
    }

    fn params<'a, T: Deserialize<'a>>(&'a self) -> Option<T> {
        let params = self.params?.get();
        if !params.starts_with('{') {
            return None;
        }
        serde_json::from_str(params).ok()
    }
}

#[derive(Deserialize)]
struct Answer<'a> {
    request_id: String,
    #[serde(borrow)]
    password: &'a RawValue,
}

fn refuse<T: ApiTransport>(
    transport: &mut T,
    id: String,
    code: &'static str,
    message: &'static str,
) -> io::Result<Option<Request>> {
    write_message_allow_disconnect(transport, &error_response_json(id, code, message.into()))?;
    Ok(None)
}

fn unsupported<T: ApiTransport>(transport: &mut T, id: String) -> io::Result<Option<Request>> {
    refuse(
        transport,
        id,
        "unsupported_transport",
        "password request requires its designated transport",
    )
}

fn invalid_params<T: ApiTransport>(transport: &mut T, id: String) -> io::Result<Option<Request>> {
    refuse(
        transport,
        id,
        "invalid_params",
        "invalid password request parameters",
    )
}

/// Recover only the correlation ID if the envelope is invalid. A bad method,
/// a duplicate field or a malformed password never appears in a diagnostic.
fn malformed<T: ApiTransport>(transport: &mut T, text: &str) -> io::Result<Option<Request>> {
    #[derive(Deserialize)]
    struct RequestId {
        id: String,
    }
    if text.is_empty() {
        return Ok(None);
    }
    let id = if text.starts_with('{') {
        serde_json::from_str::<RequestId>(text)
            .map(|header| header.id)
            .unwrap_or_default()
    } else {
        String::new()
    };
    refuse(
        transport,
        id,
        "invalid_request",
        "invalid request: invalid envelope",
    )
}

pub(super) fn parse_local_request(
    stream: &mut LocalStream,
    line: SecretBytes,
    api_tx: &ApiRequestSender,
) -> io::Result<Option<Request>> {
    let text = std::str::from_utf8(line.bytes())
        .map_err(io::Error::other)?
        .trim();
    let Some(envelope) = Envelope::parse(text) else {
        return malformed(stream, text);
    };
    match envelope.method.as_str() {
        "password_request.ask" => {
            let Some(params) = envelope.params::<PasswordRequestAskParams>() else {
                return invalid_params(stream, envelope.id);
            };
            let id = envelope.id;
            drop(line);
            serve_ask(stream, id, params, api_tx)
        }
        "password_request.answer" | "password_request.decline" => unsupported(stream, envelope.id),
        "password_request.mark_read" => mark_read(stream, envelope),
        _ => parse_api_request(stream, text),
    }
}

fn serve_ask(
    stream: &mut LocalStream,
    id: String,
    params: PasswordRequestAskParams,
    api_tx: &ApiRequestSender,
) -> io::Result<Option<Request>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use crate::password_request::{Ask, ProcessIdentity};
        use interprocess::TryClone as _;

        let Some((peer, ancestry)) = crate::ipc::local_stream_peer_pid(stream)
            .and_then(ProcessIdentity::read)
            .and_then(|peer| Some((peer, crate::platform::password_request_ancestry(peer.pid)?)))
        else {
            return refuse(
                stream,
                id,
                "password_request_unplaced",
                "caller belongs to no pane",
            );
        };
        crate::ipc::set_local_stream_polling(stream, true)?;
        let ask = Transfer::new(Ask {
            stream: stream.try_clone()?,
            peer,
            ancestry,
            prompt: params.prompt,
        });
        let response = dispatch_to_app_with_timeout(
            Request {
                id,
                method: Method::InternalPasswordRequestAsk { ask },
            },
            api_tx,
            None,
        );
        if api_response_outcome(&response) != "ok" {
            write_message_allow_disconnect(stream, &response)?;
        }
        Ok(None)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (params, api_tx);
        unsupported(stream, id)
    }
}

pub(in crate::api) fn parse_websocket_request<T: ApiTransport>(
    transport: &mut T,
    text: &str,
    credentials: &CredentialContext,
) -> io::Result<Option<Request>> {
    let text = text.trim();
    let Some(envelope) = Envelope::parse(text) else {
        return malformed(transport, text);
    };
    match envelope.method.as_str() {
        "password_request.ask" => unsupported(transport, envelope.id),
        "password_request.answer" | "password_request.decline" => {
            if let Some(refusal) = credentials.revocation_refusal(&envelope.id) {
                write_message_allow_disconnect(transport, &refusal)?;
                // The verdict is terminal. End this transport before it can
                // send a second revocation notification on its next poll.
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            let Some(by) = credentials.password_request_actor() else {
                return unsupported(transport, envelope.id);
            };
            let (request_id, password) = if envelope.method == "password_request.answer" {
                let Some(answer) = envelope.params::<Answer>() else {
                    return invalid_params(transport, envelope.id);
                };
                let Some(password) = Password::from_json(answer.password) else {
                    return invalid_params(transport, envelope.id);
                };
                (answer.request_id, Some(password))
            } else {
                let Some(target) = envelope.params::<PasswordRequestTarget>() else {
                    return invalid_params(transport, envelope.id);
                };
                (target.request_id, None)
            };
            Ok(Some(Request {
                id: envelope.id,
                method: Method::InternalPasswordRequestResolve {
                    resolution: Transfer::new(Resolution {
                        request_id,
                        password,
                        by,
                    }),
                },
            }))
        }
        "password_request.mark_read" => mark_read(transport, envelope),
        _ => parse_api_request(transport, text),
    }
}

fn mark_read<T: ApiTransport>(
    transport: &mut T,
    envelope: Envelope<'_>,
) -> io::Result<Option<Request>> {
    let Some(params) = envelope.params::<PasswordRequestTarget>() else {
        return invalid_params(transport, envelope.id);
    };
    Ok(Some(Request {
        id: envelope.id,
        method: Method::PasswordRequestMarkRead(params),
    }))
}
