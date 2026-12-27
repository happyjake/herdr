use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use base64::{engine::general_purpose::STANDARD, Engine as _};

use super::super::prompt_pictures::{fingerprint, Found, Source, MAX_SIZE};
use super::{
    copies::EntryCopy, media, named_file, Body, Content, Facts, Failure, OnDisk, OpenState,
    Revision, Sniffed, SNIFF_BYTES,
};

// A busy filesystem or image codec must not keep a request waiting.
// The worker keeps its ordinary reader slot and copy charge until it exits.
pub(super) fn open_before(
    deadline: Instant,
    id: &str,
    params: &super::PaneFileOpenParams,
    shared: &super::SharedNamedFiles,
    lookup: Result<Option<super::FileLookup>, Failure>,
    trace: &mut super::OpenFacts,
) -> Result<String, Failure> {
    let found = lookup?.ok_or(Failure::Unknown)?;
    let super::super::FileScope::PromptPicture(picture) = &found.scope else {
        return Err(Failure::Unknown);
    };
    // A preview and its original have separate entries in the same pool.
    let mut facts = picture.facts;
    facts.changed_ns = i128::from_le_bytes(fingerprint(
        format!(
            "preview:{}:{}",
            picture.picture.id,
            params.width_px.unwrap_or(1024)
        )
        .as_bytes(),
    ));
    let key = Revision {
        disk: facts,
        steps: Vec::new(),
    };
    let (send, receive) = std::sync::mpsc::sync_channel(0);
    let shared = shared.clone();
    let params = params.clone();
    let id = id.to_owned();
    crate::thread_spawn::spawn_named("herdr-prompt-picture-open", move || {
        let state = &shared.access;
        let mut facts = super::OpenFacts::default();
        let lookup = || {
            Ok(found
                .pane
                .upgrade()
                .and_then(|pane| pane.lookup_for_open(&params.file_id)))
        };
        if let Some(copy) = state.copies.held(&key) {
            let reply = state
                .admit_file(
                    &shared,
                    lookup,
                    || state.admit(),
                    Content::Read(None),
                    &mut facts,
                )
                .and_then(|_file| {
                    let cached: super::SuccessResponse =
                        serde_json::from_slice(copy.as_ref()).map_err(|_| Failure::Refused)?;
                    super::encode_result(&id, cached.result)
                });
            let _ = send.send((
                reply,
                facts.size,
                Some(crate::api::schema::PaneFileKind::Image),
            ));
            return;
        }
        #[cfg(test)]
        state
            .picture_renders
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        let reply = state.open(&id, &params, &shared, lookup, &mut facts);
        // A rendezvous sends a timely response directly. Only a successful
        // response whose caller timed out needs room for a later request.
        if let Err(std::sync::mpsc::SendError((Ok(reply), _, _))) =
            send.send((reply, facts.size, facts.kind))
        {
            let _ = state.copies.get(&key, Instant::now(), || {
                let room = state.copies.room(Instant::now())(reply.capacity() as u64)
                    .ok_or(Failure::Busy)?;
                Ok(EntryCopy::new(reply.into_bytes(), room))
            });
        }
    })
    .map_err(|_| Failure::Busy)?;
    let (reply, size, kind) = receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| Failure::Busy)?;
    trace.size = size;
    trace.kind = kind;
    reply
}

pub(super) fn check_source(found: &Found, facts: Facts) -> Result<(), Failure> {
    match &found.picture.source {
        Source::Inline { offset, len, .. } => {
            if facts.identity != found.facts.identity
                || facts.size < offset.saturating_add(u64::from(*len))
            {
                return Err(Failure::Gone);
            }
        }
        Source::Upload(upload) => {
            if facts.size > MAX_SIZE {
                return Err(Failure::TooLarge);
            }
            if facts != upload.facts {
                return Err(Failure::Gone);
            }
        }
    }
    Ok(())
}

impl OpenState {
    pub(super) fn admit_picture(
        &self,
        found: &Arc<Found>,
        content: Content<'_>,
    ) -> Result<OnDisk, Failure> {
        if found.facts.size > MAX_SIZE.min(self.max_bytes) {
            return Err(Failure::TooLarge);
        }
        let path = match &found.picture.source {
            Source::Inline { .. } => found.path.as_path(),
            Source::Upload(upload) => {
                let record = named_file::inspect(&found.path).map_err(|_| Failure::Gone)?;
                if record.identity != found.facts.identity {
                    return Err(Failure::Gone);
                }
                &upload.path
            }
        };
        let file = named_file::open_read(path).map_err(|_| Failure::Gone)?;
        check_source(
            found,
            named_file::descriptor_facts(&file).map_err(|_| Failure::Gone)?,
        )?;
        if let Content::Read(Some(version)) = content {
            if version != self.version(found.facts)? {
                return Err(Failure::Changed);
            }
        }
        Ok(OnDisk {
            path: PathBuf::new(),
            file: Arc::new(file),
            facts: found.facts,
            picture: Some(found.clone()),
        })
    }

    pub(super) fn read_picture(
        &self,
        disk: &OnDisk,
        found: &Found,
        content: Content<'_>,
    ) -> Result<(PathBuf, EntryCopy), Failure> {
        let picture = &found.picture;
        let make = || self.decode_picture(disk, found);
        let copy = if matches!(content, Content::Read(Some(_))) {
            // Each range and ticket has just gone through admit_picture. The
            // synthetic revision survives appends to the same source record.
            self.copies
                .get(
                    &Revision {
                        disk: found.facts,
                        steps: Vec::new(),
                    },
                    Instant::now(),
                    make,
                )
                .map_err(|e| match e {
                    Failure::Helper(super::helper::Refusal::Busy) => Failure::Busy,
                    other => other,
                })?
        } else {
            make()?
        };
        let bytes = copy.as_ref();
        let size = bytes.len();
        let prefix = &bytes[..bytes.len().min(SNIFF_BYTES)];
        let Sniffed::Image(format) =
            media::sniff_source(prefix, Path::new(""), size as u64, |_, _| None)
        else {
            return Err(Failure::Refused);
        };
        let extension = match format.media_type() {
            "image/jpeg" => "jpg",
            "image/png" => "png",
            "image/gif" => "gif",
            "image/webp" => "webp",
            "image/avif" => "avif",
            _ => return Err(Failure::Refused),
        };
        let name = match picture.number {
            Some(n) => format!("Image #{n}.{extension}"),
            None => format!("Image {}.{extension}", found.group.index + 1),
        };
        Ok((name.into(), copy))
    }

    fn decode_picture(&self, disk: &OnDisk, found: &Found) -> Result<EntryCopy, Failure> {
        let picture = &found.picture;
        let room = self.copies.room(Instant::now())(found.facts.size).ok_or(Failure::Busy)?;
        let body = Body::File(disk.file.clone());
        let mut bytes = vec![0; picture.size as usize];
        match &picture.source {
            Source::Inline {
                offset,
                len,
                digest,
            } => {
                let mut encoded = vec![0; *len as usize];
                body.read_exact_at(&mut encoded, *offset)
                    .map_err(|_| Failure::Gone)?;
                if fingerprint(&encoded) != *digest {
                    return Err(Failure::Refused);
                }
                if STANDARD
                    .decode_slice(encoded, &mut bytes)
                    .map_err(|_| Failure::Refused)?
                    != bytes.len()
                {
                    return Err(Failure::Refused);
                }
            }
            Source::Upload(_) => {
                body.read_exact_at(&mut bytes, 0)
                    .map_err(|_| Failure::Gone)?;
                check_source(
                    found,
                    named_file::descriptor_facts(&disk.file).map_err(|_| Failure::Gone)?,
                )?;
            }
        }
        Ok(EntryCopy::new(bytes, room))
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{
        prompt_pictures::measure::{at_end, LARGE},
        FileScope, ListedFile, PaneFiles,
    };
    use super::super::{
        content::READS, FileLookup, OpenFacts, PaneFileOpenParams, SharedNamedFiles,
    };
    use super::*;
    use crate::prompt_trail::tests::FixtureHome;

    fn fixture(
        home: &FixtureHome,
        large: bool,
    ) -> (SharedNamedFiles, Arc<PaneFiles>, Found, u64, usize) {
        let shared = SharedNamedFiles::default();
        shared.current().policy.publish(super::super::Policy::new(
            Some(home.path().to_owned()),
            [],
            &[],
            &[],
            [],
        ));
        let pane = Arc::default();
        let (found, offset, len) =
            super::super::super::prompt_pictures::measure::published_picture(home, &pane, large);
        (shared, pane, found, offset, len)
    }

    #[test]
    fn range_reads_share_one_verified_picture_copy() {
        let home = FixtureHome::new();
        let (shared, pane, found, offset, len) = fixture(&home, false);
        let state = &shared.access;
        let version = state.version(found.facts).unwrap();
        let read = |at| {
            state.with_file(
                &shared,
                || Ok(pane.lookup_for_open(&found.picture.id)),
                Some(&version),
                &mut OpenFacts::default(),
                |_, _, opened, _, _| {
                    let mut bytes = [0; 4];
                    opened.content.read_exact_at(&mut bytes, at).unwrap();
                    Ok(bytes)
                },
            )
        };
        READS.take();
        assert_eq!(read(0).unwrap(), *b"\x89PNG");
        assert_eq!(read(12).unwrap(), *b"IHDR");
        let slices: Vec<_> = READS
            .take()
            .into_iter()
            .filter(|(at, _)| *at == offset)
            .collect();
        assert_eq!(slices, [(offset, len)]);
        std::fs::remove_file(found.path.as_path()).unwrap();
        assert_eq!(read(0), Err(Failure::Gone));
        pane.update_written_session(None);
        assert_eq!(read(0), Err(Failure::Unknown));
    }

    fn late_open(large: bool, first_ms: u64) {
        use std::sync::atomic::Ordering::Acquire;
        use std::time::Duration;
        let home = FixtureHome::new();
        let (shared, pane, found, _, _) = fixture(&home, large);
        let params = PaneFileOpenParams {
            pane_id: "p".into(),
            file_id: found.picture.id.to_string(),
            preview: Some(2),
            place: None,
            width_px: Some(1024),
            accept: vec![],
        };
        let run = |id: &str, limit: Duration| {
            let start = Instant::now();
            let result = open_before(
                start + limit,
                id,
                &params,
                &shared,
                Ok(pane.lookup_for_open(&params.file_id)),
                &mut OpenFacts::default(),
            );
            (result, start.elapsed())
        };
        let limit = Duration::from_millis(240);
        let (first, elapsed) = run("first", Duration::from_millis(first_ms));
        if first_ms < 240 || first.is_err() {
            assert_eq!(first, Err(Failure::Busy));
        }
        let wait = Instant::now();
        // Wait until the worker has returned its handle to the shared state.
        while Arc::strong_count(&shared.access) > 1 {
            assert!(wait.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(2));
        }
        let until_retry = wait.elapsed();
        let (retry, retried) = run("retry", limit);
        if large {
            eprintln!("prompt_picture_large_open: 5120x2880 PNG {} bytes at end of {LARGE} bytes, deadline {first_ms}ms, first {elapsed:?} ({}), waited {until_retry:?}, retry {retried:?} ({})",found.facts.size,first.as_ref().err().map_or("ok",|e|e.code()),retry.as_ref().err().map_or("ok",|e|e.code()));
        }
        let reply: serde_json::Value = serde_json::from_str(&retry.unwrap()).unwrap();
        assert_eq!(reply["id"], "retry");
        assert_eq!(reply["result"]["file"]["kind"], "image");
        if first.is_err() {
            assert_eq!(shared.access.picture_renders.load(Acquire), 1);
        }
        std::fs::remove_file(found.path.as_path()).unwrap();
        assert_eq!(run("gone", limit).0, Err(Failure::Gone));
        pane.update_written_session(None);
        assert_eq!(run("expired", limit).0, Err(Failure::Unknown));
    }

    #[test]
    fn a_late_picture_is_ready_on_retry() {
        late_open(false, 0)
    }

    #[test]
    #[ignore = "measures a noisy large image in a large record"]
    fn prompt_picture_large_open_cost() {
        late_open(true, 240);
        late_open(true, 1);
    }

    fn open_at_end(size: u64) -> std::time::Duration {
        let home = FixtureHome::new();
        let (found, offset, len) = at_end(&home, size);
        let shared = SharedNamedFiles::default();
        shared.current().policy.publish(super::super::Policy::new(
            Some(home.path().to_owned()),
            [],
            &[],
            &[],
            [],
        ));
        let pane = Arc::new(PaneFiles::default());
        let params = PaneFileOpenParams {
            pane_id: "p".into(),
            file_id: found.picture.id.to_string(),
            preview: Some(2),
            place: None,
            width_px: Some(320),
            accept: vec![],
        };
        let lookup = FileLookup {
            pane: Arc::downgrade(&pane),
            file: ListedFile {
                spelling: PathBuf::new(),
                canonical: PathBuf::new(),
            },
            scope: FileScope::PromptPicture(Arc::new(found)),
            entry: None,
            context: None,
        };
        READS.take();
        let start = Instant::now();
        let reply = shared
            .access
            .open(
                "open",
                &params,
                &shared,
                || Ok(Some(lookup)),
                &mut OpenFacts::default(),
            )
            .unwrap();
        let took = start.elapsed();
        let reads = READS.take();
        // The preview's own prefix reads are at zero in the decoded copy.
        assert_eq!(
            reads
                .into_iter()
                .filter(|(at, _)| *at != 0)
                .collect::<Vec<_>>(),
            [(offset, len)]
        );
        assert!(reply.contains("\"data_b64\""), "{reply}");
        took
    }

    #[test]
    fn prompt_picture_open_reads_one_slice() {
        open_at_end(8192);
    }

    #[test]
    #[ignore = "measures opening the final picture of a large synthetic record"]
    fn prompt_picture_open_cost() {
        let took = open_at_end(LARGE);
        eprintln!("prompt_picture_open_cost: {LARGE} bytes, one positioned read, {took:?}");
    }
}
