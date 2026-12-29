//! A named file's info, read by a helper process and kept per file version.

use std::collections::VecDeque;
use std::fs::File;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use serde::Serialize;

use crate::api::credentials::CredentialContext;
use crate::api::schema::{
    ErrorBody, ErrorResponse, FileInfoErrorBody, PaneFileInfoParams, PaneFileKind,
};
use crate::api::server::error_response_json;
use crate::api::ApiRequestSender;
use crate::file_info::helper::{self, Told};
use crate::file_info::{package::has_manifest, Format, Sent, TreeEncoding};
use crate::platform::named_file::{self, Facts};

use super::entries::is_secret;
use super::{
    encode_reply, lookup, media, Failure, FileLookup, OpenFacts, OpenState, OpenedFile, Revision,
    SharedNamedFiles, Sniffed, Trace,
};

/// Each representation is at most 1 MB and usually a few KB.
const CACHED_INFOS: usize = 8;

/// The infos read last, the oldest first, with the entries they came from.
#[derive(Default)]
pub(super) struct Cache(Mutex<VecDeque<Cached>>);

struct Cached {
    revision: Revision,
    format: &'static str,
    tree: TreeEncoding,
    answer: Arc<Told>,
}

impl Cached {
    fn matches(&self, revision: &Revision, format: &Format, tree: TreeEncoding) -> bool {
        self.revision == *revision && self.format == format.name && self.tree == tree
    }
}

impl Cache {
    fn get(&self, revision: &Revision, format: &Format, tree: TreeEncoding) -> Option<Arc<Told>> {
        let mut infos = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let at = infos
            .iter()
            .position(|entry| entry.matches(revision, format, tree))?;
        let entry = infos.remove(at)?;
        let answer = Arc::clone(&entry.answer);
        infos.push_back(entry);
        Some(answer)
    }

    fn keep(&self, revision: Revision, format: &Format, tree: TreeEncoding, answer: Arc<Told>) {
        let mut infos = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        infos.retain(|kept| !kept.matches(&revision, format, tree));
        if infos.len() == CACHED_INFOS {
            infos.pop_front();
        }
        infos.push_back(Cached {
            revision,
            format: format.name,
            tree,
            answer,
        });
    }
}

#[derive(Serialize)]
struct InfoReply<'a> {
    id: &'a str,
    result: Sent<'a>,
}

pub(in crate::api) fn handle_info(
    id: String,
    params: PaneFileInfoParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
    credential: &CredentialContext,
) -> String {
    let started = Instant::now();
    let state = &shared.access;
    let mut facts = OpenFacts::default();
    let mut diagnostic = None;
    let listed = lookup(api_tx, &params.pane_id, &params.file_id, &mut facts);
    let response = state
        .info(
            &params,
            shared,
            || listed,
            started + helper::TIME_LIMIT,
            &mut facts,
        )
        .and_then(|(told, outcome)| {
            diagnostic = told.diagnostic.clone();
            let info = told
                .info
                .as_ref()
                .map_err(|refusal| Failure::Helper(*refusal))?;
            let reply = InfoReply {
                id: &id,
                result: Sent::PaneFileInfo(info),
            };
            Ok((encode_reply(&reply)?, outcome))
        });
    state.trace_made_copy(&params.pane_id, &params.file_id, credential, &mut facts);
    facts.ms = Some(started.elapsed().as_millis() as u64);
    let outcome = match &response {
        Ok((_, outcome)) => outcome,
        Err(failure) => failure.code(),
    };
    state.trace.get_or_init(Trace::for_server).record(
        "info",
        &params.pane_id,
        &params.file_id,
        outcome,
        credential,
        facts,
    );
    match response {
        Ok((response, _)) => response,
        Err(failure) => {
            if let Some(data) = diagnostic {
                let response = ErrorResponse {
                    id: id.clone(),
                    error: FileInfoErrorBody {
                        error: ErrorBody {
                            code: failure.code().into(),
                            message: failure.message().into(),
                        },
                        data: Some(data),
                    },
                };
                if let Ok(encoded) = serde_json::to_string(&response) {
                    return encoded;
                }
            }
            error_response_json(id, failure.code(), failure.message().into())
        }
    }
}

impl OpenState {
    fn info(
        &self,
        params: &PaneFileInfoParams,
        shared: &SharedNamedFiles,
        lookup: impl FnOnce() -> Result<Option<FileLookup>, Failure>,
        deadline: Instant,
        trace: &mut OpenFacts,
    ) -> Result<(Arc<Told>, &'static str), Failure> {
        let tree = if params.tree_text {
            TreeEncoding::Text
        } else {
            TreeEncoding::Legacy
        };
        // The file-read slot is given back here, before the helper's own wait.
        let (opened, format, policy) = self.with_file(
            shared,
            lookup,
            Some(&params.version),
            trace,
            |path, _, mut opened, trace, _| {
                let policy = shared.current().policy.get().ok_or(Failure::Refused)?;
                let prefix = opened.sniff_prefix()?;
                let kind = media::sniff_accepted(&prefix, path, &opened);
                let format = kind
                    .format(path, &prefix, opened.size)
                    .filter(|format| {
                        has_manifest(format, &mut opened.content, opened.size) != Some(false)
                    })
                    .ok_or(Failure::InfoUnavailable)?;
                trace.kind = Some(match kind {
                    Sniffed::Text => PaneFileKind::Text,
                    Sniffed::Archive(_) => PaneFileKind::Archive,
                    Sniffed::Container(kind, _) => kind,
                    _ => PaneFileKind::Other,
                });
                trace.format = Some(format.name);
                Ok((opened, format, policy))
            },
        )?;
        let answer = match self.infos.get(&opened.revision(), format, tree) {
            Some(told) => Ok((told, "cached")),
            None => {
                let answer = self.read_info(&opened, format, tree, deadline);
                // A write during the read explains any failure of it.
                self.check_version(&opened.disk, &params.version)?;
                answer
            }
        };
        let (told, outcome) = answer?;
        // The helper knows no rules. A kept info is judged by today's as well.
        if told
            .origins
            .iter()
            .any(|entry| is_secret(&policy.policy, entry, false))
        {
            return Err(Failure::InfoUnavailable);
        }
        Ok((told, outcome))
    }

    fn read_info(
        &self,
        opened: &OpenedFile,
        format: &Format,
        tree: TreeEncoding,
        deadline: Instant,
    ) -> Result<(Arc<Told>, &'static str), Failure> {
        // Held until the info is kept, so the next in line finds it.
        let turn = helper::turn(deadline).map_err(Failure::Helper)?;
        let revision = opened.revision();
        if let Some(told) = self.infos.get(&revision, format, tree) {
            return Ok((told, "cached"));
        }
        let input = opened.input()?;
        let told =
            Arc::new(helper::info(&turn, format, input, deadline, tree).map_err(Failure::Helper)?);
        if told.info.is_ok() && descriptor_facts(&opened.disk.file)? == opened.disk.facts {
            self.infos.keep(revision, format, tree, Arc::clone(&told));
        }
        Ok((told, "ok"))
    }
}

fn descriptor_facts(file: &File) -> Result<Facts, Failure> {
    named_file::descriptor_facts(file).map_err(|_| Failure::Refused)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn an_info_kept_twice_takes_one_place() {
        let file = File::open(std::env::current_exe().unwrap()).unwrap();
        let disk = descriptor_facts(&file).unwrap();
        let at = |size: u64| Revision {
            disk: Facts { size, ..disk },
            steps: Vec::new(),
        };
        let info = |title: &str| {
            Arc::new(Told {
                info: Ok(crate::api::schema::FormatInfo {
                    format: "macho".into(),
                    title: title.into(),
                    parts: Vec::new(),
                    pages: Default::default(),
                    media: None,
                }),
                diagnostic: None,
                origins: Vec::new(),
            })
        };
        let tree = TreeEncoding::Legacy;
        let format = crate::file_info::recognize("", &[0xcf, 0xfa, 0xed, 0xfe], 4).unwrap();
        let cache = Cache::default();
        for size in 0..CACHED_INFOS as u64 {
            cache.keep(at(size), format, tree, info("first"));
        }
        cache.keep(at(CACHED_INFOS as u64 - 1), format, tree, info("second"));
        for size in 0..CACHED_INFOS as u64 {
            let kept = cache.get(&at(size), format, tree).unwrap();
            let last = size + 1 == CACHED_INFOS as u64;
            assert_eq!(
                kept.info.as_ref().unwrap().title,
                if last { "second" } else { "first" }
            );
        }
    }
}
