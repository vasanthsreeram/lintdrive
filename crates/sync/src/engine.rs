//! Watches the chosen folders and saves their changes to the drive.
//!
//! One background thread owns all state. File-system events mark paths dirty;
//! once a folder has been quiet for [`QUIET`] (or busy for [`MAX_WAIT`]) the
//! thread compares the dirty paths with what it last saved, lists that folder
//! on the drive, and sends what changed, one file at a time. Every folder is
//! compared in full at launch, so work interrupted by a quit or crash resumes.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use notify::{RecursiveMode, Watcher};

use crate::exclude::is_excluded;
use crate::plan::{self, LocalFile, Step};
use crate::remote::{Remote, RemoteError};
use crate::state::{Folder, Record, Saved};

/// How long a folder must be quiet before its changes are sent.
pub const QUIET: Duration = Duration::from_millis(1500);
/// The longest a busy folder waits before its changes are sent anyway.
pub const MAX_WAIT: Duration = Duration::from_secs(10);
/// Every folder is compared in full this often, in case an event was missed.
const FULL_RESCAN: Duration = Duration::from_secs(15 * 60);
const SAVE_EVERY: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Health {
    UpToDate,
    Syncing {
        remaining: usize,
    },
    /// Waiting to retry after the network or the drive failed.
    Retrying(String),
    SignedOut,
}

#[derive(Clone, Debug)]
pub struct FolderStatus {
    pub local: PathBuf,
    pub remote: String,
    pub mirror_deletes: bool,
    pub health: Health,
    pub files: usize,
    /// Files that cannot be sent until they change, with the reason.
    pub refused: Vec<(String, String)>,
    pub conflicts: usize,
    pub last_synced: Option<SystemTime>,
    /// Set if the folder itself cannot be read or watched.
    pub problem: Option<String>,
}

enum Message {
    Add(PathBuf, Sender<Result<(), String>>),
    Remove(PathBuf),
    MirrorDeletes(PathBuf, bool),
    Session(Option<Remote>),
    Rescan,
    Events(Vec<PathBuf>),
    WatchFailed(String),
    Stop,
}

/// A handle the UI keeps; dropping it stops the thread.
pub struct Engine {
    inbox: Sender<Message>,
    status: Arc<Mutex<Vec<FolderStatus>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Engine {
    /// Starts watching every saved folder. `changed` runs whenever the status
    /// changes, so a UI can redraw.
    pub fn start(
        config: PathBuf,
        device: String,
        remote: Option<Remote>,
        changed: impl Fn() + Send + 'static,
    ) -> Self {
        let (inbox, messages) = mpsc::channel();
        let status = Arc::new(Mutex::new(Vec::new()));
        let events = inbox.clone();
        let watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
            let message = match result {
                // Reading a file to send it is not a change.
                Ok(event) if matches!(event.kind, notify::EventKind::Access(_)) => return,
                Ok(event) => Message::Events(event.paths),
                Err(error) => Message::WatchFailed(error.to_string()),
            };
            let _ = events.send(message);
        });
        let shared = status.clone();
        let thread = thread::Builder::new()
            .name("lintdrive-sync".into())
            .spawn(move || {
                let saved = Saved::load(&config);
                let mut worker = Worker {
                    dirty: HashMap::new(),
                    refused: HashMap::new(),
                    retry_at: None,
                    retry_reason: None,
                    signed_out: remote.is_none(),
                    last_synced: HashMap::new(),
                    last_full: Instant::now(),
                    unsaved: false,
                    saved_at: Instant::now(),
                    syncing: None,
                    config,
                    device,
                    remote,
                    saved,
                    watcher: watcher.map_err(|error| error.to_string()),
                    status: shared,
                    changed: Box::new(changed),
                    stop: false,
                };
                worker.run(messages);
            })
            .expect("the sync thread starts");
        Self {
            inbox,
            status,
            thread: Some(thread),
        }
    }

    pub fn status(&self) -> Vec<FolderStatus> {
        self.status
            .lock()
            .map(|status| status.clone())
            .unwrap_or_default()
    }

    /// Adds a folder and waits for the answer, which says why it was refused.
    pub fn add(&self, folder: PathBuf) -> Result<(), String> {
        let (reply, answer) = mpsc::channel();
        self.inbox
            .send(Message::Add(folder, reply))
            .map_err(|_| "The sync service stopped.".to_owned())?;
        answer
            .recv()
            .unwrap_or_else(|_| Err("The sync service stopped.".to_owned()))
    }

    pub fn remove(&self, folder: PathBuf) {
        let _ = self.inbox.send(Message::Remove(folder));
    }

    pub fn set_mirror_deletes(&self, folder: PathBuf, on: bool) {
        let _ = self.inbox.send(Message::MirrorDeletes(folder, on));
    }

    pub fn set_session(&self, remote: Option<Remote>) {
        let _ = self.inbox.send(Message::Session(remote));
    }

    pub fn rescan(&self) {
        let _ = self.inbox.send(Message::Rescan);
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.inbox.send(Message::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
struct Dirty {
    full: bool,
    paths: BTreeSet<PathBuf>,
    first: Option<Instant>,
    last: Option<Instant>,
}

struct Worker {
    config: PathBuf,
    device: String,
    remote: Option<Remote>,
    saved: Saved,
    watcher: Result<notify::RecommendedWatcher, String>,
    status: Arc<Mutex<Vec<FolderStatus>>>,
    changed: Box<dyn Fn() + Send>,
    dirty: HashMap<PathBuf, Dirty>,
    /// Files the drive refused, with the local size and time they had then.
    refused: HashMap<(PathBuf, String), (LocalFile, String)>,
    retry_at: Option<Instant>,
    retry_reason: Option<String>,
    signed_out: bool,
    last_synced: HashMap<PathBuf, SystemTime>,
    last_full: Instant,
    unsaved: bool,
    saved_at: Instant,
    syncing: Option<(PathBuf, usize)>,
    stop: bool,
}

impl Worker {
    fn run(&mut self, messages: Receiver<Message>) {
        let folders: Vec<PathBuf> = self
            .saved
            .folders
            .iter()
            .map(|folder| folder.local.clone())
            .collect();
        for local in folders {
            self.watch(&local);
            self.mark_full(&local, true);
        }
        self.publish();
        while !self.stop {
            let wait = self.next_wake().map_or(Duration::from_secs(60), |at| {
                at.saturating_duration_since(Instant::now())
            });
            match messages.recv_timeout(wait) {
                Ok(message) => self.handle(message),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            // Take in everything already queued before doing slow work.
            while let Ok(message) = messages.try_recv() {
                self.handle(message);
            }
            if self.last_full.elapsed() > FULL_RESCAN {
                self.last_full = Instant::now();
                let folders: Vec<PathBuf> =
                    self.saved.folders.iter().map(|f| f.local.clone()).collect();
                for local in folders {
                    self.mark_full(&local, false);
                }
            }
            if let Some(local) = self.ready_folder() {
                self.sync_folder(&local, &messages);
                self.publish();
            }
            self.save(false);
        }
        self.save(true);
    }

    fn next_wake(&self) -> Option<Instant> {
        if self.signed_out {
            return None;
        }
        if let Some(at) = self.retry_at {
            return Some(at);
        }
        self.dirty.values().filter_map(|dirty| due(dirty)).min()
    }

    fn ready_folder(&mut self) -> Option<PathBuf> {
        if self.signed_out || self.remote.is_none() {
            return None;
        }
        let now = Instant::now();
        if let Some(at) = self.retry_at {
            if at > now {
                return None;
            }
            self.retry_at = None;
        }
        self.dirty
            .iter()
            .filter(|(_, dirty)| due(dirty).is_some_and(|at| at <= now))
            .map(|(local, _)| local.clone())
            .next()
    }

    fn handle(&mut self, message: Message) {
        match message {
            Message::Add(local, reply) => {
                let result = self.add(local);
                let _ = reply.send(result);
            }
            Message::Remove(local) => {
                if let Ok(watcher) = &mut self.watcher {
                    let _ = watcher.unwatch(&local);
                }
                self.saved.folders.retain(|folder| folder.local != local);
                self.dirty.remove(&local);
                self.refused.retain(|(folder, _), _| folder != &local);
                self.unsaved = true;
                self.save(true);
            }
            Message::MirrorDeletes(local, on) => {
                if let Some(folder) = self
                    .saved
                    .folders
                    .iter_mut()
                    .find(|folder| folder.local == local)
                {
                    folder.mirror_deletes = on;
                    self.unsaved = true;
                    self.save(true);
                    if on {
                        self.mark_full(&local, true);
                    }
                }
            }
            Message::Session(remote) => {
                self.signed_out = remote.is_none();
                self.remote = remote;
                self.retry_at = None;
                self.retry_reason = None;
                let folders: Vec<PathBuf> =
                    self.saved.folders.iter().map(|f| f.local.clone()).collect();
                for local in folders {
                    self.mark_full(&local, true);
                }
            }
            Message::Rescan => {
                self.retry_at = None;
                self.refused.clear();
                let folders: Vec<PathBuf> =
                    self.saved.folders.iter().map(|f| f.local.clone()).collect();
                for local in folders {
                    self.mark_full(&local, true);
                }
            }
            Message::Events(paths) => {
                let now = Instant::now();
                for path in paths {
                    let Some(folder) = self
                        .saved
                        .folders
                        .iter()
                        .find(|folder| path.starts_with(&folder.local))
                    else {
                        continue;
                    };
                    let dirty = self.dirty.entry(folder.local.clone()).or_default();
                    dirty.first.get_or_insert(now);
                    dirty.last = Some(now);
                    if path == folder.local {
                        dirty.full = true;
                    } else {
                        dirty.paths.insert(path);
                    }
                }
            }
            Message::WatchFailed(error) => {
                // Events may have been lost: compare everything.
                self.retry_reason = Some(format!("Watching folders failed ({error}). Rechecking."));
                let folders: Vec<PathBuf> =
                    self.saved.folders.iter().map(|f| f.local.clone()).collect();
                for local in folders {
                    self.mark_full(&local, false);
                }
            }
            Message::Stop => self.stop = true,
        }
        self.publish();
    }

    fn add(&mut self, local: PathBuf) -> Result<(), String> {
        let local = local
            .canonicalize()
            .map_err(|error| format!("Cannot open that folder: {error}"))?;
        if !local.is_dir() {
            return Err("Choose a folder, not a file.".into());
        }
        if local.parent().is_none() {
            return Err("Choose a folder inside your disk, not the whole disk.".into());
        }
        if self.config.starts_with(&local) {
            return Err("That folder holds LintDrive's own settings. Choose another.".into());
        }
        for folder in &self.saved.folders {
            if folder.local == local {
                return Err("That folder is already syncing.".into());
            }
            if local.starts_with(&folder.local) || folder.local.starts_with(&local) {
                return Err(format!(
                    "That folder overlaps {}, which is already syncing.",
                    folder.local.display()
                ));
            }
        }
        let name = local
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| crate::valid_segment(name))
            .ok_or("The drive cannot use that folder's name. Rename it and try again.")?
            .to_owned();
        let mut remote = name.clone();
        let mut copy = 2;
        while self
            .saved
            .folders
            .iter()
            .any(|folder| folder.remote == remote)
        {
            remote = format!("{name} ({copy})");
            copy += 1;
        }
        self.saved.folders.push(Folder {
            local: local.clone(),
            remote,
            mirror_deletes: false,
            files: Default::default(),
        });
        self.unsaved = true;
        self.save(true);
        self.watch(&local);
        self.mark_full(&local, true);
        Ok(())
    }

    fn watch(&mut self, local: &Path) {
        if let Ok(watcher) = &mut self.watcher {
            let _ = watcher.watch(local, RecursiveMode::Recursive);
        }
    }

    fn mark_full(&mut self, local: &Path, now: bool) {
        let dirty = self.dirty.entry(local.to_owned()).or_default();
        dirty.full = true;
        let at = if now {
            Instant::now() - MAX_WAIT
        } else {
            Instant::now()
        };
        dirty.first.get_or_insert(at);
        dirty.last.get_or_insert(at);
        if now {
            dirty.first = Some(at);
            dirty.last = Some(at);
        }
    }

    fn sync_folder(&mut self, local: &Path, messages: &Receiver<Message>) {
        let Some(dirty) = self.dirty.remove(local) else {
            return;
        };
        let Some(index) = self
            .saved
            .folders
            .iter()
            .position(|folder| folder.local == local)
        else {
            return;
        };
        let remote = self.remote.clone().expect("ready only with a session");

        let changes = collect_changes(&self.saved.folders[index], &dirty);
        let changes: Vec<_> = changes
            .into_iter()
            .filter(|(relative, file)| {
                let key = (local.to_owned(), relative.clone());
                match (self.refused.get(&key), file) {
                    (Some((seen, _)), Some(file)) if seen == file => false,
                    _ => {
                        self.refused.remove(&key);
                        true
                    }
                }
            })
            .filter(|(relative, file)| {
                plan::changed(self.saved.folders[index].files.get(relative), *file)
            })
            .collect();
        let (changes, unnamable): (Vec<_>, Vec<_>) = changes
            .into_iter()
            .partition(|(relative, _)| crate::valid_path(relative));
        for (relative, file) in unnamable {
            if let Some(file) = file {
                let reason = "The drive cannot use this name (it has a control character, or the path is too long).";
                self.refused
                    .insert((local.to_owned(), relative), (file, reason.to_owned()));
            }
        }
        if changes.is_empty() {
            self.last_synced.insert(local.to_owned(), SystemTime::now());
            return;
        }
        self.syncing = Some((local.to_owned(), changes.len()));
        self.publish();

        let drive = match remote.list(&self.saved.folders[index].remote) {
            Ok(drive) => drive,
            Err(error) => return self.failed(local, dirty, error),
        };
        let steps = plan::plan(&self.saved.folders[index], &changes, &drive, &self.device);
        let total = steps.len();
        for (done, step) in steps.into_iter().enumerate() {
            self.syncing = Some((local.to_owned(), total - done));
            self.publish();
            if let Err(error) = self.apply(index, &remote, step) {
                return self.failed(local, dirty, error);
            }
            self.save(false);
            // Stay responsive to removal, quit and new events between files.
            while let Ok(message) = messages.try_recv() {
                self.handle(message);
            }
            if self.stop
                || self
                    .saved
                    .folders
                    .get(index)
                    .is_none_or(|folder| folder.local != local)
            {
                self.syncing = None;
                return;
            }
        }
        self.syncing = None;
        self.retry_reason = None;
        self.last_synced.insert(local.to_owned(), SystemTime::now());
        self.save(true);
    }

    fn apply(&mut self, index: usize, remote: &Remote, step: Step) -> Result<(), RemoteError> {
        let folder = &mut self.saved.folders[index];
        self.unsaved = true;
        match step {
            Step::Upload {
                relative,
                target,
                file,
                conflict,
            } => {
                let path = folder.local.join(&relative);
                match remote.upload(&target, &path, file.size) {
                    Ok(()) => {}
                    Err(RemoteError::Refused(reason)) => {
                        self.refused
                            .insert((folder.local.clone(), relative), (file, reason));
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                }
                folder.files.insert(
                    relative.clone(),
                    Record {
                        size: file.size,
                        modified_ns: file.modified_ns,
                        remote_size: file.size,
                        local_gone: false,
                        conflict,
                    },
                );
                // Saved while it was still changing: send it again once it settles.
                if stat(&path) != Some(file) {
                    let local = folder.local.clone();
                    let dirty = self.dirty.entry(local).or_default();
                    dirty.paths.insert(path);
                    dirty.first.get_or_insert(Instant::now());
                    dirty.last = Some(Instant::now());
                }
            }
            Step::Adopt { relative, record } => {
                folder.files.insert(relative, record);
            }
            Step::Delete { relative, target } => {
                remote.delete(&target)?;
                folder.files.remove(&relative);
            }
            Step::MarkGone { relative } => {
                if let Some(record) = folder.files.get_mut(&relative) {
                    record.local_gone = true;
                }
            }
            Step::Forget { relative } => {
                folder.files.remove(&relative);
            }
        }
        Ok(())
    }

    fn failed(&mut self, local: &Path, mut dirty: Dirty, error: RemoteError) {
        self.syncing = None;
        // Keep the work: it is retried, and a restart compares everything anyway.
        let pending = self.dirty.entry(local.to_owned()).or_default();
        pending.full |= dirty.full;
        pending.paths.append(&mut dirty.paths);
        pending.first.get_or_insert(Instant::now());
        pending.last.get_or_insert(Instant::now());
        match error {
            RemoteError::SignedOut => {
                self.signed_out = true;
                self.retry_reason = None;
            }
            error => {
                self.retry_reason = Some(error.to_string());
                self.retry_at = Some(Instant::now() + Duration::from_secs(15));
            }
        }
    }

    fn save(&mut self, now: bool) {
        if self.unsaved && (now || self.saved_at.elapsed() >= SAVE_EVERY) {
            if self.saved.save(&self.config).is_ok() {
                self.unsaved = false;
            }
            self.saved_at = Instant::now();
        }
    }

    fn publish(&self) {
        let status: Vec<FolderStatus> = self
            .saved
            .folders
            .iter()
            .map(|folder| {
                let pending = self
                    .dirty
                    .get(&folder.local)
                    .is_some_and(|dirty| dirty.full || !dirty.paths.is_empty());
                let health = if self.signed_out {
                    Health::SignedOut
                } else if let Some((_, remaining)) = self
                    .syncing
                    .as_ref()
                    .filter(|(local, _)| local == &folder.local)
                {
                    Health::Syncing {
                        remaining: *remaining,
                    }
                } else if let (Some(reason), true) = (&self.retry_reason, pending) {
                    Health::Retrying(reason.clone())
                } else if pending {
                    Health::Syncing { remaining: 0 }
                } else {
                    Health::UpToDate
                };
                let refused = self
                    .refused
                    .iter()
                    .filter(|((local, _), _)| local == &folder.local)
                    .map(|((_, relative), (_, reason))| (relative.clone(), reason.clone()))
                    .collect();
                FolderStatus {
                    local: folder.local.clone(),
                    remote: folder.remote.clone(),
                    mirror_deletes: folder.mirror_deletes,
                    health,
                    files: folder
                        .files
                        .values()
                        .filter(|record| !record.local_gone)
                        .count(),
                    refused,
                    conflicts: folder
                        .files
                        .values()
                        .filter(|record| record.conflict && !record.local_gone)
                        .count(),
                    last_synced: self.last_synced.get(&folder.local).copied(),
                    problem: match (&self.watcher, folder.local.is_dir()) {
                        (_, false) => {
                            Some("The folder is missing. Reconnect the disk or remove it.".into())
                        }
                        (Err(error), _) => Some(format!("Cannot watch for changes: {error}")),
                        _ => None,
                    },
                }
            })
            .collect();
        if let Ok(mut shared) = self.status.lock() {
            *shared = status;
        }
        (self.changed)();
    }
}

fn due(dirty: &Dirty) -> Option<Instant> {
    if !dirty.full && dirty.paths.is_empty() {
        return None;
    }
    let first = dirty.first?;
    let last = dirty.last?;
    Some((last + QUIET).min(first + MAX_WAIT))
}

pub(crate) fn stat(path: &Path) -> Option<LocalFile> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let modified = metadata.modified().ok()?;
    let modified_ns = match modified.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    };
    Some(LocalFile {
        size: metadata.len(),
        modified_ns,
    })
}

/// The `/`-separated path of `path` inside `root`, if the drive can name it.
fn relative(root: &Path, path: &Path) -> Option<String> {
    let inside = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for part in inside.components() {
        match part {
            std::path::Component::Normal(name) => parts.push(name.to_str()?),
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Walks a folder, skipping junk and links, and returns every file under it.
fn walk(root: &Path, start: &Path, found: &mut Vec<(String, Option<LocalFile>)>) {
    let mut pending = vec![start.to_owned()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(relative) = relative(root, &path) else {
                continue;
            };
            if is_excluded(&relative) {
                continue;
            }
            match entry.file_type() {
                // A file the drive cannot name is reported; a folder is skipped.
                Ok(kind) if kind.is_dir() && crate::valid_path(&relative) => pending.push(path),
                Ok(kind) if kind.is_file() => {
                    if let Some(file) = stat(&path) {
                        found.push((relative, Some(file)));
                    }
                }
                _ => {}
            }
        }
    }
}

/// What is on disk now for the dirty paths, plus every remembered file under
/// them that is no longer there.
fn collect_changes(folder: &Folder, dirty: &Dirty) -> Vec<(String, Option<LocalFile>)> {
    let root = &folder.local;
    let mut found = Vec::new();
    let mut prefixes: Vec<String> = Vec::new();
    if dirty.full {
        walk(root, root, &mut found);
        prefixes.push(String::new());
    } else {
        for path in &dirty.paths {
            let Some(relative) = relative(root, path) else {
                continue;
            };
            if is_excluded(&relative) {
                continue;
            }
            match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_dir() => walk(root, path, &mut found),
                Ok(metadata) if metadata.is_file() => {
                    if let Some(file) = stat(path) {
                        found.push((relative.clone(), Some(file)));
                    }
                }
                _ => {}
            }
            prefixes.push(relative);
        }
    }
    let present: BTreeSet<String> = found.iter().map(|(relative, _)| relative.clone()).collect();
    for relative in folder.files.keys() {
        let under = prefixes.iter().any(|prefix| {
            prefix.is_empty()
                || relative == prefix
                || relative
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        });
        if under && !present.contains(relative) && !root.join(relative).is_file() {
            found.push((relative.clone(), None));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.dedup_by(|a, b| a.0 == b.0);
    found
}
