use super::*;
use crate::api::schema::{Method, Request};
use crate::app::App;
use std::ffi::OsStr;

const PREFIX: &str = "upload-private-";

pub(crate) fn requires_pane(method: &Method) -> bool {
    match method {
        Method::AttachmentCreate(p) => p.for_pane.is_some(),
        Method::AttachmentBegin(p) => p.for_pane.is_some(),
        Method::AttachmentAppend(p) => p.upload_id.starts_with(PREFIX),
        Method::AttachmentCommit(p) => p.upload_id.starts_with(PREFIX),
        _ => false,
    }
}

fn dir(instance: &str) -> io::Result<PathBuf> {
    let root = scratch_dir()?;
    ensure_scratch_dir(&root)?;
    Ok(root.join(format!("pane-{instance}")))
}

pub(crate) fn remove(instance: &str) {
    if let Ok(root) = scratch_dir() {
        if fs::symlink_metadata(&root)
            .and_then(|m| verify_scratch_dir(&root, &m))
            .is_ok()
        {
            let _ = fs::remove_dir_all(root.join(format!("pane-{instance}")));
        }
    }
}

pub(super) fn is_scope(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|s| s.strip_prefix("pane-"))
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit()))
}

pub(super) fn sweep(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if verify_scratch_dir(path, &metadata).is_err() {
        return;
    }
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|ty| ty.is_file())
                && entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t.elapsed().unwrap_or_default() > ATTACHMENT_TTL)
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    if metadata
        .modified()
        .is_ok_and(|t| t.elapsed().unwrap_or_default() > ATTACHMENT_TTL)
    {
        let _ = fs::remove_dir(path);
    }
}

impl App {
    pub(crate) fn scoped_attachment(&self, request: Request) -> String {
        let target = match &request.method {
            Method::AttachmentCreate(p) => p.for_pane.as_deref(),
            Method::AttachmentBegin(p) => p.for_pane.as_deref(),
            _ => None,
        };
        let private = if let Some(id) = target {
            let Some((idx, _)) = self.parse_current_public_pane_id(id) else {
                return super::super::server::error_response_json(
                    request.id,
                    "pane_not_found",
                    "Pane not found.".into(),
                );
            };
            self.state.workspaces[idx].private_pane()
        } else {
            None
        };
        let location = |handle: &str| -> Result<(PathBuf, String), AttachmentError> {
            let (name, inner) = handle
                .strip_prefix(PREFIX)
                .and_then(|s| s.split_once('.'))
                .ok_or(AttachmentError::UnknownUpload)?;
            let instance = self
                .state
                .workspaces
                .iter()
                .filter_map(|ws| ws.private_pane())
                .find(|p| p.instance == name)
                .ok_or(AttachmentError::UnknownUpload)?;
            Ok((
                dir(&instance.instance).map_err(AttachmentError::Storage)?,
                inner.to_string(),
            ))
        };
        let result = (|| {
            Ok(match request.method {
                Method::AttachmentCreate(p) => created_result(if let Some(private) = private {
                    create_attachment_in(
                        &dir(&private.instance).map_err(AttachmentError::Storage)?,
                        &p,
                    )?
                } else {
                    create_attachment(&p)?
                }),
                Method::AttachmentBegin(p) => {
                    let upload_id = if let Some(private) = private {
                        let name = &private.instance;
                        let inner =
                            begin_upload_in(&dir(name).map_err(AttachmentError::Storage)?, &p)?;
                        format!("{PREFIX}{name}.{inner}")
                    } else {
                        begin_upload(&p)?
                    };
                    ResponseResult::AttachmentUploadStarted { upload_id }
                }
                Method::AttachmentAppend(mut p) => {
                    let (dir, inner) = location(&p.upload_id)?;
                    p.upload_id = inner;
                    ResponseResult::AttachmentAppended {
                        received: append_upload_in(&dir, &p)?,
                    }
                }
                Method::AttachmentCommit(mut p) => {
                    let (dir, inner) = location(&p.upload_id)?;
                    p.upload_id = inner;
                    created_result(commit_upload_in(&dir, &p)?)
                }
                _ => return Err(AttachmentError::UnknownUpload),
            })
        })();
        respond(request.id, result)
    }
}
