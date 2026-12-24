//! A named file's info, read by a helper process and kept per file version.

use std::collections::VecDeque;
use std::fs::File;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use crate::api::credentials::CredentialContext;
use crate::api::schema::{FormatInfo, PaneFileInfoParams, PaneFileKind, ResponseResult};
use crate::api::server::error_response_json;
use crate::api::ApiRequestSender;
use crate::file_info::helper::{self, Told};
use crate::file_info::listing::EntryPath;
use crate::file_info::{package::has_manifest, Format};
use crate::platform::named_file::{self, Facts};

use super::entries::is_secret;
use super::{
    encode_result, lookup, media, Failure, FileLookup, OpenFacts, OpenState, OpenedFile, Revision,
    SharedNamedFiles, Sniffed, Trace,
};

/// An info is at most 1 MB and usually a few KB.
const CACHED_INFOS: usize = 8;

/// The infos read last, the oldest first, each with the entries it came from:
/// the rules that lock an entry can change while its info is kept.
#[derive(Default)]
pub(super) struct Cache(Mutex<VecDeque<(Revision, FormatInfo, Vec<EntryPath>)>>);

impl Cache {
    fn get(&self, revision: &Revision, format: &Format) -> Option<Told> {
        let mut infos = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let at = infos
            .iter()
            .position(|(cached, info, _)| cached == revision && info.format == format.name)?;
        let entry = infos.remove(at)?;
        let told = Told {
            info: Ok(entry.1.clone()),
            origins: entry.2.clone(),
        };
        infos.push_back(entry);
        Some(told)
    }

    fn keep(&self, revision: Revision, info: FormatInfo, origins: Vec<EntryPath>) {
        let mut infos = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // Two requests may have read the same file at once.
        infos.retain(|(cached, kept, _)| *cached != revision || kept.format != info.format);
        if infos.len() == CACHED_INFOS {
            infos.pop_front();
        }
        infos.push_back((revision, info, origins));
    }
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
    let response = state
        .info(
            &params,
            shared,
            || lookup(api_tx, &params.pane_id, &params.file_id),
            started + helper::TIME_LIMIT,
            &mut facts,
        )
        .and_then(|(info, outcome)| {
            Ok((
                encode_result(&id, ResponseResult::PaneFileInfo(info))?,
                outcome,
            ))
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
        Err(failure) => error_response_json(id, failure.code(), failure.message().into()),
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
    ) -> Result<(FormatInfo, &'static str), Failure> {
        // The file-read slot is given back here, before the helper's own wait.
        let (opened, format, policy) =
            self.with_file(shared, lookup, trace, |path, _, mut opened, trace, _| {
                if self.version(opened.disk.facts)? != params.version {
                    return Err(Failure::Changed);
                }
                let policy = shared.current().policy.get().ok_or(Failure::Refused)?;
                let prefix = opened.sniff_prefix()?;
                let kind = media::sniff_level_two(&prefix, path, &opened);
                let format = kind
                    .format(path, &prefix, &opened)
                    .filter(|format| {
                        has_manifest(format, &mut opened.content, opened.size) != Some(false)
                    })
                    .ok_or(Failure::InfoUnavailable)?;
                trace.kind = Some(match kind {
                    Sniffed::Text => PaneFileKind::Text,
                    Sniffed::Archive(_) => PaneFileKind::Archive,
                    _ => PaneFileKind::Other,
                });
                trace.format = Some(format.name);
                Ok((opened, format, policy))
            })?;
        let answer = match self.infos.get(&opened.revision(), format) {
            Some(told) => Ok((told, "cached")),
            None => {
                let answer = self.read_info(&opened, format, deadline);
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
        Ok((told.info.map_err(Failure::Helper)?, outcome))
    }

    fn read_info(
        &self,
        opened: &OpenedFile,
        format: &Format,
        deadline: Instant,
    ) -> Result<(Told, &'static str), Failure> {
        // Held until the info is kept, so the next in line finds it.
        let turn = helper::turn(deadline).map_err(Failure::Helper)?;
        let revision = opened.revision();
        if let Some(told) = self.infos.get(&revision, format) {
            return Ok((told, "cached"));
        }
        let input = opened.input()?;
        let told = helper::info(&turn, format, input, deadline).map_err(Failure::Helper)?;
        if let Ok(info) = &told.info {
            if descriptor_facts(&opened.disk.file)? == opened.disk.facts {
                self.infos
                    .keep(revision, info.clone(), told.origins.clone());
            }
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
        let info = |title: &str| FormatInfo {
            format: "macho".into(),
            title: title.into(),
            parts: Vec::new(),
            pages: Default::default(),
        };
        let format = crate::file_info::recognize("", &[0xcf, 0xfa, 0xed, 0xfe], 4).unwrap();
        let cache = Cache::default();
        for size in 0..CACHED_INFOS as u64 {
            cache.keep(at(size), info("first"), Vec::new());
        }
        cache.keep(at(CACHED_INFOS as u64 - 1), info("second"), Vec::new());
        for size in 0..CACHED_INFOS as u64 {
            let kept = cache
                .get(&at(size), format)
                .map(|told| told.info.unwrap().title);
            let last = size + 1 == CACHED_INFOS as u64;
            assert_eq!(kept.as_deref(), Some(if last { "second" } else { "first" }));
        }
    }
}
