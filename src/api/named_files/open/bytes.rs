//! Bounded reads at any offset of a file of any size.

use base64::{engine::general_purpose::STANDARD, Engine as _};

use crate::api::credentials::CredentialContext;
use crate::api::schema::{PaneFileBytesParams, ResponseResult};
use crate::api::ApiRequestSender;

use super::{
    encode_result, lookup, Failure, OpenFacts, OpenState, OpenedFile, SharedNamedFiles, Trace,
};

/// The most bytes one request returns, as the capability declares it.
pub(in crate::api::named_files) const READ_BYTES: u64 = 64 * 1024;

pub(in crate::api) fn handle_bytes(
    id: String,
    params: PaneFileBytesParams,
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
        |_, _, opened, _, _| state.bytes(&id, &params, &opened),
    );
    state.trace_made_copy(&params.pane_id, &params.file_id, credential, &mut facts);
    match response {
        Ok(response) => response,
        Err(failure) => {
            state.trace.get_or_init(Trace::for_server).open(
                &params.pane_id,
                &params.file_id,
                failure.code(),
                credential,
                facts,
            );
            failure.response(id)
        }
    }
}

impl OpenState {
    fn bytes(
        &self,
        id: &str,
        params: &PaneFileBytesParams,
        opened: &OpenedFile,
    ) -> Result<String, Failure> {
        if self.version(opened.disk.facts)? != params.version {
            return Err(Failure::Changed);
        }
        let length = params.length.unwrap_or(READ_BYTES).min(READ_BYTES);
        let range = read_range(opened, params.offset, length);
        // Report a write racing this read as a change, not as a failed read.
        self.check_version(&opened.disk, &params.version)?;
        let Range { size, bytes } = range?;
        encode_result(
            id,
            ResponseResult::PaneFileBytes {
                offset: params.offset,
                size,
                bytes_b64: STANDARD.encode(bytes),
            },
        )
    }
}

struct Range {
    /// The size of the whole content the range was cut from.
    size: u64,
    bytes: Vec<u8>,
}

/// The one place that knows where the bytes come from. A range past the end
/// is empty, and one that crosses it is short.
fn read_range(opened: &OpenedFile, offset: u64, length: u64) -> Result<Range, Failure> {
    let size = opened.size;
    let mut bytes = vec![0; size.saturating_sub(offset).min(length) as usize];
    if !bytes.is_empty() {
        opened
            .content
            .read_exact_at(&mut bytes, offset)
            .map_err(|_| Failure::Refused)?;
    }
    Ok(Range { size, bytes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::named_files::{FileLookup, FileScope, ListedFile};
    use crate::api::schema::Method;
    use crate::platform::named_file;

    #[test]
    fn named_file_bytes_take_a_file_read_slot() {
        let (dir, path) = super::super::tests::fixture();
        let shared = SharedNamedFiles::default();
        let state = &shared.access;
        assert!(state.trace.set(Trace::new(&dir, 64 * 1024)).is_ok());
        shared.start_policy_worker();
        shared.wait_for_reloaded_policy();
        let registry = crate::api::SharedCredentialRegistry::open(dir.join("credentials.json"));
        let credential = CredentialContext::local_socket(registry);
        let version = state.version(named_file::inspect(&path).unwrap()).unwrap();
        let read = || {
            let (api_tx, mut app) = tokio::sync::mpsc::unbounded_channel();
            let params = PaneFileBytesParams {
                pane_id: "pane".into(),
                file_id: "f_listed".into(),
                version: version.clone(),
                offset: 3,
                length: None,
            };
            let raw = std::thread::scope(|scope| {
                let (shared, credential) = (&shared, &credential);
                let reading = scope
                    .spawn(move || handle_bytes("".into(), params, &api_tx, shared, credential));
                let received = app.blocking_recv().unwrap();
                let Method::InternalNamedFile { found, .. } = received.request.method else {
                    panic!("expected a file lookup");
                };
                let listed = FileLookup {
                    file: ListedFile {
                        canonical: path.clone(),
                        spelling: path.clone(),
                    },
                    pane: std::sync::Weak::new(),
                    scope: FileScope::Named,
                    context: None,
                    entry: None,
                };
                assert!(found.set(listed).is_ok());
                received
                    .respond_to
                    .send(encode_result("", ResponseResult::Ok {}).unwrap())
                    .unwrap();
                reading.join().unwrap()
            });
            serde_json::from_str::<serde_json::Value>(&raw).unwrap()
        };

        let claimed: Vec<_> = (0..super::super::FILE_READS)
            .map(|_| state.admit().unwrap())
            .collect();
        assert_eq!(read()["error"]["code"], "file_busy");
        drop(claimed);
        assert_eq!(read()["result"]["bytes_b64"], STANDARD.encode("ture"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
