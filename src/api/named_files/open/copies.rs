//! Archive entries held in memory while they are read. Nothing is written to
//! disk, so a copy that was dropped is made again by the next read.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::api::credentials::CredentialContext;
use crate::file_info::entry::Step;
use crate::file_info::helper::{self, Input};
use crate::platform::named_file;

use super::content::{OnDisk, Revision};
use super::trace::{MadeCopy, OpenFacts, Trace};
use super::{Failure, FoundEntry, OpenState};

/// The largest entry that opens, as the capability declares it.
pub(in crate::api::named_files) const MAX_ENTRY_BYTES: u64 = 32 * 1024 * 1024;
/// The most memory all copies take together, those being made included.
const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// How long a copy stays after its last read.
const UNREAD: Duration = Duration::from_secs(120);
/// Bounds what the copies take beside their bytes, however small they are.
const MAX_COPIES: usize = 1024;

pub(super) struct Copies(Arc<Shared>);

impl Default for Copies {
    fn default() -> Self {
        // Lets a test see a copy go without waiting two minutes, or have no
        // room for one without 64 MiB of others.
        #[cfg(debug_assertions)]
        let (max, unread) = {
            let number = |name| std::env::var(name).ok()?.parse().ok();
            (
                number("HERDR_TEST_ENTRY_COPY_BYTES").unwrap_or(MAX_BYTES),
                number("HERDR_TEST_ENTRY_COPY_MS").map_or(UNREAD, Duration::from_millis),
            )
        };
        #[cfg(not(debug_assertions))]
        let (max, unread) = (MAX_BYTES, UNREAD);
        Self::new(max, unread)
    }
}

struct Shared {
    max_bytes: u64,
    unread: Duration,
    state: Mutex<State>,
    /// Room came free, or an entry is no longer being made.
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// The room given out and not yet given back.
    taken: u64,
    /// The copies kept for the next read, the one read longest ago first.
    kept: VecDeque<Kept>,
    making: Vec<(Revision, Failed)>,
    /// Whether a thread is waiting to drop the copies nobody reads.
    dropping: bool,
}

struct Kept {
    of: Revision,
    copy: EntryCopy,
    read: Instant,
}

/// The bytes of one entry, and the room they take while anything uses them.
#[derive(Clone)]
pub(super) struct EntryCopy(Arc<(Vec<u8>, Room)>);

impl EntryCopy {
    pub(super) fn new(bytes: Vec<u8>, room: Room) -> Self {
        Self(Arc::new((bytes, room)))
    }
}

impl AsRef<[u8]> for EntryCopy {
    fn as_ref(&self) -> &[u8] {
        &self.0 .0
    }
}

/// A part of the bound on all copies, given back when it is dropped. A copy
/// that is no longer kept still has its room while a read uses it.
pub(super) struct Room {
    shared: Arc<Shared>,
    bytes: u64,
}

impl Drop for Room {
    fn drop(&mut self) {
        self.shared.lock().taken -= self.bytes;
        self.shared.changed.notify_all();
    }
}

/// Why an entry could not be made, for the requests that wait for it.
type Failed = Arc<OnceLock<Failure>>;

/// Says that an entry is being made, until it is dropped.
struct Making<'a> {
    shared: &'a Shared,
    of: &'a Revision,
}

impl Drop for Making<'_> {
    fn drop(&mut self) {
        self.shared
            .lock()
            .making
            .retain(|(other, _)| other != self.of);
        self.shared.changed.notify_all();
    }
}

impl Copies {
    fn new(max_bytes: u64, unread: Duration) -> Self {
        Self(Arc::new(Shared {
            max_bytes,
            unread,
            state: Mutex::default(),
            changed: Condvar::new(),
        }))
    }

    /// The copy held of this entry. Asking for it is a read.
    pub(super) fn held(&self, of: &Revision) -> Option<EntryCopy> {
        self.0.lock().read(of)
    }

    /// The copy of this entry, which `make` makes if none is held. Of the
    /// requests that want one entry at once, one makes it and the rest wait
    /// and share its outcome. One whose time ends in the wait is told that the
    /// server is busy, since it learned nothing about the archive.
    pub(super) fn get(
        &self,
        of: &Revision,
        deadline: Instant,
        make: impl FnOnce() -> Result<EntryCopy, Failure>,
    ) -> Result<EntryCopy, Failure> {
        let mut state = self.0.lock();
        let mut maker: Option<Failed> = None;
        loop {
            if let Some(copy) = state.read(of) {
                return Ok(copy);
            }
            if let Some(failure) = maker.as_ref().and_then(|maker| maker.get()) {
                return Err(*failure);
            }
            maker = state
                .making
                .iter()
                .find(|(other, _)| other == of)
                .map(|(_, failed)| failed.clone());
            if maker.is_none() {
                break;
            }
            let left = left(deadline).ok_or(Failure::Helper(helper::Refusal::Busy))?;
            state = self.0.wait(state, left);
        }
        let failed = Failed::default();
        state.making.push((of.clone(), failed.clone()));
        drop(state);
        // Ends after the copy is kept, so that whoever waited finds it.
        let _making = Making {
            shared: &self.0,
            of,
        };
        let copy = make().inspect_err(|failure| {
            let _ = failed.set(*failure);
        })?;
        self.keep(of.clone(), copy.clone());
        Ok(copy)
    }

    /// The only way to room for a copy. It drops the copies read longest ago
    /// until there is enough, and then waits for reads that still use theirs.
    pub(super) fn room(&self, deadline: Instant) -> impl FnOnce(u64) -> Option<Room> + Send {
        let shared = self.0.clone();
        // Lets a test have the request's own time end before this wait does.
        #[cfg(debug_assertions)]
        let deadline = deadline
            + std::env::var("HERDR_TEST_ENTRY_ROOM_LATE_MS")
                .ok()
                .and_then(|ms| ms.parse().ok())
                .map_or(Duration::ZERO, Duration::from_millis);
        move |bytes| {
            let mut state = shared.lock();
            loop {
                if state.taken + bytes <= shared.max_bytes {
                    state.taken += bytes;
                    drop(state);
                    return Some(Room { shared, bytes });
                }
                state = if let Some(oldest) = state.kept.pop_front() {
                    // Dropping a copy takes the lock to give its room back.
                    drop(state);
                    drop(oldest);
                    shared.lock()
                } else {
                    let left = left(deadline)?;
                    shared.wait(state, left)
                };
            }
        }
    }

    fn keep(&self, of: Revision, copy: EntryCopy) {
        let mut state = self.0.lock();
        if !state.dropping {
            let shared = self.0.clone();
            state.dropping = crate::thread_spawn::spawn_named("herdr-entry-copies", move || {
                shared.drop_unread()
            })
            .is_ok();
            if !state.dropping {
                // Nothing would ever drop it, so it serves this read alone.
                return;
            }
        }
        state.kept.push_back(Kept {
            of,
            copy,
            read: Instant::now(),
        });
        let extra = if state.kept.len() > MAX_COPIES {
            state.kept.pop_front()
        } else {
            None
        };
        drop(state);
        drop(extra);
    }
}

impl OpenState {
    /// The bytes of an entry that was judged in the archive on `disk`, whose
    /// time to be read ends at `deadline` however many archives it sits in.
    pub(super) fn copy_of(
        &self,
        disk: &OnDisk,
        entry: &FoundEntry,
        deadline: Instant,
        trace: &mut OpenFacts,
    ) -> Result<EntryCopy, Failure> {
        if entry.size.is_some_and(|size| size > MAX_ENTRY_BYTES) {
            return Err(Failure::EntryTooLarge);
        }
        let of = Revision {
            disk: disk.facts,
            steps: entry.key.steps(),
        };
        self.copies.get(&of, deadline, || {
            let turn = helper::turn(deadline).map_err(Failure::reading_archive)?;
            let started = Instant::now();
            let (input, steps) = self.nearest_archive(disk, &of)?;
            // Lets a test expire the copy's time after it gets a helper turn.
            #[cfg(debug_assertions)]
            let deadline = if std::env::var_os("HERDR_TEST_ENTRY_COPY_TIMEOUT_FILE")
                .is_some_and(|path| std::path::Path::new(&path).is_file())
            {
                started
            } else {
                deadline
            };
            let room = self.copies.room(deadline);
            let made = helper::entry(&turn, steps, MAX_ENTRY_BYTES, input, deadline, room);
            // A write during the read explains any failure of it, and what it
            // gave may be of neither version.
            let made = match named_file::descriptor_facts(&disk.file) {
                Ok(facts) if facts == disk.facts => made.map_err(Failure::reading_archive),
                Ok(_) => Err(Failure::Changed),
                Err(_) => Err(Failure::Refused),
            };
            trace.made = Some(MadeCopy {
                container: entry.key.container(),
                size: match &made {
                    Ok((bytes, _)) => Some(bytes.len() as u64),
                    Err(_) => entry.size,
                },
                ms: started.elapsed().as_millis() as u64,
                outcome: made.as_ref().err().map_or("ok", |failure| failure.code()),
            });
            made.map(|(bytes, room)| EntryCopy::new(bytes, room))
        })
    }

    /// The innermost archive on the way to an entry that is still held, or
    /// the one on disk, and the steps that are left from there.
    fn nearest_archive(&self, disk: &OnDisk, of: &Revision) -> Result<(Input, Vec<Step>), Failure> {
        for at in (1..of.steps.len()).rev() {
            let (before, left) = of.steps.split_at(at);
            let archive = Revision {
                disk: of.disk,
                steps: before.to_vec(),
            };
            if let Some(copy) = self.copies.held(&archive) {
                return Ok((Input::Bytes(Box::new(copy)), left.to_vec()));
            }
        }
        let file = disk.file.try_clone().map_err(|_| Failure::Refused)?;
        Ok((Input::File(file), of.steps.clone()))
    }

    /// Write the line of the copy a request made, beside the request's own.
    pub(super) fn trace_made_copy(
        &self,
        pane_id: &str,
        file_id: &str,
        credential: &CredentialContext,
        facts: &mut OpenFacts,
    ) {
        let Some(made) = facts.made.take() else {
            return;
        };
        let line = OpenFacts {
            private: facts.private,
            path: facts.path.clone(),
            archive_id: facts.archive_id.clone(),
            container: Some(made.container),
            size: made.size,
            ms: Some(made.ms),
            ..OpenFacts::default()
        };
        self.trace.get_or_init(Trace::for_server).record(
            "entry",
            pane_id,
            file_id,
            made.outcome,
            credential,
            line,
        );
    }
}

impl State {
    fn read(&mut self, of: &Revision) -> Option<EntryCopy> {
        let at = self.kept.iter().position(|kept| kept.of == *of)?;
        let mut kept = self.kept.remove(at)?;
        kept.read = Instant::now();
        let copy = kept.copy.clone();
        self.kept.push_back(kept);
        Some(copy)
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&'a self, state: MutexGuard<'a, State>, left: Duration) -> MutexGuard<'a, State> {
        self.changed
            .wait_timeout(state, left)
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    /// Drop each copy once its time is up, until none is kept.
    fn drop_unread(&self) {
        let mut state = self.lock();
        while let Some(oldest) = state.kept.front() {
            let left = self.unread.saturating_sub(oldest.read.elapsed());
            let oldest = left.is_zero().then(|| state.kept.pop_front());
            drop(state);
            if oldest.is_none() {
                std::thread::sleep(left);
            }
            drop(oldest);
            state = self.lock();
        }
        state.dropping = false;
    }
}

fn left(deadline: Instant) -> Option<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    (!left.is_zero()).then_some(left)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const SOON: Duration = Duration::from_millis(50);
    const HANG: Duration = Duration::from_secs(20);

    fn entry(name: &str) -> Revision {
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        Revision {
            disk: named_file::descriptor_facts(&file).unwrap(),
            steps: vec![Step {
                container: "zip".into(),
                path: name.into(),
            }],
        }
    }

    fn get(copies: &Copies, name: &str, size: u64) -> Result<EntryCopy, Failure> {
        let deadline = Instant::now() + SOON;
        copies.get(&entry(name), deadline, || {
            let room = copies.room(deadline)(size).ok_or(Failure::Busy)?;
            Ok(EntryCopy::new(vec![0; size as usize], room))
        })
    }

    fn held(copies: &Copies, names: &[&str]) -> Vec<bool> {
        let state = copies.0.lock();
        names
            .iter()
            .map(|name| state.kept.iter().any(|kept| kept.of == entry(name)))
            .collect()
    }

    #[test]
    fn a_copy_in_use_counts_until_its_last_reader_is_done() {
        let copies = Copies::new(10, HANG);
        let used = get(&copies, "used", 6).unwrap();
        assert_eq!(held(&copies, &["used"]), [true]);
        // It is let go for the next one, and still there is no room.
        assert_eq!(get(&copies, "next", 5).err(), Some(Failure::Busy));
        assert_eq!(held(&copies, &["used"]), [false]);
        assert_eq!(copies.0.lock().taken, 6);
        drop(used);
        assert_eq!(copies.0.lock().taken, 0);
        assert!(get(&copies, "next", 5).is_ok());
    }

    #[test]
    fn room_is_waited_for() {
        let copies = Copies::new(10, HANG);
        let used = get(&copies, "used", 10).unwrap();
        let room = copies.room(Instant::now() + HANG);
        let waiting = std::thread::spawn(move || room(10).is_some());
        std::thread::sleep(SOON);
        assert!(!waiting.is_finished());
        drop(used);
        assert!(waiting.join().unwrap());
    }

    #[test]
    fn small_copies_are_bounded_by_their_number() {
        let copies = Copies::new(10, HANG);
        for n in 0..=MAX_COPIES {
            get(&copies, &n.to_string(), 0).unwrap();
        }
        assert_eq!(held(&copies, &["0", "1"]), [false, true]);
    }

    #[test]
    fn only_a_read_keeps_a_copy() {
        let copies = Copies::new(10, Duration::from_millis(600));
        get(&copies, "read", 1).unwrap();
        get(&copies, "unread", 1).unwrap();
        let until = Instant::now() + HANG;
        while held(&copies, &["unread"]) == [true] {
            assert!(copies.held(&entry("read")).is_some());
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(held(&copies, &["read"]), [true]);
        while copies.0.lock().dropping {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(copies.0.lock().taken, 0);
        // The thread ended, and the next copy starts another.
        get(&copies, "read", 1).unwrap();
        assert!(copies.0.lock().dropping);
    }

    #[test]
    fn a_wait_for_another_maker_shares_its_outcome_or_ends_busy() {
        let copies = Copies::new(10, HANG);
        let of = entry("a");
        let (started, wait) = std::sync::mpsc::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let (copies, of) = (&copies, &of);
            // Dropped by a panic here, which ends the maker as well.
            let finish = finish;
            let maker = scope.spawn(move || {
                copies.get(of, Instant::now() + HANG, || {
                    started.send(()).unwrap();
                    finished.recv().unwrap();
                    Err(Failure::ArchiveMalformed)
                })
            });
            wait.recv().unwrap();
            let unmade = || -> Result<EntryCopy, Failure> { panic!("made twice") };
            let late = copies.get(of, Instant::now() + SOON, unmade).err();
            assert_eq!(late.map(Failure::code), Some("file_busy"));
            let sharing = scope.spawn(move || copies.get(of, Instant::now() + HANG, unmade).err());
            // The list, the maker, and then the one that waits hold it.
            while Arc::strong_count(&copies.0.lock().making[0].1) < 3 {
                std::thread::sleep(Duration::from_millis(1));
            }
            finish.send(()).unwrap();
            for outcome in [maker.join().unwrap().err(), sharing.join().unwrap()] {
                assert_eq!(outcome, Some(Failure::ArchiveMalformed));
            }
        });
    }

    #[test]
    fn a_copy_that_could_not_be_made_leaves_the_entry_to_the_next() {
        let copies = Copies::new(10, HANG);
        let failed = copies.get(&entry("a"), Instant::now() + SOON, || Err(Failure::Refused));
        assert_eq!(failed.err(), Some(Failure::Refused));
        assert!(get(&copies, "a", 1).is_ok());
    }
}
