//! Workflow watches keep event kinds. Reconcile a gap on the machine that owns the watch,
//! after delivering the notifications already accepted by the native feed.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use ignore::WalkBuilder;
use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Config, Event, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use sidekicks_platforms::{
    EntryIdentity, entry_changed_at, entry_identity, is_regular_write_stage_path, real_path,
};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::missing_entry::is_missing_entry;
use tokio::sync::mpsc;

use crate::file_watch::{CHANGE_BATCH_LIMIT, ChangeFeed, FEED_CAPACITY};

// Bound both the initial comparison and each recovery walk. A partial inventory is evidence
// of presence only. It cannot establish that a new path appeared or an old one disappeared.
const ENTRY_LIMIT: usize = 16_384;
const ADDED: EventKind = EventKind::Create(CreateKind::Any);
const REMOVED: EventKind = EventKind::Remove(RemoveKind::Any);
const CHANGED: EventKind = EventKind::Modify(ModifyKind::Any);

// Each guest frame is bounded, including a reconciliation of the whole watched tree.
fn queue(pending: &mut VecDeque<Event>, kind: EventKind, path: PathBuf) {
    if let Some(last) = pending.back_mut()
        && last.kind == kind
        && last.paths.len() < CHANGE_BATCH_LIMIT
    {
        last.paths.push(path);
    } else {
        pending.push_back(Event::new(kind).add_path(path));
    }
}

// Apply the same selection during native delivery and reconciliation, before host conversion.
// A single-file watch names its exact target, even if it resembles a staging name.
fn watched_path(target: &Path, directory: bool, path: &Path) -> bool {
    if !directory {
        return path == target;
    }
    path.strip_prefix(target).is_ok_and(|relative| {
        !relative.as_os_str().is_empty() && !is_regular_write_stage_path(relative)
    })
}

#[derive(PartialEq)]
struct Stamp {
    identity: EntryIdentity,
    length: u64,
    modified: SystemTime,
    changed: SystemTime,
}

impl Stamp {
    fn read(path: &Path) -> io::Result<Self> {
        let entry = entry_identity(path)?;
        let metadata = entry.metadata;
        Ok(Self {
            identity: entry.identity,
            length: metadata.len(),
            modified: metadata.modified()?,
            changed: entry_changed_at(&metadata)?,
        })
    }
}

#[derive(Default)]
struct Snapshot {
    // A direct observation establishes presence before the next metadata read.
    entries: BTreeMap<PathBuf, Option<Stamp>>,
    complete: bool,
}

impl Snapshot {
    fn read(target: &Path, directory: bool) -> Self {
        let mut current = Self {
            complete: true,
            ..Self::default()
        };
        // Never follow a replaced root or expand a single-file watch into a directory walk.
        match std::fs::symlink_metadata(target) {
            Err(error) if is_missing_entry(&error) => return current,
            Ok(metadata) if directory && metadata.is_dir() => {}
            Ok(metadata) if !directory && metadata.is_file() => {
                if let Ok(stamp) = Stamp::read(target) {
                    current.entries.insert(target.to_owned(), Some(stamp));
                    return current;
                }
                return Self::default();
            }
            Ok(_) | Err(_) => return Self::default(),
        }
        let walk = WalkBuilder::new(target)
            .standard_filters(false)
            .follow_links(false)
            .build();
        for (index, entry) in walk.enumerate() {
            if index >= ENTRY_LIMIT {
                current.complete = false;
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.io_error().is_some_and(is_missing_entry) => continue,
                Err(_) => {
                    current.complete = false;
                    continue;
                }
            };
            if !watched_path(target, directory, entry.path()) {
                continue;
            }
            match Stamp::read(entry.path()) {
                Ok(stamp) => {
                    current.entries.insert(entry.into_path(), Some(stamp));
                }
                Err(error) if is_missing_entry(&error) => {}
                Err(_) => current.complete = false,
            }
        }
        current
    }

    fn differences(&self, previous: &Self, pending: &mut VecDeque<Event>) {
        if !self.complete || !previous.complete {
            tracing::warn!("the workflow file watch could only reconcile part of the tree");
        }
        for (path, current) in &self.entries {
            let kind = match previous.entries.get(path) {
                None if previous.complete => ADDED,
                Some(Some(old)) if current.as_ref().is_some_and(|new| new != old) => CHANGED,
                _ => continue,
            };
            queue(pending, kind, path.clone());
        }
        if self.complete {
            for path in previous.entries.keys() {
                if !self.entries.contains_key(path) {
                    queue(pending, REMOVED, path.clone());
                }
            }
        }
    }
}

/// Native and guest readers consume this same bounded feed.
pub(super) struct Native {
    _watcher: RecommendedWatcher,
    target: PathBuf,
    directory: bool,
    changes: mpsc::Receiver<notify::Result<Event>>,
    lost: Arc<AtomicBool>,
    previous: Snapshot,
    observed: BTreeSet<PathBuf>,
    pending: VecDeque<Event>,
    rescan: bool,
    failed: Option<io::Error>,
}

impl Native {
    /// Arm before taking the baseline, so changes during that read still reach the consumer.
    pub(super) async fn open(path: &Path) -> io::Result<(PathBuf, Self)> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Choose an absolute file or folder path.",
            ));
        }
        read_within_ceiling(path, |path| {
            let target = real_path(path)?;
            let directory = std::fs::metadata(&target)?.is_dir();
            let root = if directory {
                target.clone()
            } else {
                target.parent().unwrap_or(&target).to_owned()
            };
            let (events, changes) = mpsc::channel(FEED_CAPACITY);
            let lost = Arc::new(AtomicBool::new(false));
            let feed = ChangeFeed {
                events,
                has_lost_events: Arc::clone(&lost),
            };
            let config = Config::default()
                .with_event_kinds(EventKindMask::CORE)
                .with_follow_symlinks(false);
            let mut watcher = RecommendedWatcher::new(feed, config).map_err(io::Error::other)?;
            watcher
                .watch(&target, RecursiveMode::Recursive)
                .map_err(io::Error::other)?;
            let previous = Snapshot::read(&target, directory);
            Ok((
                root,
                Self {
                    _watcher: watcher,
                    target,
                    directory,
                    changes,
                    lost,
                    previous,
                    observed: BTreeSet::new(),
                    pending: VecDeque::new(),
                    rescan: false,
                    failed: None,
                },
            ))
        })
        .await
    }

    /// Drain accepted events before reporting a failure or comparing snapshots. Closing the
    /// native receiver on a terminal error keeps later arrivals from delaying replacement.
    pub(super) async fn next(&mut self) -> io::Result<Event> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(event);
            }
            if self.failed.is_some() && !self.changes.is_empty() {
                // No new arrivals after close, including a failure inside the batch.
                self.take_buffered();
                continue;
            }
            if self.rescan {
                self.reconcile().await;
                self.rescan = false;
                continue;
            }
            if let Some(error) = self.failed.take() {
                return Err(error);
            }
            if self.lost.swap(false, Ordering::AcqRel) {
                self.rescan = true;
                self.take_buffered();
                continue;
            }
            if !self.observed.is_empty()
                && (self.changes.is_empty() || self.observed.len() >= FEED_CAPACITY)
            {
                self.refresh().await;
            }
            let first = self
                .changes
                .recv()
                .await
                .ok_or_else(|| io::Error::other("The file watch ended."))?;
            self.accept(first);
            // Read at most one queue's worth, even under continuous writes.
            self.take_buffered();
        }
    }

    fn take_buffered(&mut self) {
        for _ in 0..self.changes.len() {
            let Ok(next) = self.changes.try_recv() else {
                break;
            };
            self.accept(next);
        }
    }

    fn accept(&mut self, result: notify::Result<Event>) {
        let event = match result {
            Ok(event) => event,
            Err(error) => {
                self.changes.close();
                self.failed.get_or_insert_with(|| io::Error::other(error));
                self.rescan = true;
                return;
            }
        };
        self.rescan |= event.need_rescan();
        for (index, path) in event.paths.into_iter().enumerate() {
            if !watched_path(&self.target, self.directory, &path) {
                continue;
            }
            let kind = match event.kind {
                EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(RenameMode::To)) => ADDED,
                EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                    REMOVED
                }
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if index == 0 => REMOVED,
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if index == 1 => ADDED,
                EventKind::Modify(ModifyKind::Name(_)) | EventKind::Any => {
                    self.rescan = true;
                    continue;
                }
                EventKind::Modify(_) => CHANGED,
                EventKind::Access(_) | EventKind::Other => continue,
            };
            if kind == REMOVED {
                self.previous.entries.remove(&path);
                self.observed.remove(&path);
            } else if self.previous.entries.len() < ENTRY_LIMIT
                || self.previous.entries.contains_key(&path)
            {
                self.previous.entries.insert(path.clone(), None);
                self.observed.insert(path.clone());
            } else {
                self.previous.complete = false;
            }
            queue(&mut self.pending, kind, path);
        }
    }

    // Refresh only the entries this batch already reported. A missing or unreadable stamp
    // cannot establish a later modification, even though the notification proved presence.
    async fn refresh(&mut self) {
        let observed = std::mem::take(&mut self.observed);
        let facts = read_within_ceiling(&self.target, move |_| {
            Ok(observed
                .into_iter()
                .filter_map(|path| match Stamp::read(&path) {
                    Ok(stamp) => Some((path, Some(stamp))),
                    Err(error) if is_missing_entry(&error) => None,
                    Err(error) => {
                        tracing::warn!(%error, "could not refresh a watched file");
                        None
                    }
                })
                .collect::<Vec<_>>())
        })
        .await;
        match facts {
            Ok(facts) => self.previous.entries.extend(facts),
            Err(error) => tracing::warn!(%error, "could not refresh workflow file facts"),
        }
    }

    async fn reconcile(&mut self) {
        tracing::warn!("the workflow file watch lost events, checking for observable changes");
        self.observed.clear();
        let directory = self.directory;
        match read_within_ceiling(&self.target, move |path| {
            Ok(Snapshot::read(path, directory))
        })
        .await
        {
            Ok(current) => {
                current.differences(&self.previous, &mut self.pending);
                self.previous = current;
            }
            Err(error) => tracing::error!(%error, "could not reconcile the workflow file watch"),
        }
    }
}
