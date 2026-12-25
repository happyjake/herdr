use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex, PoisonError,
};

use serde::Serialize;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::api::credentials::CredentialContext;
use crate::api::schema::PaneFileKind;

const MAX_TRACE_BYTES: u64 = 5 * 1024 * 1024;

pub(super) struct Trace {
    authority: TraceAuthority,
    path: PathBuf,
    max_bytes: u64,
    write_lock: Mutex<()>,
    warned: AtomicBool,
}

enum TraceAuthority {
    Server(std::sync::OnceLock<crate::api::ApiRequestSender>),
    #[cfg(test)]
    Fixture,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Actor<'a> {
    Local {
        local: bool,
    },
    Remote {
        credential_id: &'a str,
        label: Option<&'a str>,
    },
    Peer {
        peer: String,
    },
}

#[derive(Default)]
pub(super) struct OpenFacts {
    pub(super) private: bool,
    pub(super) path: Option<PathBuf>,
    pub(super) size: Option<u64>,
    pub(super) kind: Option<PaneFileKind>,
    pub(super) format: Option<&'static str>,
    pub(super) container: Option<&'static str>,
    pub(super) count: Option<u64>,
    pub(super) ms: Option<u64>,
    /// The id of the archive on disk, when the file is an entry of one. It
    /// decides whether the path is written, as it does for the archive.
    pub(super) archive_id: Option<String>,
    /// The copy of an entry this request made, or failed to make.
    pub(super) made: Option<MadeCopy>,
}

pub(super) struct MadeCopy {
    pub(super) container: &'static str,
    /// The entry's size, as its archive tells it when no copy came of it.
    pub(super) size: Option<u64>,
    pub(super) ms: u64,
    pub(super) outcome: &'static str,
}

#[derive(Serialize)]
struct Line<'a> {
    ts: String,
    event: &'static str,
    outcome: &'static str,
    #[serde(flatten)]
    actor: Actor<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pane_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<PaneFileKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    container: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ms: Option<u64>,
}

impl Trace {
    pub(super) fn for_server() -> Self {
        Self::at(
            &crate::session::data_dir(),
            MAX_TRACE_BYTES,
            TraceAuthority::Server(Default::default()),
        )
    }

    pub(super) fn bind(&self, app: crate::api::ApiRequestSender) {
        match &self.authority {
            TraceAuthority::Server(slot) => {
                let _ = slot.set(app);
            }
            #[cfg(test)]
            TraceAuthority::Fixture => {}
        }
    }

    #[cfg(test)]
    pub(super) fn new(dir: &Path, max_bytes: u64) -> Self {
        Self::at(dir, max_bytes, TraceAuthority::Fixture)
    }

    fn at(dir: &Path, max_bytes: u64, authority: TraceAuthority) -> Self {
        Self {
            authority,
            path: dir.join("named-files.log"),
            max_bytes,
            write_lock: Mutex::new(()),
            warned: AtomicBool::new(false),
        }
    }

    pub(super) fn open(
        &self,
        pane_id: &str,
        file_id: &str,
        outcome: &'static str,
        credential: &CredentialContext,
        facts: OpenFacts,
    ) {
        self.record("open", pane_id, file_id, outcome, credential, facts);
    }

    pub(super) fn record(
        &self,
        event: &'static str,
        pane_id: &str,
        file_id: &str,
        outcome: &'static str,
        credential: &CredentialContext,
        facts: OpenFacts,
    ) {
        if facts.private {
            return;
        }
        let app = match &self.authority {
            TraceAuthority::Server(_) if !crate::api::private_panes::held() => None,
            TraceAuthority::Server(slot) => match slot.get() {
                Some(app) => Some(app),
                None => return,
            },
            #[cfg(test)]
            TraceAuthority::Fixture => None,
        };
        if let Some(app) = app {
            let recordable = std::sync::Arc::new(std::sync::OnceLock::new());
            let request = crate::api::schema::Request {
                id: String::new(),
                method: crate::api::schema::Method::InternalRecordablePane {
                    pane_id: pane_id.to_owned(),
                    recordable: recordable.clone(),
                },
            };
            crate::api::server::dispatch_to_app_with_timeout(
                request,
                app,
                Some(std::time::Duration::from_secs(2)),
            );
            if recordable.get() != Some(&true) {
                return;
            }
        }
        let actor = match credential.credential_id() {
            Some(credential_id) => Actor::Remote {
                credential_id,
                label: credential.audit_label(),
            },
            None => Actor::Local { local: true },
        };
        self.record_line(event, outcome, actor, Some((pane_id, file_id)), facts);
    }

    pub(super) fn unknown_ticket(&self, peer: Option<std::net::SocketAddr>) {
        self.record_line(
            "read",
            "ticket_unknown",
            Actor::Peer {
                peer: peer.map_or_else(|| "unknown".into(), |peer| peer.to_string()),
            },
            None,
            OpenFacts::default(),
        );
    }

    fn record_line(
        &self,
        event: &'static str,
        outcome: &'static str,
        actor: Actor<'_>,
        ids: Option<(&str, &str)>,
        facts: OpenFacts,
    ) {
        let hidden = |file_id: &str| file_id.starts_with("g_") || file_id.starts_with("ff_");
        let hide_path_and_id = ids.is_some_and(|(_, file_id)| hidden(file_id))
            || facts.archive_id.as_deref().is_some_and(hidden);
        let line = Line {
            ts: OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .unwrap_or_default(),
            event,
            outcome,
            actor,
            pane_id: ids.map(|(pane_id, _)| pane_id),
            file_id: ids
                .filter(|_| outcome == "file_unknown" && !hide_path_and_id)
                .map(|(_, file_id)| file_id),
            path: if hide_path_and_id {
                None
            } else {
                facts.path.map(|path| path.to_string_lossy().into_owned())
            },
            size: facts.size,
            kind: facts.kind,
            format: facts.format,
            container: facts.container,
            count: facts.count,
            ms: facts.ms,
        };
        if let Err(error) = self.append(&line) {
            if !self.warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(%error, "could not write named file trace");
            }
        }
    }

    fn append(&self, line: &impl Serialize) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(line)?;
        bytes.push(b'\n');
        let len = bytes.len() as u64;
        if len > self.max_bytes {
            return Err(io::Error::other(
                "named file trace record exceeds size limit",
            ));
        }
        let _lock = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut file = crate::platform::named_file::open_log(&self.path)?;
        if file.metadata()?.len().saturating_add(len) > self.max_bytes {
            drop(file);
            std::fs::rename(&self.path, self.path.with_extension("log.1"))?;
            file = crate::platform::named_file::open_log(&self.path)?;
        }
        let start = file.metadata()?.len();
        if let Err(error) = file.write_all(&bytes) {
            let _ = file.set_len(start);
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_file_trace_asks_for_pane_state_once_a_private_pane_was_held() {
        let dir = std::env::temp_dir().join(format!("unbound-trace-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let trace = Trace {
            path: dir.join("opened"),
            ..Trace::for_server()
        };
        let credential = CredentialContext::local_socket(
            crate::api::SharedCredentialRegistry::open(dir.join("registry.json")),
        );
        trace.open("pane", "file", "ok", &credential, OpenFacts::default());
        let before = std::fs::read(&trace.path).unwrap();
        assert!(!before.is_empty());

        crate::api::private_panes::PrivatePane::new(
            crate::api::private_panes::PrivateRig {
                key: "rig".into(),
                stays: vec![],
            },
            "instance",
        );
        trace.open("pane", "file", "ok", &credential, OpenFacts::default());
        assert_eq!(std::fs::read(&trace.path).unwrap(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn named_file_trace_rotates_complete_lines_and_keeps_one_earlier_file() {
        let dir = std::env::temp_dir().join(format!(
            "named-file-trace-{}-{}",
            std::process::id(),
            OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let trace = Trace::new(&dir, 32);
        for n in 0..5 {
            trace
                .append(&serde_json::json!({"entry": n, "text": "fixture"}))
                .unwrap();
        }
        let current = std::fs::read_to_string(dir.join("named-files.log")).unwrap();
        let previous = std::fs::read_to_string(dir.join("named-files.log.1")).unwrap();
        assert_eq!(current, "{\"entry\":4,\"text\":\"fixture\"}\n");
        assert_eq!(previous, "{\"entry\":3,\"text\":\"fixture\"}\n");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn named_file_trace_keeps_concurrent_records_whole() {
        let dir = std::env::temp_dir().join(format!(
            "named-file-trace-{}-{}",
            std::process::id(),
            OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let trace = Trace::new(&dir, MAX_TRACE_BYTES);
        std::thread::scope(|scope| {
            for worker in 0..8 {
                let trace = &trace;
                scope.spawn(move || {
                    for entry in 0..16 {
                        trace
                            .append(&serde_json::json!({"entry": worker * 16 + entry}))
                            .unwrap();
                    }
                });
            }
        });
        let log = std::fs::read_to_string(dir.join("named-files.log")).unwrap();
        let mut entries: Vec<_> = log
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["entry"]
                    .as_u64()
                    .unwrap()
            })
            .collect();
        entries.sort_unstable();
        assert_eq!(entries, (0..128).collect::<Vec<_>>());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
