//! Autosave and crash recovery (architecture §9): the same incremental writer
//! saves a document *snapshot* into a recovery directory on a background
//! thread, so the UI never blocks.
//!
//! Layout: `<recovery_dir>/<key>.pcraft/` (directory bundles, so repeated
//! autosaves write only changed tiles) plus `<key>.json` with
//! [`RecoveryInfo`]. Native targets only (threads and a filesystem).
//!
//! [`RecoveryStore`] is the app-facing lifecycle: an entry is only deleted once
//! the document is saved or closed, never just because it was recovered.

#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use photocraft_doc::Document;
use serde::{Deserialize, Serialize};

use crate::store::{bundle_dir_builder, plain_directory_or_missing, write_bundle_file};
use crate::{FormatError, PcraftWriter, Result, SaveOptions, SaveStats};

/// Sidecar describing an autosave.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoveryInfo {
    pub key: String,
    pub document_name: String,
    /// Where the user last saved the document, if anywhere.
    pub original_path: Option<String>,
    /// Seconds since the Unix epoch.
    pub saved_at: u64,
    pub revision: u64,
}

const MAX_SIDECAR_BYTES: u64 = 64 * 1024;
// JSON escaping can expand each source byte to six bytes.
const MAX_SIDECAR_FIELD_BYTES: usize = 4096;

/// One recoverable document found by [`list_recovery`].
#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryEntry {
    pub info: RecoveryInfo,
    pub bundle: PathBuf,
}

struct Job {
    snapshot: Arc<Document>,
    info: RecoveryInfo,
    opts: SaveOptions,
}

/// One completed revision's disk-write outcome (distinct from enqueue success).
type SaveOutcome = (u64, std::result::Result<(), String>);
type CompletedWrites = Arc<Mutex<Vec<SaveOutcome>>>;

/// Background autosaver for one document. Requests are coalesced: if saves
/// arrive faster than they complete, only the newest snapshot is written.
pub struct Autosaver {
    dir: PathBuf,
    key: String,
    store_owned: bool,
    tx: Option<Sender<Job>>,
    handle: Option<JoinHandle<()>>,
    last: Arc<Mutex<Option<Result<SaveStats>>>>,
    /// Per-request write outcomes, delivered to the desktop without blocking its frame.
    completed: CompletedWrites,
}

fn sanitize(key: &str) -> String {
    let s: String = key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    if s.is_empty() { "untitled".into() } else { s }
}

impl Autosaver {
    /// `key` identifies the document across autosaves (e.g. its DocId).
    pub fn new(recovery_dir: impl Into<PathBuf>, key: &str) -> Self {
        Self::start(recovery_dir.into(), key, false)
    }

    fn start(dir: PathBuf, key: &str, store_owned: bool) -> Self {
        let key = sanitize(key);
        let (tx, rx) = mpsc::channel::<Job>();
        let last = Arc::new(Mutex::new(None));
        let completed = Arc::new(Mutex::new(Vec::new()));
        let bundle = dir.join(format!("{key}.pcraft"));
        let sidecar = dir.join(format!("{key}.json"));
        let last2 = last.clone();
        let completed2 = completed.clone();
        // A thread that never started must not look like a working autosave: record the
        // failure where `last_result`/`flush` report it, so recovery health checks see it.
        let spawned = std::thread::Builder::new().name(format!("autosave-{key}")).spawn(move || worker(rx, bundle, sidecar, last2, completed2, store_owned));
        let handle = match spawned {
            Ok(h) => Some(h),
            Err(e) => {
                note(&last, Err(FormatError::Io(std::io::Error::other(format!("the autosave thread could not start: {e}")))));
                None
            }
        };
        Autosaver { dir, key, store_owned, tx: Some(tx), handle, last, completed }
    }

    pub fn bundle_path(&self) -> PathBuf {
        self.dir.join(format!("{}.pcraft", self.key))
    }

    /// Queue a snapshot for saving (returns immediately). Existing callers that only
    /// need best-effort autosaving can use this; the app uses `request_checked`.
    pub fn request(&self, snapshot: Arc<Document>, revision: u64, original_path: Option<String>, opts: SaveOptions) {
        let _ = self.request_checked(snapshot, revision, original_path, opts);
    }

    /// Queue a snapshot, reporting a worker that could not start or has stopped.
    /// Success here means queued, not written: use `take_completed` for write outcomes.
    pub fn request_checked(&self, snapshot: Arc<Document>, revision: u64, original_path: Option<String>, opts: SaveOptions) -> std::result::Result<(), String> {
        let info = RecoveryInfo {
            key: self.key.clone(),
            document_name: snapshot.name[..snapshot.name.floor_char_boundary(MAX_SIDECAR_FIELD_BYTES)].to_owned(),
            original_path: original_path.filter(|path| path.len() <= MAX_SIDECAR_FIELD_BYTES),
            saved_at: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            revision,
        };
        self.tx
            .as_ref()
            .ok_or_else(|| "autosave worker is stopped".to_string())?
            .send(Job { snapshot, info, opts })
            .map_err(|_| self.last_result().and_then(std::result::Result::err).unwrap_or_else(|| "autosave worker is unavailable".to_string()))
    }

    /// Drain completed write results without waiting for the worker.
    pub fn take_completed(&self) -> Vec<(u64, std::result::Result<(), String>)> {
        self.completed.lock().map(|mut results| std::mem::take(&mut *results)).unwrap_or_default()
    }

    /// Result of the most recent completed save.
    pub fn last_result(&self) -> Option<std::result::Result<SaveStats, String>> {
        let g = self.last.lock().ok()?;
        g.as_ref().map(|r| r.as_ref().map(|s| *s).map_err(|e| e.to_string()))
    }

    /// Finish pending saves and stop the thread.
    pub fn flush(mut self) -> Option<std::result::Result<SaveStats, String>> {
        self.shutdown();
        self.last_result()
    }

    /// The document was saved normally or closed: drop its recovery data.
    pub fn discard(mut self) -> Result<()> {
        self.shutdown();
        if self.store_owned { remove_entry(&self.dir, &self.key) } else { discard_key(&self.dir, &self.key) }
    }

    fn shutdown(&mut self) {
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Autosaver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn worker(rx: Receiver<Job>, bundle: PathBuf, sidecar: PathBuf, last: Arc<Mutex<Option<Result<SaveStats>>>>, completed: CompletedWrites, store_owned: bool) {
    let mut writer = PcraftWriter::new();
    while let Ok(mut job) = rx.recv() {
        // Coalesce: skip to the newest queued snapshot.
        while let Ok(newer) = rx.try_recv() {
            job = newer;
        }
        let r = (|| {
            let dir = bundle.parent().ok_or_else(|| std::io::Error::other("recovery bundle has no parent"))?;
            #[cfg(not(target_arch = "wasm32"))]
            let _lock = if store_owned { None } else { Some(lock_entry(dir, &job.info.key, true)?) };
            #[cfg(target_arch = "wasm32")]
            let _ = store_owned;
            private_recovery_dir(dir)?;
            private_recovery_dir(&bundle)?;
            let stats = writer.save_dir_with_mode(&job.snapshot, &bundle, &job.opts, true)?;
            let metadata = serde_json::to_vec_pretty(&job.info)?;
            if metadata.len() as u64 > MAX_SIDECAR_BYTES {
                return Err(FormatError::LimitExceeded("recovery sidecar exceeds 64 KiB".into()));
            }
            let root = std::fs::canonicalize(dir)?;
            let name = sidecar.file_name().ok_or_else(|| std::io::Error::other("recovery sidecar has no filename"))?;
            write_bundle_file(&root, &root.join(name), &metadata, true)?;
            Ok(stats)
        })();
        if let Ok(mut results) = completed.lock() {
            results.push((job.info.revision, r.as_ref().map(|_| ()).map_err(ToString::to_string)));
        }
        if let Ok(mut g) = last.lock() {
            *g = Some(r);
        }
    }
}

/// Recoverable documents in `recovery_dir`, newest first. A sidecar must be named after its own
/// (sanitized) key, so a stray or hand-edited one can never point outside the directory.
pub fn list_recovery(recovery_dir: &Path) -> Vec<RecoveryEntry> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(recovery_dir) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if e.file_type().is_ok_and(|ft| ft.is_dir())
            && let Some(entry) = bundle_entry(recovery_dir, &p)
        {
            out.push(entry);
        }
    }
    out.sort_by(|a, b| b.info.saved_at.cmp(&a.info.saved_at).then(a.info.key.cmp(&b.info.key)));
    out
}

fn read_sidecar(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SIDECAR_BYTES {
        return None;
    }
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        std::fs::File::from(open(path, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()).ok()?)
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_SIDECAR_BYTES + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= MAX_SIDECAR_BYTES).then_some(bytes)
}

/// Prefer a valid sidecar and fall back to the committed manifest if metadata was lost.
fn bundle_entry(recovery_dir: &Path, bundle: &Path) -> Option<RecoveryEntry> {
    if !std::fs::symlink_metadata(bundle).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let key = bundle.file_name()?.to_str()?.strip_suffix(".pcraft")?;
    if key.is_empty() || sanitize(key) != key {
        return None;
    }
    let meta = std::fs::symlink_metadata(bundle.join(crate::store::MANIFEST)).ok().filter(|m| m.is_file())?;
    if let Some(bytes) = read_sidecar(&recovery_dir.join(format!("{key}.json")))
        && let Ok(info) = serde_json::from_slice::<RecoveryInfo>(&bytes)
        && info.key == key
    {
        return Some(RecoveryEntry { info, bundle: bundle.to_path_buf() });
    }
    let source = crate::store::DirSource { root: bundle.to_path_buf() };
    let manifest = crate::store::read_manifest(&source, &crate::LoadOptions::default()).ok()?;
    let saved_at = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    let info = RecoveryInfo { key: key.to_string(), document_name: manifest.document.name, original_path: None, saved_at, revision: 0 };
    Some(RecoveryEntry { info, bundle: bundle.to_path_buf() })
}

/// Load a recovered document.
pub fn recover(entry: &RecoveryEntry) -> Result<Document> {
    crate::load_path(&entry.bundle)
}

/// Delete a recovery entry.
pub fn discard_recovery(recovery_dir: &Path, entry: &RecoveryEntry) -> Result<()> {
    discard_key(recovery_dir, &entry.info.key)
}

fn discard_key(dir: &Path, key: &str) -> Result<()> {
    if key.is_empty() || sanitize(key) != key {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid recovery key").into());
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if missing(dir.to_path_buf()) {
            return Ok(());
        }
        let lock = lock_entry(dir, key, true)?;
        remove_entry(dir, key)?;
        remove_unused_lock(dir, key, &lock);
        Ok(())
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = dir;
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported).into())
    }
}

fn private_recovery_dir(dir: &Path) -> Result<()> {
    plain_directory_or_missing(dir)?;
    bundle_dir_builder(true).recursive(true).create(dir)?;
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, fchmod, open};
        use std::os::unix::fs::PermissionsExt;
        let fd = open(dir, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
            .map(std::fs::File::from)
            .map_err(std::io::Error::from)?;
        if fd.metadata()?.permissions().mode() & 0o077 != 0 {
            fchmod(&fd, Mode::RUSR | Mode::WUSR | Mode::XUSR).map_err(std::io::Error::from)?;
        }
    }
    Ok(())
}

// An opener can race the sweep's unlink. Verify identity after acquiring the lock
// so a stale descriptor never grants access to the entry.
#[cfg(not(target_arch = "wasm32"))]
fn lock_entry(dir: &Path, key: &str, create: bool) -> std::io::Result<std::fs::File> {
    if create {
        private_recovery_dir(dir).map_err(|e| match e {
            FormatError::Io(io) => io,
            other => std::io::Error::other(other),
        })?;
    }
    let path = dir.join(format!("{key}.lock"));
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(create).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32);
    }
    let lock = options.open(&path)?;
    lock.try_lock().map_err(std::io::Error::from)?;
    if !same_lock(&lock, &path) {
        return Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "recovery lock changed during acquisition"));
    }
    Ok(lock)
}

#[cfg(not(target_arch = "wasm32"))]
fn same_lock(lock: &std::fs::File, path: &Path) -> bool {
    use same_file::Handle;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
        && lock.try_clone().and_then(Handle::from_file).is_ok_and(|open| Handle::from_path(path).is_ok_and(|current| open == current))
}

#[cfg(not(target_arch = "wasm32"))]
fn missing(path: PathBuf) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

#[cfg(not(target_arch = "wasm32"))]
fn remove_unused_lock(dir: &Path, key: &str, lock: &std::fs::File) {
    let path = dir.join(format!("{key}.lock"));
    if missing(dir.join(format!("{key}.pcraft"))) && missing(dir.join(format!("{key}.json"))) && same_lock(lock, &path) {
        let _ = std::fs::remove_file(path);
    }
}

/// The crash-recovery autosaves of one app session, keyed by document id (the `DocId` value).
///
/// New documents save under `doc-<session>-<id>-<generation>`, with a `<session>` unique to this store: ids
/// restart every launch, so a new document must never overwrite an entry an earlier launch left.
/// A recovered document [adopts](Self::adopt) the entry it was loaded from. Its autosaves replace
/// that entry in place (each save is atomic, so the old copy stays loadable until the new one is
/// complete), and saving or closing it removes the entry. Nothing is deleted just because it was
/// recovered, so a second crash before the next autosave loses nothing.
#[cfg(not(target_arch = "wasm32"))]
pub struct RecoveryStore {
    dir: PathBuf,
    session: String,
    savers: HashMap<u64, Autosaver>,
    adopted: HashMap<u64, String>,
    cleanup: Vec<JoinHandle<()>>,
    startup_sweep: Arc<Mutex<Option<JoinHandle<()>>>>,
    next_key: u64,
    claims: Arc<Mutex<HashMap<String, std::fs::File>>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl RecoveryStore {
    pub fn new(recovery_dir: impl Into<PathBuf>) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static STORES: AtomicU64 = AtomicU64::new(0);
        let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let session = format!("{t:x}_{:x}_{:x}", std::process::id(), STORES.fetch_add(1, Ordering::Relaxed));
        let dir = recovery_dir.into();
        RecoveryStore {
            dir,
            session,
            savers: HashMap::new(),
            adopted: HashMap::new(),
            cleanup: Vec::new(),
            startup_sweep: Arc::default(),
            next_key: 0,
            claims: Arc::default(),
        }
    }

    /// Queue startup maintenance. Discovery waits for it on its background thread.
    pub fn sweep_background(&mut self) -> std::io::Result<()> {
        let dir = self.dir.clone();
        let job = std::thread::Builder::new().name("autosave-sweep".into()).spawn(move || sweep_orphans(&dir, ORPHAN_AGE))?;
        let mut sweep = self.startup_sweep.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(previous) = sweep.replace(job) {
            let _ = previous.join();
        }
        Ok(())
    }

    /// Prepare background discovery. Claim available entries before another store can adopt them.
    pub fn discovery(&self) -> impl FnMut() -> Vec<RecoveryEntry> + Send + 'static {
        let dir = self.dir.clone();
        let claims = self.claims.clone();
        let sweep = self.startup_sweep.clone();
        move || {
            {
                let mut pending = sweep.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(job) = pending.take() {
                    let _ = job.join();
                }
            }
            list_recovery(&dir)
                .into_iter()
                .filter(|entry| {
                    let key = &entry.info.key;
                    let Ok(lock) = lock_entry(&dir, key, true) else { return false };
                    if !std::fs::symlink_metadata(entry.bundle.join(crate::store::MANIFEST)).is_ok_and(|m| m.is_file()) {
                        remove_unused_lock(&dir, key, &lock);
                        return false;
                    }
                    claims.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key.clone(), lock);
                    true
                })
                .collect()
        }
    }

    /// Load every recoverable document, newest first, with the entry it came from. Nothing is
    /// deleted: [`adopt`](Self::adopt) each document the app opens. Entries that fail to load stay
    /// on disk untouched.
    pub fn recover(&self) -> Vec<(RecoveryEntry, Document)> {
        self.discovery()().into_iter().filter_map(|e| recover(&e).ok().map(|doc| (e, doc))).collect()
    }

    /// Document `doc_id` was opened from the recovery entry `key`: its autosaves now replace that
    /// entry, and [`discard`](Self::discard) removes it.
    pub fn adopt(&mut self, doc_id: u64, key: &str) -> std::io::Result<()> {
        let key = sanitize(key);
        if self.adopted.contains_key(&doc_id)
            || self.savers.contains_key(&doc_id)
            || self.adopted.values().any(|existing| existing == &key)
            || self.savers.values().any(|saver| saver.key == key)
        {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "recovery entry or document already has a recovery session"));
        }
        let mut claims = self.claims.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !claims.contains_key(&key) {
            let lock = lock_entry(&self.dir, &key, true)?;
            claims.insert(key.clone(), lock);
        }
        self.adopted.insert(doc_id, key);
        Ok(())
    }

    /// Queue an autosave of `doc` (returns immediately; see [`Autosaver::request`]).
    pub fn autosave(&mut self, doc: &Arc<Document>, revision: u64, original_path: Option<String>) {
        let _ = self.autosave_checked(doc, revision, original_path);
    }

    /// Queue a snapshot, reporting enqueue failures to the application.
    pub fn autosave_checked(&mut self, doc: &Arc<Document>, revision: u64, original_path: Option<String>) -> std::result::Result<(), String> {
        let id = doc.id.0;
        let saver = match self.savers.entry(id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let key = if let Some(key) = self.adopted.get(&id) {
                    key.clone()
                } else {
                    self.next_key += 1;
                    let key = format!("doc-{}-{id}-{}", self.session, self.next_key);
                    let lock = lock_entry(&self.dir, &key, true).map_err(|e| e.to_string())?;
                    self.claims.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key.clone(), lock);
                    key
                };
                entry.insert(Autosaver::start(self.dir.clone(), &key, true))
            }
        };
        saver.request_checked(doc.clone(), revision, original_path, SaveOptions::default())
    }

    /// Return completed write outcomes as (document id, revision, outcome), without blocking.
    pub fn take_completed(&mut self) -> Vec<(u64, u64, std::result::Result<(), String>)> {
        self.cleanup.retain(|job| !job.is_finished());
        self.savers.iter().flat_map(|(&id, saver)| saver.take_completed().into_iter().map(move |(revision, result)| (id, revision, result))).collect()
    }

    /// Document `doc_id` was saved or closed: remove its recovery data, both its own autosaves
    /// and the entry it adopted.
    pub fn discard(&mut self, doc_id: u64) -> Result<()> {
        let saver = self.savers.remove(&doc_id);
        let adopted = self.adopted.remove(&doc_id);
        let key = adopted.clone().or_else(|| saver.as_ref().map(|s| s.key.clone()));
        let own = saver.map_or(Ok(()), Autosaver::discard);
        let adopted = adopted.map_or(Ok(()), |key| remove_entry(&self.dir, &key));
        if let Some(key) = key {
            self.claims.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
        }
        own.and(adopted)
    }

    /// Queue removal off the rendering thread. A subsequent autosave uses a fresh bundle key.
    pub fn discard_background(&mut self, doc_id: u64) -> Result<()> {
        let saver = self.savers.remove(&doc_id);
        let adopted = self.adopted.remove(&doc_id);
        if saver.is_none() && adopted.is_none() {
            return Ok(());
        }
        let key = adopted.clone().or_else(|| saver.as_ref().map(|s| s.key.clone()));
        let lock = key.and_then(|key| self.claims.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key));
        let dir = self.dir.clone();
        let work = Arc::new(Mutex::new(Some(move || {
            let _lock = lock;
            let own = saver.map_or(Ok(()), Autosaver::discard);
            let adopted = adopted.map_or(Ok(()), |key| remove_entry(&dir, &key));
            own.and(adopted)
        })));
        let pending = work.clone();
        match std::thread::Builder::new().name("autosave-cleanup".into()).spawn(move || {
            if let Some(cleanup) = pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
                let _ = cleanup();
            }
        }) {
            Ok(job) => self.cleanup.push(job),
            Err(_) => {
                if let Some(cleanup) = work.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
                    return cleanup();
                }
            }
        }
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for RecoveryStore {
    fn drop(&mut self) {
        if let Some(job) = self.startup_sweep.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            let _ = job.join();
        }
        for job in self.cleanup.drain(..) {
            let _ = job.join();
        }
    }
}

/// How long recovery data must have been left untouched before [`sweep_orphans`] may remove
/// it. Far longer than any save takes, so another running instance's in-progress first
/// autosave (bundle written, sidecar not yet) is never mistaken for an orphan.
#[cfg(not(target_arch = "wasm32"))]
const ORPHAN_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Best-effort removal of recovery data nothing can ever load or clean up:
/// - `<key>.pcraft` bundle folders with neither a `<key>.json` sidecar nor a manifest (a
///   crash in the middle of a document's first autosave). A sidecar-less bundle whose manifest
///   was committed is complete and listed by `list_recovery`, so it is kept;
/// - `*.pcsave.tmp` files left by an interrupted atomic write (see [`crate::atomic::temp_name`])
///   that another process created.
///
/// Only entries untouched for at least `min_age` are removed. Bundles with a sidecar, symlinks,
/// and anything outside `recovery_dir` are never touched; errors are ignored.
#[cfg(not(target_arch = "wasm32"))]
fn sweep_orphans(recovery_dir: &Path, min_age: std::time::Duration) {
    let Ok(rd) = std::fs::read_dir(recovery_dir) else { return };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let path = e.path();
        if ft.is_file() {
            if let Some(key) = path.file_stem().and_then(|stem| stem.to_str())
                && path.extension().is_some_and(|ext| ext == "lock")
                && sanitize(key) == key
                && let Ok(lock) = lock_entry(recovery_dir, key, false)
            {
                remove_unused_lock(recovery_dir, key, &lock);
            }
            sweep_temp_file(&path, min_age);
            continue;
        }
        if !ft.is_dir() {
            continue;
        }
        let name = e.file_name();
        let Some(key) = name.to_str().and_then(|n| n.strip_suffix(".pcraft")) else { continue };
        if key.is_empty() || sanitize(key) != key {
            continue;
        }
        let Ok(lock) = lock_entry(recovery_dir, key, true) else { continue };
        let parts = [path.clone(), path.join("tiles"), path.join("blobs"), path.join("composite")];
        if parts.iter().all(|p| untouched_for(p, min_age, true)) && missing(recovery_dir.join(format!("{key}.json"))) && incomplete_manifest(&path) {
            let _ = std::fs::remove_dir_all(&path);
            remove_unused_lock(recovery_dir, key, &lock);
            continue;
        }
        for dir in parts {
            if crate::store::plain_directory_or_missing(&dir).is_err() {
                continue;
            }
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                if e.file_type().is_ok_and(|ft| ft.is_file()) {
                    sweep_temp_file(&e.path(), min_age);
                }
            }
        }
    }
}

/// Remove `path` if it is an atomic-write temp file of another process, untouched for `min_age`.
#[cfg(not(target_arch = "wasm32"))]
fn sweep_temp_file(path: &Path, min_age: std::time::Duration) {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return };
    // `.{stem}.{pid}-{n}.pcsave.tmp`
    let Some(rest) = name.strip_prefix('.').and_then(|n| n.strip_suffix(".pcsave.tmp")) else { return };
    let Some((_, owner)) = rest.rsplit_once('.') else { return };
    let Some(pid) = owner.split_once('-').and_then(|(pid, _)| pid.parse::<u32>().ok()) else { return };
    if pid != std::process::id() && untouched_for(path, min_age, false) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn incomplete_manifest(bundle: &Path) -> bool {
    let path = bundle.join(crate::store::MANIFEST);
    if missing(path.clone()) {
        return true;
    }
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let source = crate::store::DirSource { root: bundle.to_path_buf() };
    matches!(crate::store::read_manifest(&source, &crate::LoadOptions::default()), Err(FormatError::Json(e)) if e.is_eof() || e.is_syntax())
}

/// Whether `path` was last modified at least `min_age` ago. Unreadable times count as recent;
/// a missing path counts as untouched only when `missing_ok`.
#[cfg(not(target_arch = "wasm32"))]
fn untouched_for(path: &Path, min_age: std::time::Duration, missing_ok: bool) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(m) => m.modified().ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|age| age >= min_age),
        Err(e) => missing_ok && e.kind() == std::io::ErrorKind::NotFound,
    }
}

fn remove_entry(dir: &Path, key: &str) -> Result<()> {
    let bundle = dir.join(format!("{key}.pcraft"));
    if bundle.exists() {
        std::fs::remove_dir_all(bundle)?;
    }
    let sidecar = dir.join(format!("{key}.json"));
    if sidecar.exists() {
        std::fs::remove_file(sidecar)?;
    }
    Ok(())
}

/// Record the outcome of the last save attempt where `last_result`/`flush` report it. A
/// poisoned lock keeps the previous result rather than panicking in a crash-recovery path.
fn note(last: &Arc<Mutex<Option<Result<SaveStats>>>>, r: Result<SaveStats>) {
    if let Ok(mut g) = last.lock() {
        *g = Some(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spawn_failure_is_reported_not_silent() {
        // What the spawn-failure arm of `Autosaver::new` records: recovery health checks
        // read this through `last_result`/`flush` instead of seeing a working autosave.
        let last = Arc::new(Mutex::new(None));
        note(&last, Err(FormatError::Io(std::io::Error::other("the autosave thread could not start: resources"))));
        let g = last.lock().expect("lock");
        let err = g.as_ref().and_then(|r| r.as_ref().err()).expect("the failure is recorded");
        let msg = err.to_string();
        assert!(msg.contains("could not start"), "{msg}");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn another_store_cannot_discover_or_discard_a_live_snapshot() {
        use photocraft_doc::{ColorMode, SampleType, Size};
        let dir = std::env::temp_dir().join(format!("pcraft-live-claim-{}", std::process::id()));
        let mut first = RecoveryStore::new(&dir);
        let doc = Arc::new(Document::new("live", Size::new(1, 1), ColorMode::Rgb, SampleType::U8));
        first.autosave_checked(&doc, 1, None).unwrap();
        let saver = first.savers.remove(&doc.id.0).unwrap();
        assert!(saver.flush().unwrap().is_ok());
        let entry = list_recovery(&dir).pop().unwrap();
        assert!(matches!(discard_recovery(&dir, &entry), Err(FormatError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock));
        let mut invalid = entry.clone();
        invalid.info.key = "../outside".into();
        assert!(matches!(discard_recovery(&dir, &invalid), Err(FormatError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput));
        let mut second = RecoveryStore::new(&dir);
        assert!(second.discovery()().is_empty());
        assert!(second.adopt(1, &entry.info.key).is_err());
        second.discard(1).unwrap();
        assert!(entry.bundle.exists());

        drop(first);
        assert_eq!(second.discovery()(), vec![entry.clone()]);
        second.adopt(1, &entry.info.key).unwrap();
        second.discard(1).unwrap();
        assert!(!entry.bundle.exists());
        sweep_orphans(&dir, ORPHAN_AGE);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        drop(second);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn discovery_waits_for_startup_sweep_to_release_the_entry() {
        use photocraft_doc::{ColorMode, SampleType, Size};
        let dir = std::env::temp_dir().join(format!("pcraft-discovery-sweep-{}", std::process::id()));
        let saver = Autosaver::new(&dir, "previous");
        saver.request(Arc::new(Document::new("previous", Size::new(1, 1), ColorMode::Rgb, SampleType::U8)), 1, None, SaveOptions::default());
        saver.flush().unwrap().unwrap();
        let store = RecoveryStore::new(&dir);
        let lock = lock_entry(&dir, "previous", true).unwrap();
        let (release, wait) = mpsc::channel();
        *store.startup_sweep.lock().unwrap() = Some(std::thread::spawn(move || {
            wait.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            drop(lock);
        }));
        let mut discover = store.discovery();
        let (send, result) = mpsc::channel();
        let search = std::thread::spawn(move || send.send(discover()).unwrap());
        assert!(result.recv_timeout(std::time::Duration::from_millis(100)).is_err());
        release.send(()).unwrap();
        assert_eq!(result.recv_timeout(std::time::Duration::from_secs(5)).unwrap(), list_recovery(&dir));
        search.join().unwrap();
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn discovery_skips_oversized_and_nonregular_sidecars() {
        let dir = std::env::temp_dir().join(format!("pcraft-sidecar-limits-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("directory.json")).unwrap();
        let oversized = dir.join("oversized.json");
        std::fs::File::create(&oversized).unwrap().set_len(65_537).unwrap();
        assert!(read_sidecar(&dir.join("directory.json")).is_none());
        assert!(read_sidecar(&oversized).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn oversized_autosave_metadata_does_not_hide_the_bundle() {
        use photocraft_doc::{ColorMode, SampleType, Size};
        let dir = std::env::temp_dir().join(format!("pcraft-long-name-{}", std::process::id()));
        let name = "\u{1f600}\u{0001}".repeat(16_000);
        let doc = Arc::new(Document::new(&name, Size::new(1, 1), ColorMode::Rgb, SampleType::U8));
        let saver = Autosaver::new(&dir, "long");
        saver.request(doc.clone(), 9, Some("x".repeat(70_000)), SaveOptions::default());
        assert!(saver.flush().unwrap().is_ok());
        let entry = list_recovery(&dir).pop().unwrap();
        assert_eq!(entry.info.revision, 9);
        assert!(name.starts_with(&entry.info.document_name));
        assert!(entry.info.original_path.is_none());

        std::fs::write(dir.join("long.json"), vec![b'x'; 65_537]).unwrap();
        let entry = list_recovery(&dir).pop().unwrap();
        assert_eq!(entry.info.document_name, name);
        assert_eq!(recover(&entry).unwrap(), *doc);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn sweep_does_not_traverse_symlinked_object_directories() {
        let dir = std::env::temp_dir().join(format!("pcraft-symlink-sweep-{}", std::process::id()));
        let external = dir.join("external");
        let bundle = dir.join("doc.pcraft");
        std::fs::create_dir_all(&external).unwrap();
        std::fs::create_dir(&bundle).unwrap();
        let file = external.join(".data.0-1.pcsave.tmp");
        std::fs::write(&file, b"keep").unwrap();
        std::os::unix::fs::symlink(&external, bundle.join("tiles")).unwrap();
        std::os::unix::fs::symlink(&external, bundle.join("blobs")).unwrap();
        sweep_orphans(&dir, std::time::Duration::ZERO);
        assert_eq!(std::fs::read(file).unwrap(), b"keep");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn background_discard_returns_while_a_write_is_pending() {
        let dir = std::env::temp_dir().join(format!("pcraft-delayed-discard-{}", std::process::id()));
        let mut store = RecoveryStore::new(&dir);
        let mut saver = Autosaver::new(&dir, "delayed");
        saver.shutdown();
        let bundle = saver.bundle_path();
        let (release, wait) = mpsc::channel();
        let delayed_bundle = bundle.clone();
        saver.handle = Some(std::thread::spawn(move || {
            wait.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            std::fs::create_dir_all(delayed_bundle).unwrap();
        }));
        store.savers.insert(42, saver);

        let (returned, done) = mpsc::channel();
        let caller = std::thread::spawn(move || {
            store.discard_background(42).unwrap();
            returned.send(()).unwrap();
            drop(store);
        });
        let result = done.recv_timeout(std::time::Duration::from_secs(2));
        release.send(()).unwrap();
        caller.join().unwrap();
        assert!(result.is_ok(), "discard must return while storage is still delayed");
        assert!(!bundle.exists(), "cleanup must run after the delayed write");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn sweep_removes_orphaned_bundles_and_foreign_temp_files_only() {
        let dir = std::env::temp_dir().join(format!(
            "pcraft-sweep-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        ));
        let doc =
            Arc::new(Document::new("Kept", photocraft_doc::Size { width: 4, height: 4 }, photocraft_color::ColorMode::Rgb, photocraft_color::SampleType::U8));
        let saver = Autosaver::new(&dir, "kept");
        saver.request(doc.clone(), 1, None, SaveOptions::default());
        assert!(saver.flush().is_some_and(|r| r.is_ok()));
        // A first autosave that crashed before its sidecar was written.
        let orphan = dir.join("doc-crashed-1.pcraft");
        std::fs::create_dir_all(orphan.join("tiles")).unwrap();
        std::fs::write(orphan.join("tiles/abc.zst"), b"partial").unwrap();
        let unrecognized = dir.join("future.pcraft");
        std::fs::create_dir(&unrecognized).unwrap();
        std::fs::write(unrecognized.join(crate::store::MANIFEST), br#"{"format_version":999}"#).unwrap();
        // Stale temp files: another process's (swept) and this process's (kept, may be in flight).
        let foreign = [dir.join(".kept.json.4294967294-3.pcsave.tmp"), dir.join("kept.pcraft/.manifest.json.4294967294-0.pcsave.tmp")];
        let own = dir.join(format!(".kept.json.{}-9.pcsave.tmp", std::process::id()));
        for p in foreign.iter().chain([&own]) {
            std::fs::write(p, b"tmp").unwrap();
        }
        // Not ours to judge: unparsable temp names, unrelated files.
        let other = dir.join("notes.txt");
        std::fs::write(&other, b"user file").unwrap();

        // Fresh data is never swept.
        sweep_orphans(&dir, std::time::Duration::from_secs(3600));
        assert!(orphan.is_dir() && foreign.iter().all(|p| p.is_file()));

        sweep_orphans(&dir, std::time::Duration::ZERO);
        assert!(unrecognized.join(crate::store::MANIFEST).is_file());
        assert!(!orphan.exists(), "a bundle without a sidecar is swept");
        assert!(foreign.iter().all(|p| !p.exists()), "another process's temp files are swept");
        assert!(own.is_file(), "this process's temp files are kept");
        assert!(other.is_file());
        let entries = list_recovery(&dir);
        assert_eq!(entries.len(), 1, "the complete entry survives");
        assert_eq!(recover(&entries[0]).unwrap(), *doc);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_committed_bundle_without_a_sidecar_is_listed_and_survives_the_sweep() {
        let dir = std::env::temp_dir().join(format!(
            "pcraft-nosidecar-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        ));
        let doc =
            Arc::new(Document::new("Lost", photocraft_doc::Size { width: 4, height: 4 }, photocraft_color::ColorMode::Rgb, photocraft_color::SampleType::U8));
        let saver = Autosaver::new(&dir, "first");
        saver.request(doc.clone(), 1, None, SaveOptions::default());
        assert!(saver.flush().is_some_and(|r| r.is_ok()));
        // The crash: the bundle was committed, the sidecar never published.
        std::fs::remove_file(dir.join("first.json")).unwrap();

        let entries = list_recovery(&dir);
        assert_eq!(entries.len(), 1, "the committed bundle is discoverable");
        assert_eq!((entries[0].info.key.as_str(), entries[0].info.document_name.as_str()), ("first", "Lost"));
        assert_eq!(recover(&entries[0]).unwrap(), *doc);

        sweep_orphans(&dir, std::time::Duration::ZERO);
        assert!(dir.join("first.pcraft").is_dir(), "aged cleanup keeps a committed bundle");

        // Incomplete bundles (no manifest, or one that does not read) are neither listed nor kept.
        let partial = dir.join("partial.pcraft");
        std::fs::create_dir_all(partial.join("tiles")).unwrap();
        let broken = dir.join("broken.pcraft");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("manifest.json"), b"{").unwrap();
        assert_eq!(list_recovery(&dir).len(), 1);
        sweep_orphans(&dir, std::time::Duration::ZERO);
        assert!(!partial.exists() && !broken.exists());
        assert!(dir.join("first.pcraft").is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
