use super::*;
use crate::api::schema::{Method, Request};
use crate::app::App;
use std::ffi::OsStr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

const PREFIX: &str = "upload-private-";

#[derive(Clone, Debug)]
pub(crate) struct Scope {
    instance: String,
    closed: Arc<Mutex<bool>>,
    retiring: Arc<std::sync::atomic::AtomicBool>,
}

impl Scope {
    pub(crate) fn lease(&self) -> std::sync::MutexGuard<'_, bool> {
        self.closed.lock().unwrap_or_else(PoisonError::into_inner)
    }
    #[cfg(unix)]
    pub(crate) fn new(instance: &str) -> Self {
        Self {
            instance: instance.into(),
            closed: Default::default(),
            retiring: Default::default(),
        }
    }

    #[cfg(unix)]
    pub(crate) fn close(&self) {
        *self.lease() = true;
    }

    #[cfg(unix)]
    pub(crate) fn retire(&self) {
        self.retiring
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Capture(Arc<OnceLock<Option<Scope>>>);
impl PartialEq for Capture {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Capture {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Owner {
    Pane(String),
    Instance(String),
}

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

#[cfg(unix)]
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
    pub(crate) fn resolve_attachment_owner(
        &self,
        id: String,
        owner: Owner,
        capture: Capture,
    ) -> String {
        let scope = match owner {
            Owner::Pane(target) => {
                let Some((ws, pane)) = self.parse_current_public_pane_id(&target) else {
                    return super::super::server::error_response_json(
                        id,
                        "pane_not_found",
                        "Pane not found.".into(),
                    );
                };
                if self.state.is_private(ws) {
                    let Some(folder) = self.private_folders.get(&pane) else {
                        return super::super::server::error_response_json(
                            id,
                            "pane_not_found",
                            "Pane not found.".into(),
                        );
                    };
                    Some(folder.uploads.clone())
                } else {
                    None
                }
            }
            Owner::Instance(name) => {
                let Some(folder) = self.private_folders.values().find(|f| f.name == name) else {
                    return respond(id, Err(AttachmentError::UnknownUpload));
                };
                Some(folder.uploads.clone())
            }
        };
        let _ = capture.0.set(scope);
        respond(id, Ok(ResponseResult::Ok {}))
    }
}

pub(crate) fn serve(request: Request, api: &crate::api::ApiRequestSender) -> String {
    let target = match &request.method {
        Method::AttachmentCreate(p) => p.for_pane.clone().map(Owner::Pane),
        Method::AttachmentBegin(p) => p.for_pane.clone().map(Owner::Pane),
        Method::AttachmentAppend(p) => instance(&p.upload_id),
        Method::AttachmentCommit(p) => instance(&p.upload_id),
        _ => None,
    };
    let Some(owner) = target else {
        return respond(request.id, Err(AttachmentError::UnknownUpload));
    };
    let capture = Capture::default();
    let resolution = super::super::server::dispatch_to_app_with_timeout(
        Request {
            id: request.id.clone(),
            method: Method::InternalAttachmentOwner {
                owner,
                capture: capture.clone(),
            },
        },
        api,
        None,
    );
    let Some(scope) = capture.0.get() else {
        return resolution;
    };
    let _lease = if let Some(scope) = scope {
        let guard = scope.lease();
        if *guard || scope.retiring.load(std::sync::atomic::Ordering::Acquire) {
            if matches!(
                request.method,
                Method::AttachmentBegin(_) | Method::AttachmentCreate(_)
            ) {
                return super::super::server::error_response_json(
                    request.id,
                    "pane_not_found",
                    "Pane not found.".into(),
                );
            }
            return respond(request.id, Err(AttachmentError::UnknownUpload));
        }
        Some(guard)
    } else {
        None
    };
    let location = |handle: &str| -> Result<(PathBuf, String), AttachmentError> {
        let private = scope.as_ref().ok_or(AttachmentError::UnknownUpload)?;
        let (_, inner) = handle
            .split_once('.')
            .ok_or(AttachmentError::UnknownUpload)?;
        Ok((
            dir(&private.instance).map_err(AttachmentError::Storage)?,
            inner.into(),
        ))
    };
    let result = (|| {
        Ok(match request.method {
            Method::AttachmentCreate(p) => created_result(if let Some(private) = scope {
                create_attachment_in(
                    &dir(&private.instance).map_err(AttachmentError::Storage)?,
                    &p,
                )?
            } else {
                create_attachment(&p)?
            }),
            Method::AttachmentBegin(p) => {
                let upload_id = if let Some(private) = scope {
                    let name = &private.instance;
                    let inner = begin_upload_in(&dir(name).map_err(AttachmentError::Storage)?, &p)?;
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

fn instance(handle: &str) -> Option<Owner> {
    let (name, _) = handle.strip_prefix(PREFIX)?.split_once('.')?;
    Some(Owner::Instance(name.into()))
}
