use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::super::Lane;
use super::state::{Finished, Job};
use super::{FlatListing, FlatRoot};

const FRESH_FOR: Duration = Duration::from_secs(10);
const RETAINED_LISTS: usize = 8;

#[derive(Default)]
pub(super) struct FlatLists {
    walks: HashMap<String, (u64, Arc<Job<FlatListing>>)>,
    // Least recently listed first. File opens leave this order alone.
    listed: VecDeque<Listed>,
}

struct Listed {
    folder: String,
    generation: u64,
    finished: Instant,
    listing: Arc<FlatListing>,
}

pub(super) enum Request {
    Cached(Instant, Arc<FlatListing>),
    Walking(Arc<Job<FlatListing>>),
}

impl FlatLists {
    pub(super) fn request(
        &mut self,
        folder: &str,
        generation: u64,
        lane: &Lane,
        pane: &super::PaneFiles,
        local: bool,
        walk: impl FnOnce() -> Option<FlatListing> + Send + 'static,
    ) -> Option<Request> {
        self.collect();
        if let Some((held, job)) = self.walks.get(folder) {
            if *held == generation {
                return Some(Request::Walking(job.clone()));
            }
            self.walks.remove(folder);
        }
        if let Some((finished, listing)) = self.fresh(folder, generation) {
            return Some(Request::Cached(finished, listing));
        }
        let job = Job::start(lane, pane, local, walk)?;
        self.walks
            .insert(folder.to_owned(), (generation, job.clone()));
        Some(Request::Walking(job))
    }

    pub(super) fn response(
        &mut self,
        folder: &str,
        generation: u64,
    ) -> Option<Finished<FlatListing>> {
        self.collect();
        if let Some((held, job)) = self.walks.get(folder) {
            if *held == generation {
                return job.ready().filter(Result::is_err);
            }
        }
        self.fresh(folder, generation).map(Ok)
    }

    pub(super) fn file(&mut self, id: &str) -> Option<(&FlatRoot, &Path)> {
        self.collect();
        self.listed.iter().find_map(|listed| {
            let path = listed.listing.paths.get(id)?;
            Some((&listed.listing.root, path.as_path()))
        })
    }

    pub(super) fn cached(&mut self, folder: &str, generation: u64) -> Option<Arc<FlatListing>> {
        self.collect();
        self.fresh(folder, generation).map(|(_, list)| list)
    }

    pub(super) fn expire(&mut self, list: &Arc<FlatListing>) {
        if let Some(held) = self
            .listed
            .iter_mut()
            .find(|held| Arc::ptr_eq(&held.listing, list))
        {
            // Retain ids for unchanged paths until the replacement arrives.
            held.generation = 0;
        }
    }

    pub(super) fn drop_folder(&mut self, folder: &str) {
        self.walks.remove(folder);
        self.listed.retain(|listed| listed.folder != folder);
    }

    fn fresh(&mut self, folder: &str, generation: u64) -> Option<(Instant, Arc<FlatListing>)> {
        let at = self.listed.iter().position(|listed| {
            listed.folder == folder
                && listed.generation == generation
                && listed.finished.elapsed() < FRESH_FOR
        })?;
        let listed = self.listed.remove(at)?;
        let answer = (listed.finished, listed.listing.clone());
        self.listed.push_back(listed);
        Some(answer)
    }

    // All readers collect completed walks before using either listing data
    // or ids. A newer walk can therefore retire ids even if its requester
    // left after a pending reply. A failed walk leaves the last list usable.
    fn collect(&mut self) {
        let mut completed = Vec::new();
        self.walks
            .retain(|folder, (generation, job)| match job.ready() {
                Some(Ok((finished, listing))) => {
                    completed.push(Listed {
                        folder: folder.clone(),
                        generation: *generation,
                        finished,
                        listing,
                    });
                    false
                }
                Some(Err(finished)) => finished.elapsed() < FRESH_FOR,
                None => true,
            });
        completed.sort_unstable_by_key(|listed| listed.finished);
        for mut next in completed {
            if let Some(at) = self
                .listed
                .iter()
                .position(|listed| listed.folder == next.folder)
            {
                if let Some(previous) = self.listed.remove(at) {
                    Arc::make_mut(&mut next.listing).reuse_ids(&previous.listing);
                }
            } else if self.listed.len() == RETAINED_LISTS {
                self.listed.pop_front();
            }
            self.listed.push_back(next);
        }
    }
}

impl FlatListing {
    fn reuse_ids(&mut self, previous: &Self) {
        let by_path: HashMap<_, _> = previous.paths.iter().map(|(id, path)| (path, id)).collect();
        for row in &mut self.files {
            let Some(path) = self.paths.remove(&row.id) else {
                continue;
            };
            if let Some(id) = by_path.get(&path) {
                row.id.clone_from(id);
            }
            self.paths.insert(row.id.clone(), path);
        }
    }
}
