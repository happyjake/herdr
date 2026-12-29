use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use super::{Event, RecordedPanes, Replay, TerminalHistory, TerminalPaneLookup, Writer};

pub(crate) const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

enum Job {
    Append(Vec<Event>),
    AppendConfirmed(Vec<Event>, Sender<bool>),
    Barrier(Sender<()>),
    #[cfg(test)]
    Pause {
        entered: Sender<()>,
        resume: Receiver<()>,
    },
}

/// One ordered writer per app. Ordinary senders never wait for disk I/O.
/// Dropping the last sender drains the queue, with a bounded wait so a stalled
/// filesystem cannot prevent shutdown. A timed-out worker is left detached.
pub(crate) struct BackgroundWriter {
    sender: Sender<Job>,
    recorded_panes: RecordedPanes,
}

impl BackgroundWriter {
    pub(crate) fn start(
        path: PathBuf,
        seed: Vec<Event>,
        live_panes: HashSet<String>,
    ) -> std::io::Result<Self> {
        let (sender, jobs) = mpsc::channel();
        let mut history = TerminalHistory::default();
        for event in &seed {
            history.recent.record_event(event);
        }
        let recorded_panes = Arc::new(RwLock::new(history));
        let worker_panes = Arc::clone(&recorded_panes);
        let _ = std::thread::Builder::new()
            .name("herdr-logbook".into())
            .spawn(move || {
                run(path, seed, live_panes, jobs, worker_panes);
            })?;
        Ok(Self {
            sender,
            recorded_panes,
        })
    }

    pub(crate) fn pane_for_terminal(&self, terminal: &str) -> TerminalPaneLookup {
        let history = self
            .recorded_panes
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(pane) = history.recent.panes.get(terminal) {
            return TerminalPaneLookup::Found(pane.clone());
        }
        match history.replay {
            Replay::Loading => TerminalPaneLookup::Loading,
            Replay::Complete => TerminalPaneLookup::Missing,
            Replay::Unavailable => TerminalPaneLookup::Unavailable,
        }
    }

    pub(crate) fn append(&self, events: Vec<Event>) {
        // Record observations before handing off I/O. A stalled or failing
        // writer must not hide a pane we can still identify in this process.
        {
            let mut history = self
                .recorded_panes
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            for event in &events {
                history.recent.record_event(event);
            }
        }
        self.send(Job::Append(events));
    }

    /// Input delivery may proceed only after its recovery record was written.
    pub(crate) fn append_confirmed(&self, events: Vec<Event>) -> Receiver<bool> {
        let (sender, receiver) = mpsc::channel();
        self.send(Job::AppendConfirmed(events, sender));
        receiver
    }

    fn send(&self, job: Job) -> bool {
        if self.sender.send(job).is_ok() {
            true
        } else {
            tracing::warn!("session logbook writer is unavailable");
            false
        }
    }

    /// Wait only at an explicit persistence boundary, never on an event sender.
    pub(crate) fn drain_timeout(&self, timeout: Duration) -> bool {
        let (done, completion) = mpsc::channel();
        self.send(Job::Barrier(done)) && completion.recv_timeout(timeout).is_ok()
    }

    #[cfg(test)]
    pub(crate) fn pause_for_test(&self) -> Sender<()> {
        let (entered, arrival) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        assert!(self.send(Job::Pause { entered, resume }));
        arrival
            .recv_timeout(Duration::from_secs(5))
            .expect("writer reached pause");
        release
    }
}

impl Drop for BackgroundWriter {
    fn drop(&mut self) {
        // The barrier follows every queued append. Dropping sender afterwards
        // ends the receiver loop, even when the bounded wait timed out.
        if !self.drain_timeout(DRAIN_TIMEOUT) {
            tracing::warn!("session logbook writer did not finish before shutdown deadline");
        }
    }
}

fn open(
    path: &std::path::Path,
    seed: &[Event],
    live_panes: &HashSet<String>,
    recorded_panes: &RecordedPanes,
) -> Option<Writer> {
    match Writer::open(path, seed, live_panes, recorded_panes) {
        Ok(writer) => Some(writer),
        Err(err) => {
            let mut history = recorded_panes
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            if !matches!(history.replay, Replay::Complete) {
                history.replay = Replay::Unavailable;
            }
            tracing::warn!(%err, "failed to open session logbook");
            None
        }
    }
}

fn run(
    path: PathBuf,
    seed: Vec<Event>,
    live_panes: HashSet<String>,
    jobs: Receiver<Job>,
    recorded_panes: RecordedPanes,
) {
    let mut writer = open(&path, &seed, &live_panes, &recorded_panes);
    for job in jobs {
        match job {
            Job::AppendConfirmed(events, done) => {
                if writer.is_none() {
                    writer = open(&path, &seed, &live_panes, &recorded_panes);
                }
                let success = writer.as_mut().is_some_and(|writer| {
                    events.iter().all(|event| {
                        if let Err(error) = writer.append(event) {
                            tracing::warn!(%error, "failed to persist debrief input intent");
                            return false;
                        }
                        true
                    })
                });
                let _ = done.send(success);
            }
            Job::Append(events) => {
                if writer.is_none() {
                    writer = open(&path, &seed, &live_panes, &recorded_panes);
                }
                if let Some(writer) = &mut writer {
                    for event in events {
                        if let Err(err) = writer.append(&event) {
                            tracing::warn!(%err, "failed to append session logbook event");
                        }
                    }
                }
            }
            Job::Barrier(done) => {
                let _ = done.send(());
            }
            #[cfg(test)]
            Job::Pause { entered, resume } => {
                let _ = entered.send(());
                let _ = resume.recv();
            }
        }
    }
}
