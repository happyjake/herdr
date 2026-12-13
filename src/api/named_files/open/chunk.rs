use base64::{engine::general_purpose::STANDARD, Engine as _};

use crate::api::credentials::CredentialContext;
use crate::api::schema::{PaneFileChunkParams, ResponseResult};
use crate::api::server::error_response_json;
use crate::api::ApiRequestSender;
use crate::platform::named_file;

use super::{
    encode_result, lookup, Failure, OpenFacts, OpenState, OpenedFile, SharedNamedFiles, Trace,
    CHUNK_BYTES,
};

pub(in crate::api) fn handle_chunk(
    id: String,
    params: PaneFileChunkParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
    credential: &CredentialContext,
) -> String {
    let state = &shared.access;
    let mut facts = OpenFacts::default();
    let response = state.with_file(
        shared,
        || lookup(api_tx, &params.pane_id, &params.file_id),
        &mut facts,
        |_, _, opened, _, _| state.chunk(&id, &params, opened),
    );
    if params.offset == 0 || response.is_err() {
        let outcome = response
            .as_ref()
            .err()
            .map_or("ok", |failure| failure.code());
        state.trace.get_or_init(Trace::for_server).record(
            "export",
            &params.pane_id,
            &params.file_id,
            outcome,
            credential,
            facts,
        );
    }
    match response {
        Ok(response) => response,
        Err(failure) => error_response_json(id, failure.code(), failure.message().into()),
    }
}

impl OpenState {
    fn chunk(
        &self,
        id: &str,
        params: &PaneFileChunkParams,
        opened: OpenedFile,
    ) -> Result<String, Failure> {
        if self.version(opened.facts)? != params.version {
            return Err(Failure::Changed);
        }
        let size = opened.facts.size;
        if size > self.max_bytes {
            return Err(Failure::TooLarge);
        }
        let offset = params.offset;
        if offset > size || offset != size && !offset.is_multiple_of(CHUNK_BYTES as u64) {
            return Err(Failure::BadOffset);
        }
        let mut bytes = vec![0; (size - offset).min(CHUNK_BYTES as u64) as usize];
        let read = if bytes.is_empty() {
            Ok(())
        } else {
            named_file::read_exact_at(&opened.file, &mut bytes, offset)
        };
        // Catch writes racing this positioned read as well as writes between
        // requests. Only report a read failure after checking for a change.
        let after = named_file::descriptor_facts(&opened.file).map_err(|_| Failure::Refused)?;
        if self.version(after)? != params.version {
            return Err(Failure::Changed);
        }
        read.map_err(|_| Failure::Refused)?;
        encode_result(
            id,
            ResponseResult::PaneFileChunk {
                offset,
                eof: offset + bytes.len() as u64 == size,
                bytes_b64: STANDARD.encode(bytes),
            },
        )
    }
}
