use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{mpsc, Arc, LazyLock, Mutex};

use crate::api::schema::{PanePictureParams, ResponseResult};
use crate::pane::PictureTerminal;
use crate::picture_resize::{
    encode_picture, width_bucket, EncodedPicture, ENCODE_JOBS, MAX_ENCODED_BYTES,
};

use super::responses::{encode_error, encode_success};

const CACHE_BYTES: usize = 16 * 1024 * 1024;

static CACHE: LazyLock<Mutex<EncodeCache>> = LazyLock::new(Mutex::default);

type CacheKey = (u64, u32);

#[derive(Default)]
struct EncodeCache {
    entries: HashMap<CacheKey, Arc<EncodedPicture>>,
    order: VecDeque<CacheKey>,
    bytes: usize,
}

impl EncodeCache {
    fn insert(&mut self, key: CacheKey, picture: Arc<EncodedPicture>) {
        if self.entries.contains_key(&key) {
            return;
        }
        let bytes = picture.data_b64.len();
        while self.bytes + bytes > CACHE_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                return;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.bytes -= evicted.data_b64.len();
            }
        }
        self.bytes += bytes;
        self.order.push_back(key);
        self.entries.insert(key, picture);
    }
}

pub(super) fn fetch(
    terminal: PictureTerminal,
    private: bool,
    id: String,
    params: PanePictureParams,
    respond_to: mpsc::Sender<String>,
) {
    let Some(fingerprint) = parse_fingerprint(&params.fingerprint) else {
        let _ = respond_to.send(picture_not_held(id));
        return;
    };
    let width_bucket = width_bucket(params.width_px);
    let Ok(permit) = ENCODE_JOBS.try_acquire() else {
        let _ = respond_to.send(encode_error(id, "picture_busy", "picture workers are busy"));
        return;
    };
    tokio::spawn(async move {
        let reply_id = id.clone();
        let response = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            match fetch_picture(terminal, fingerprint, width_bucket, private) {
                Ok(Some(picture)) => encode_success(
                    id,
                    ResponseResult::PanePicture {
                        fingerprint: params.fingerprint,
                        media_type: picture.media_type,
                        px: picture.px,
                        data_b64: picture.data_b64.clone(),
                    },
                ),
                Ok(None) => picture_not_held(id),
                Err(error) => {
                    tracing::debug!(%error, "could not encode Kitty picture");
                    encode_error(
                        id,
                        "picture_encode_failed",
                        "could not encode the stored picture",
                    )
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            encode_error(
                reply_id,
                "picture_encode_failed",
                "picture encoding did not complete",
            )
        });
        let _ = respond_to.send(response);
    });
}

fn parse_fingerprint(value: &str) -> Option<u64> {
    if value.len() != 16 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(value, 16).ok()
}

fn picture_not_held(id: String) -> String {
    encode_error(
        id,
        "picture_not_held",
        "the pane does not hold this picture",
    )
}

fn fetch_picture(
    terminal: PictureTerminal,
    fingerprint: u64,
    width_bucket: u32,
    private: bool,
) -> io::Result<Option<Arc<EncodedPicture>>> {
    let Some(image) = terminal.held_image(fingerprint)? else {
        return Ok(None);
    };
    // Validate live storage before the process-wide cache. Widths above
    // the source's native width share one actual encode.
    let width = width_bucket.min(image.image_px()[0]);
    if private {
        return encode_picture(image.pixels()?, width, MAX_ENCODED_BYTES)
            .map(|picture| Some(Arc::new(picture)));
    }
    let key = (fingerprint, width);
    if let Some(picture) = CACHE
        .lock()
        .ok()
        .and_then(|cache| cache.entries.get(&key).cloned())
    {
        return Ok(Some(picture));
    }

    #[cfg(debug_assertions)]
    wait_at_test_encode_barrier()?;
    let picture = Arc::new(encode_picture(image.pixels()?, width, MAX_ENCODED_BYTES)?);
    if let Ok(mut cache) = CACHE.lock() {
        cache.insert(key, picture.clone());
    }
    Ok(Some(picture))
}

#[cfg(debug_assertions)]
fn wait_at_test_encode_barrier() -> io::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    static ARRIVALS: AtomicUsize = AtomicUsize::new(0);
    let Some(path) = std::env::var_os("HERDR_TEST_PICTURE_ENCODE_BARRIER") else {
        return Ok(());
    };
    let dir = std::path::PathBuf::from(path);
    let arrival = ARRIVALS.fetch_add(1, Ordering::Relaxed);
    std::fs::write(dir.join(format!("entered-{arrival}")), [])?;
    let release = dir.join("release");
    let deadline = Instant::now() + Duration::from_secs(8);
    while !release.exists() {
        if Instant::now() >= deadline {
            return Err(io::Error::other("picture encode barrier timed out"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::PanePictureMediaType;

    #[test]
    fn private_picture_fetch_does_not_populate_the_shared_cache() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _enter = rt.enter();
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = crate::app::App::new(
            &Default::default(),
            crate::app::AppPolicy::TEST,
            None,
            rx,
            Default::default(),
        );
        let mut ws = crate::workspace::Workspace::test_new("picture");
        let tab = &mut ws.tabs[0];
        let pane = tab.root_pane;
        tab.panes.get_mut(&pane).unwrap().private_pane =
            Some(crate::api::private_panes::PrivatePane::test_new());
        let terminal = ws.terminal_id(pane).unwrap().clone();
        app.state.workspaces.push(ws);
        app.state.ensure_test_terminals();
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(
            80,
            24,
            b"\x1b_Ga=T,f=32,s=1,v=1,i=79,c=1,r=1;PDTs/w==\x1b\\",
        );
        let pictures = runtime
            .read_pane_ansi(crate::api::schema::ReadSource::Visible, None, None)
            .pictures
            .unwrap()
            .finish()
            .unwrap();
        let crate::api::schema::PanePicture::Placement(ref placement) = pictures.entries[0] else {
            panic!("missing placement")
        };
        let fingerprint = parse_fingerprint(&placement.fingerprint).unwrap();
        app.terminal_runtimes.insert(terminal, runtime);
        let (answer, reply) = std::sync::mpsc::channel();
        app.handle_pane_picture(
            "fetch".into(),
            PanePictureParams {
                pane_id: app.public_pane_id(0, pane).unwrap(),
                fingerprint: format!("{fingerprint:016x}"),
                width_px: 64,
            },
            answer,
        );
        let value: serde_json::Value = serde_json::from_str(
            &reply
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(value["result"]["type"], "pane_picture", "{value}");
        assert!(!CACHE
            .lock()
            .unwrap()
            .entries
            .contains_key(&(fingerprint, 1)));
    }

    #[test]
    fn encode_cache_evicts_the_oldest_entry_when_crossing_sixteen_mib() {
        let mut cache = EncodeCache::default();
        let mib = 1024 * 1024;
        let picture = Arc::new(EncodedPicture {
            px: [64, 64],
            media_type: PanePictureMediaType::Jpeg,
            data_b64: "A".repeat(mib),
        });
        for id in 0..16 {
            cache.insert((id, 64), Arc::clone(&picture));
        }
        assert_eq!(cache.bytes, 16 * mib);
        assert!(cache.entries.contains_key(&(0, 64)));

        cache.insert((16, 64), picture);
        assert!(!cache.entries.contains_key(&(0, 64)));
        assert!((1..=16).all(|id| cache.entries.contains_key(&(id, 64))));
        assert_eq!(cache.bytes, 16 * mib);
    }
}
