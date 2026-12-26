//! Ordinary workspace handles are scoped to one session directory.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io;
use std::ops::Range;
use std::sync::{LazyLock, Mutex};

use crate::workspace::{
    decode_public_number, encode_public_number, PUBLIC_ID_ALPHABET, WORKSPACE_PREFIX_LEN,
};

// The file records the first number *outside* all outstanding blocks. A
// replacement process must start there even if the source is still alive.
const BLOCK_SIZE: usize = 256;

#[derive(serde::Serialize, serde::Deserialize)]
struct Reservation {
    prefix: String,
    next: usize,
    // A torn or edited number can still be valid JSON. Check it against
    // the independently readable spelling before trusting the reservation.
    next_id: String,
}

impl Reservation {
    fn read(path: &std::path::Path) -> io::Result<Self> {
        let state: Self = serde_json::from_slice(&fs::read(path)?)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if state.prefix.len() != WORKSPACE_PREFIX_LEN
            || decode_public_number(&state.prefix).is_none()
            || state.next <= 1
            || state.next_id != format!("w{}{}", state.prefix, encode_public_number(state.next))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(state)
    }
}

struct WorkspaceIds {
    prefix: String,
    available: Range<usize>,
    temporary: bool,
    used_prefixes: HashSet<String>,
}

static IDS: LazyLock<Mutex<WorkspaceIds>> = LazyLock::new(|| {
    // Only test binaries and explicitly opted-in debug fixtures use short IDs.
    let fixtures = cfg!(test)
        || (cfg!(debug_assertions)
            && std::env::var("HERDR_TEST_WORKSPACE_IDS").as_deref() == Ok("unprefixed"));
    let mut ids = WorkspaceIds {
        prefix: String::new(),
        available: 1..usize::MAX,
        temporary: false,
        used_prefixes: HashSet::new(),
    };
    if !fixtures {
        ids.refill();
    }
    Mutex::new(ids)
});

pub(crate) fn initialize() {
    LazyLock::force(&IDS);
}

impl WorkspaceIds {
    fn refill(&mut self) {
        let Err(err) = self.reserve_block() else {
            return;
        };

        // Another process may reserve the next number immediately. Leave
        // both the original and any replacement prefix to the disk allocator.
        self.used_prefixes.insert(std::mem::take(&mut self.prefix));
        let path = crate::session::data_dir().join("workspace-ids.json");
        if let Ok(saved) = Reservation::read(&path) {
            self.used_prefixes.insert(saved.prefix);
        }
        self.prefix = random_prefix();
        while self.used_prefixes.contains(&self.prefix) {
            self.prefix = random_prefix();
        }
        self.temporary = true;
        self.available = 1..usize::MAX;
        tracing::warn!(%err, prefix = %self.prefix, "workspace ID reservation failed, using a temporary prefix");
    }

    fn reserve_block(&mut self) -> io::Result<()> {
        if self.temporary {
            return Err(io::Error::other("temporary workspace counter exhausted"));
        }
        let dir = crate::session::data_dir();
        fs::create_dir_all(&dir)?;
        // Lock a separate inode: saving replaces the JSON file by rename.
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(".workspace-ids.lock"))?;
        lock.lock()?;
        let path = dir.join("workspace-ids.json");
        // A directory may allow renaming over a read-only file.
        if fs::metadata(&path).is_ok_and(|m| m.permissions().readonly()) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (prefix, next) = match Reservation::read(&path) {
            Ok(state) => (state.prefix, state.next),
            Err(err)
                if self.prefix.is_empty()
                    && matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                    ) =>
            {
                tracing::warn!(%err, path = %path.display(), "missing or invalid workspace ID reservation, starting a new prefix");
                (random_prefix(), 1)
            }
            Err(err) => return Err(err),
        };
        if !self.prefix.is_empty() && self.prefix != prefix {
            return Err(io::Error::other(
                "workspace prefix changed during allocation",
            ));
        }
        let first = next.max(self.available.start);
        let next = first
            .checked_add(BLOCK_SIZE)
            .ok_or_else(|| io::Error::other("workspace counter exhausted"))?;
        let state = Reservation {
            next_id: format!("w{prefix}{}", encode_public_number(next)),
            prefix,
            next,
        };
        super::io::save_json_to_path(&path, &state)?;
        self.prefix = state.prefix;
        self.available = first..state.next;
        Ok(())
    }
}

fn random_prefix() -> String {
    let mut bytes = [0; WORKSPACE_PREFIX_LEN];
    if let Err(err) = getrandom::fill(&mut bytes) {
        tracing::warn!(%err, "could not draw workspace prefix from system randomness");
        use std::hash::BuildHasher;
        let seed = std::collections::hash_map::RandomState::new().hash_one(());
        bytes.copy_from_slice(&seed.to_le_bytes()[..WORKSPACE_PREFIX_LEN]);
    }
    bytes
        .map(|byte| PUBLIC_ID_ALPHABET[usize::from(byte) % PUBLIC_ID_ALPHABET.len()] as char)
        .into_iter()
        .collect()
}

pub(crate) fn generate_workspace_id() -> String {
    let mut ids = IDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let number = loop {
        if let Some(number) = ids.available.next() {
            break number;
        }
        ids.refill();
    };
    format!("w{}{}", ids.prefix, encode_public_number(number))
}

pub(crate) fn reserve_workspace_ids<'a>(restored: impl IntoIterator<Item = &'a str>) {
    let mut ids = IDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for id in restored {
        let Some(digits) = id.strip_prefix('w') else {
            continue;
        };
        if let Some(number) = digits
            .strip_prefix(&ids.prefix)
            .and_then(decode_public_number)
        {
            ids.available.start = ids.available.start.max(number.saturating_add(1));
        } else if let Some((prefix, counter)) = digits.split_at_checked(WORKSPACE_PREFIX_LEN) {
            // A previous temporary prefix may still have open workspaces.
            if !counter.is_empty() && decode_public_number(counter).is_some() {
                ids.used_prefixes.insert(prefix.to_owned());
            }
        }
    }
}
