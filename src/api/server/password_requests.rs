use std::io;

use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer as _};
use serde_json::value::RawValue;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{api_response_outcome, dispatch_to_app_with_timeout};
use super::{
    error_response_json, parse_api_request, write_message_allow_disconnect, ApiRequestSender,
    ApiTransport, LocalStream, Method, Request,
};
use crate::api::credentials::CredentialContext;
use crate::api::schema::{
    present, PasswordAnswerSource, PasswordGraceTarget, PasswordRequestAskInput,
    PasswordRequestRecordParams, PasswordRequestTarget, ResponseResult, SuccessResponse,
};
use crate::password_request::{
    Answer, Password, Record, RecordPageError, Resolution, SecretBytes, Transfer,
};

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
struct AnswerParams<'a> {
    request_id: String,
    #[serde(borrow)]
    password: &'a RawValue,
    #[serde(default, deserialize_with = "present")]
    with: Option<PasswordAnswerSource>,
    #[serde(default)]
    grace: bool,
}

#[derive(Deserialize)]
struct EntryParams<'a> {
    pane_id: String,
    command: String,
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

/// A syntax error later in the object can still leave a readable method.
/// Remember it as the map is read and skip every other value without decoding it.
fn readable_method(text: &str) -> Option<String> {
    struct MethodProbe<'a>(&'a mut Option<String>);

    impl<'de> Visitor<'de> for MethodProbe<'_> {
        type Value = ();

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an API request object")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
            while let Some(key) = map.next_key::<String>()? {
                if key == "method" {
                    if self.0.take().is_some() {
                        return Err(serde::de::Error::duplicate_field("method"));
                    }
                    *self.0 = Some(map.next_value()?);
                } else {
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(())
        }
    }

    if !text.starts_with('{') {
        return None;
    }
    let mut method = None;
    let _ = serde_json::Deserializer::from_str(text).deserialize_map(MethodProbe(&mut method));
    method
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
    if readable_method(text).is_some_and(|method| {
        !method.starts_with("password_request.") && !method.starts_with("password_entry.")
    }) {
        return parse_api_request(transport, text);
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
            let Some(params) = envelope.params::<PasswordRequestAskInput>() else {
                return invalid_params(stream, envelope.id);
            };
            let id = envelope.id;
            drop(line);
            serve_ask(stream, id, params, api_tx)
        }
        "password_request.answer"
        | "password_request.decline"
        | "password_grace.end"
        | "password_entry.type" => unsupported(stream, envelope.id),
        "password_request.mark_read" => mark_read(stream, envelope),
        "password_request.record" => parse_record(stream, envelope),
        method
            if method.starts_with("password_request.") || method.starts_with("password_entry.") =>
        {
            malformed(stream, text)
        }
        _ => parse_api_request(stream, text),
    }
}

fn serve_ask(
    stream: &mut LocalStream,
    id: String,
    params: PasswordRequestAskInput,
    api_tx: &ApiRequestSender,
) -> io::Result<Option<Request>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use crate::password_request::{judge_requester, Ask, Claim};
        use crate::platform::password_request::{read_own_peer_executable, ProcessIdentity};
        use interprocess::TryClone as _;

        let claim = match params.secret {
            Some(secret) => {
                let Some(claim) = Claim::validate(&params.prompt, secret) else {
                    return invalid_params(stream, id);
                };
                Some(claim)
            }
            None => None,
        };

        // These facts can involve blocking process inspection and file reads.
        // Resolve them on this connection before contacting the app.
        let peer = crate::ipc::local_stream_peer_pid(stream).and_then(ProcessIdentity::read);
        let server = crate::api::server_executable::running_identity();
        let judged = if let Some(claim) = claim {
            let verified = peer.and_then(|peer| {
                read_own_peer_executable(peer, server, crate::askpass::helper_path())
                    .map(|path| (peer, path))
            });
            let Some((peer, path)) = verified else {
                return refuse(
                    stream,
                    id,
                    "password_request_caller",
                    "caller is not the server's Herdr executable",
                );
            };
            Some((peer, claim.judgment(peer, &path)))
        } else {
            peer.and_then(|peer| {
                judge_requester(peer, server, &params.prompt).map(|judgment| (peer, judgment))
            })
        };
        let placed = judged.and_then(|(peer, judgment)| {
            let ancestry = crate::platform::password_request_ancestry(judgment.caller.pid)?;
            Some((peer, judgment, ancestry))
        });
        let Some((peer, judgment, ancestry)) = placed else {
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
            judgment,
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
        "password_request.answer"
        | "password_request.decline"
        | "password_grace.end"
        | "password_entry.type" => {
            if let Some(refusal) = credentials.revocation_refusal(&envelope.id) {
                write_message_allow_disconnect(transport, &refusal)?;
                // The verdict is terminal. End this transport before it can
                // send a second revocation notification on its next poll.
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            let Some(by) = credentials.password_request_actor() else {
                return unsupported(transport, envelope.id);
            };
            if envelope.method == "password_entry.type" {
                if !crate::password_request::SUPPORTED {
                    return unsupported(transport, envelope.id);
                }
                let Some(EntryParams {
                    pane_id,
                    command,
                    password,
                }) = envelope.params()
                else {
                    return invalid_params(transport, envelope.id);
                };
                let Some(password) = Password::from_json(password) else {
                    return invalid_params(transport, envelope.id);
                };
                return Ok(Some(Request {
                    id: envelope.id,
                    method: Method::InternalPasswordEntryType {
                        pane_id,
                        command,
                        password: Transfer::new(password),
                    },
                }));
            }
            if envelope.method == "password_grace.end" {
                let Some(target) = envelope.params::<PasswordGraceTarget>() else {
                    return invalid_params(transport, envelope.id);
                };
                return Ok(Some(Request {
                    id: envelope.id,
                    method: Method::InternalPasswordGraceEnd {
                        grace_id: target.grace_id,
                    },
                }));
            }
            let (request_id, answer) = if envelope.method == "password_request.answer" {
                let Some(answer) = envelope.params::<AnswerParams>() else {
                    return invalid_params(transport, envelope.id);
                };
                let Some(password) = Password::from_json(answer.password) else {
                    return invalid_params(transport, envelope.id);
                };
                (
                    answer.request_id,
                    Some(Answer {
                        password,
                        with: answer.with,
                        grace: answer.grace,
                    }),
                )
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
                        answer,
                        by,
                    }),
                },
            }))
        }
        "password_request.mark_read" => mark_read(transport, envelope),
        "password_request.record" => parse_record(transport, envelope),
        method
            if method.starts_with("password_request.") || method.starts_with("password_entry.") =>
        {
            malformed(transport, text)
        }
        _ => parse_api_request(transport, text),
    }
}

fn parse_record<T: ApiTransport>(
    transport: &mut T,
    envelope: Envelope<'_>,
) -> io::Result<Option<Request>> {
    let params = if envelope.params.is_none() {
        PasswordRequestRecordParams::default()
    } else {
        let Some(params) = envelope.params() else {
            return invalid_params(transport, envelope.id);
        };
        params
    };
    Ok(Some(Request {
        id: envelope.id,
        method: Method::PasswordRequestRecord(params),
    }))
}

pub(super) fn read_record(
    id: String,
    params: PasswordRequestRecordParams,
    record: &Record,
) -> String {
    let (entries, next) = match record.page(params) {
        Ok(page) => page,
        Err(RecordPageError::InvalidParams) => {
            return error_response_json(
                id,
                "invalid_params",
                "invalid record limit or cursor".into(),
            );
        }
        Err(RecordPageError::Unavailable) => {
            return error_response_json(
                id,
                "internal_error",
                "could not read password request record".into(),
            );
        }
    };
    serde_json::to_string(&SuccessResponse {
        id: id.clone(),
        result: ResponseResult::PasswordRequestRecord { entries, next },
    })
    .unwrap_or_else(|_| {
        error_response_json(id, "internal_error", "failed to encode response".into())
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn record_response(record: &Record) -> serde_json::Value {
        serde_json::from_str(&read_record(
            "record".into(),
            PasswordRequestRecordParams::default(),
            record,
        ))
        .unwrap()
    }

    #[test]
    fn record_read_returns_an_error_while_the_worker_is_stalled() {
        let (record, release_worker) = Record::stalled_worker_for_test();
        let (done, completion) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _ = done.send(record_response(&record));
            });
            let response = completion.recv_timeout(Duration::from_secs(3));
            release_worker();
            let response =
                response.expect("record read must return while its page is still queued");
            assert_eq!(response["error"]["code"], "internal_error");
        });
    }

    #[test]
    fn record_read_reports_a_disconnected_worker() {
        let (record, release_worker) = Record::stalled_worker_for_test();
        release_worker();
        let response = record_response(&record);
        assert_eq!(response["error"]["code"], "internal_error");
    }
}
