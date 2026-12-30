//! Disposable, content-validated preparation shared by CLI and MCP searches.
//!
//! Discovery remains authoritative. Persistent queries reconcile metadata and
//! native invalidation hints, with full content checks on uncertainty.
mod store;
mod watch;
use crate::{
    navigation::{NavigationIndex, NavigationPreparer, PackedFacts, SavedFacts},
    ranking::RankingIntent,
    search::{self, Chunk, PreparedCorpus, PreparedFile},
};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

// Bump whenever chunking, tokenization, symbol extraction, or ranking features change.
const FORMAT_VERSION: u32 = 18;
/// Text read back from the saved index stays in memory while the snapshot
/// that read it lives. Past this much, the next load lets it go.
const KEPT_TEXT_BYTES: usize = 32 * 1024 * 1024;
/// The same for the facts of the files a search looked into, by a rough
/// count of their unpacked size.
const KEPT_FACTS_BYTES: usize = 64 * 1024 * 1024;
/// How many files are prepared before their rows are saved and what the
/// preparing needed is let go.
const BUILD_BATCH_FILES: usize = 2048;
/// From this many changed files on, a server that has an index of before
/// the change answers from it while the change is indexed apart: preparing
/// that many files takes seconds.
const LONG_REBUILD_FILES: usize = 3000;
const MAX_SNAPSHOT_BYTES: u64 = search::SAVED_INDEX_BYTES;

#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheTimings {
    pub status: String,
    pub scan_ms: u64,
    pub load_ms: u64,
    /// Scan and load durations are independent elapsed phases and may overlap.
    pub scan_load_overlapped: bool,
    pub prepare_ms: u64,
    pub aggregate_ms: u64,
    pub aggregate_reused: bool,
    pub navigation_ms: u64,
    pub save_ms: u64,
    pub total_ms: u64,
    pub reused_files: usize,
    pub rebuilt_files: usize,
    pub read_files: usize,
    pub reused_contents: usize,
    pub validation: String,
    pub validation_reason: String,
    /// The answer is from before a change to this many files, which is
    /// being indexed apart from the search (`status` is then `stale`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebuilding_files: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

/// What the index covers, for the first line of every answer.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Coverage {
    /// Files discovery listed (respecting ignore rules).
    pub discovered: usize,
    /// Files with chunks in the index.
    pub indexed: usize,
    /// Files skipped for size, largest first, capped; `(path, bytes)`.
    pub skipped_over_size: Vec<(String, u64)>,
    /// Files skipped as binary, non-UTF-8, blank, minified or unreadable.
    pub skipped_unreadable: usize,
    /// Files never opened because their name says they are not source:
    /// binary formats, lockfiles, source maps, minified bundles.
    pub skipped_not_source: usize,
    /// Files left out because the index reached its memory budget.
    pub left_out_over_budget: usize,
    /// That budget in MiB, when it left files out.
    pub memory_budget_mb: Option<u64>,
    /// The files were left out because the saved index may not grow larger,
    /// not for memory.
    pub left_out_for_disk: bool,
}
const SKIPPED_PATHS_KEPT: usize = 256;
impl Coverage {
    fn new(
        indexed: usize,
        skipped: Vec<(String, search::SkipReason, u64)>,
        not_source: usize,
        over_budget: usize,
        budget: Option<u64>,
        over_disk: bool,
    ) -> Self {
        let mut over_size: Vec<(String, u64)> = skipped
            .iter()
            .filter(|(_, reason, _)| *reason == search::SkipReason::OverSize)
            .map(|(path, _, bytes)| (path.clone(), *bytes))
            .collect();
        over_size.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        over_size.truncate(SKIPPED_PATHS_KEPT);
        Self {
            discovered: indexed + skipped.len() + not_source + over_budget,
            skipped_not_source: not_source,
            left_out_over_budget: over_budget,
            memory_budget_mb: budget.map(|bytes| bytes / (1024 * 1024)),
            left_out_for_disk: over_disk,
            indexed,
            skipped_unreadable: skipped
                .iter()
                .filter(|(_, reason, _)| *reason == search::SkipReason::Unreadable)
                .count(),
            skipped_over_size: over_size,
        }
    }
}

/// One captured view is used for ranking and all subsequent source evidence.
pub struct WorkspaceSnapshot {
    /// Lets readers find one file's chunks in `chunks` without walking them
    /// all. The first field, so that it is dropped first: the ranges are
    /// found by the array's address and must be forgotten before the array
    /// is freed and another may take its place.
    ranges: Option<search::RegisteredRanges>,
    chunks: Arc<[Chunk]>,
    prepared: PreparedCorpus,
    navigation: Arc<NavigationIndex>,
    coverage: Coverage,
    /// Built by the first search that needs it, then shared by every later one.
    links: Arc<OnceLock<crate::connected::Links>>,
}
impl WorkspaceSnapshot {
    pub fn chunks(&self) -> &[Chunk] {
        &self.chunks
    }
    pub fn navigation(&self) -> &NavigationIndex {
        &self.navigation
    }
    pub fn coverage(&self) -> &Coverage {
        &self.coverage
    }
    pub fn rank(&self, question: &str) -> Vec<Chunk> {
        self.prepared.rank(question, |_| true)
    }
    pub fn rank_with_intent(&self, question: &str, intent: RankingIntent) -> Vec<Chunk> {
        self.prepared.rank_with_intent(question, |_| true, intent)
    }
    /// Rank unseen candidates using the existing index and corpus statistics.
    pub fn rank_excluding(
        &self,
        question: &str,
        intent: RankingIntent,
        seen: &[Chunk],
    ) -> Vec<Chunk> {
        self.prepared.rank_with_intent(
            question,
            |candidate| {
                !seen.iter().any(|old| {
                    old.path == candidate.path
                        && old.start_line == candidate.start_line
                        && old.end_line == candidate.end_line
                })
            },
            intent,
        )
    }
    /// Candidates one hop from the strongest of `shortlist`, from files it lacks.
    pub fn connected_to(&self, shortlist: &[Chunk], question: &str) -> Vec<Chunk> {
        self.links
            .get_or_init(|| crate::connected::Links::new(&self.chunks))
            .connected_to(&self.chunks, shortlist, question)
    }
    pub(crate) fn prepared(&self) -> &PreparedCorpus {
        &self.prepared
    }
    /// Bytes of text this snapshot's chunks have read back from the saved
    /// index and keep.
    fn kept_text_bytes(&self) -> usize {
        self.chunks
            .chunk_by(|a, b| match (a.text.saved_file(), b.text.saved_file()) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            })
            .map(|run| {
                run[0]
                    .text
                    .saved_file()
                    .map_or(0, |_| run[0].text.kept_bytes())
            })
            .sum()
    }
    /// The same snapshot over the facts `files` hold now, which are those of
    /// the same files with nothing unpacked.
    fn with_facts_of(&self, files: &[CachedFile]) -> Self {
        let words = match self.prepared.ranker() {
            search::Ranker::Held(_) => search::WordNumbers::Process,
            search::Ranker::Stored(index) => search::WordNumbers::Stored(Arc::clone(index)),
        };
        // The chunk array is shared, so its file ranges are entered again
        // only once this snapshot's own entry is gone; a new array keeps
        // both findable.
        let chunks: Arc<[Chunk]> = self.chunks.to_vec().into();
        Self {
            prepared: PreparedCorpus::assembled(
                Arc::clone(&chunks),
                self.prepared.ranker().clone(),
            ),
            navigation: Arc::new(NavigationIndex::new_packed(
                files
                    .iter()
                    .map(|file| (file.path.as_str(), Arc::clone(&file.navigation))),
            )),
            coverage: self.coverage.clone(),
            links: Arc::clone(&self.links),
            ranges: search::register_file_ranges(&chunks, files.iter().map(names_of), words),
            chunks,
        }
    }
    /// The same snapshot, keeping none of the text it read back from the
    /// saved index. `files` are its records, in order.
    fn without_kept_text(&self, files: &[CachedFile]) -> Self {
        let chunks: Arc<[Chunk]> = search::without_kept_text(&self.chunks).into();
        let words = match self.prepared.ranker() {
            search::Ranker::Held(_) => search::WordNumbers::Process,
            search::Ranker::Stored(index) => search::WordNumbers::Stored(Arc::clone(index)),
        };
        Self {
            prepared: PreparedCorpus::assembled(
                Arc::clone(&chunks),
                self.prepared.ranker().clone(),
            ),
            navigation: Arc::clone(&self.navigation),
            coverage: self.coverage.clone(),
            links: Arc::clone(&self.links),
            ranges: search::register_file_ranges(&chunks, files.iter().map(names_of), words),
            chunks,
        }
    }
}

pub struct CachedWorkspace {
    pub snapshot: Arc<WorkspaceSnapshot>,
    pub timings: CacheTimings,
}

struct CachedFile {
    path: String,
    digest: String,
    record: Record,
    /// Kept packed: a search unpacks the facts of the files it looks into.
    navigation: Arc<PackedFacts>,
}
/// What is held of a file's record of words.
enum Record {
    /// The whole record, with this process's word numbers.
    Held(PreparedFile),
    /// The record is in the saved index, which names the file by this
    /// number in its word lists. Only what ranking needs of it stays here.
    Saved(u32, Arc<search::FileMeta>),
}
impl Record {
    fn chunk_count(&self) -> usize {
        match self {
            Self::Held(record) => record.chunk_count(),
            Self::Saved(_, kept) => kept.chunk_count(),
        }
    }
    fn names(&self) -> search::RecordedNames {
        match self {
            Self::Held(record) => record.names(),
            Self::Saved(_, kept) => kept.names(),
        }
    }
}
/// A file's path, chunk count and names, as `register_file_ranges` takes them.
fn names_of(file: &CachedFile) -> (&str, usize, search::RecordedNames) {
    (
        file.path.as_str(),
        file.record.chunk_count(),
        file.record.names(),
    )
}
/// The records of one searched folder, as saved and as kept in memory.
struct DiskSnapshot {
    root: PathBuf,
    files: Vec<CachedFile>,
    /// The state of the saved index that the saved records are of.
    moment: Option<store::Moment>,
}
struct MemorySnapshot {
    record: DiskSnapshot,
    snapshot: Arc<WorkspaceSnapshot>,
}

/// Retains just the most recently searched directory in memory. Separate roots
/// (including subdirectories and worktrees) have separate disk snapshots.
pub struct WorkspaceCache {
    directory: Option<PathBuf>,
    enabled: bool,
    previous: Option<MemorySnapshot>,
    watching: Option<watch::WorkspaceWatch>,
    watch_enabled: bool,
    /// The saved stamps or text let a load down: read every file instead.
    distrust_saved: bool,
    /// The open saved index, for the chunks that left their text there and
    /// the rankings that read its word lists.
    saved: Option<Opened>,
    /// The saved index could not be written at this time: this cache works
    /// in memory for a while, then tries it again.
    memory_only: Option<Instant>,
    /// `KEPT_TEXT_BYTES`, or what a test sets.
    kept_text_limit: usize,
    /// `KEPT_FACTS_BYTES`, or what a test sets.
    kept_facts_limit: usize,
    /// `BUILD_BATCH_FILES`, or what a test sets.
    build_batch_files: usize,
    /// Answer from the index in memory while a large change is indexed on
    /// another thread: for a server, whose next search finds the result.
    answer_while_rebuilding: bool,
    /// `LONG_REBUILD_FILES`, or what a test sets.
    long_rebuild_files: usize,
    /// The indexing of a large change, running apart from searches.
    rebuilding: Option<Rebuild>,
    /// `OTHER_WRITER_QUIET` and `OTHER_WRITER_PATIENCE`, or what a test sets.
    other_writer_quiet: Duration,
    other_writer_patience: Duration,
    /// `FOLD_SIDE_FILE_BYTES`, or what a test sets.
    fold_side_file_bytes: u64,
}

/// The saved index counts as left alone by other processes once it has not
/// changed for this long: longer than a build takes over one batch of files.
const OTHER_WRITER_QUIET: Duration = Duration::from_secs(3);
/// How long a load waits for another process to finish writing the saved
/// index before it works in memory instead.
const OTHER_WRITER_PATIENCE: Duration = Duration::from_secs(15 * 60);

/// A first build writes into the saved index's side file, and folds that
/// into the main file whenever it has grown to this size: the build then
/// takes this much room beyond the index, not several times the index.
const FOLD_SIDE_FILE_BYTES: u64 = 1 << 30;

/// A large change being indexed on its own thread, by a cache of its own
/// that writes the saved index as another process would.
struct Rebuild {
    root: PathBuf,
    /// How many files had changed when it began.
    changed: usize,
    done: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Rebuild {
    fn is_done(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }
    fn wait(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
impl Default for WorkspaceCache {
    fn default() -> Self {
        Self::new()
    }
}
impl WorkspaceCache {
    /// Honor OKO_CACHE_DIR, OKO_NO_CACHE and OKO_NO_WATCH.
    /// No setup is needed by default.
    pub fn new() -> Self {
        let disabled = std::env::var("OKO_NO_CACHE").is_ok_and(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        });
        let directory = std::env::var_os("OKO_CACHE_DIR")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::cache_dir().map(|path| path.join("oko").join("search")));
        Self {
            directory,
            enabled: !disabled,
            previous: None,
            watching: None,
            watch_enabled: !std::env::var("OKO_NO_WATCH").is_ok_and(|value| {
                matches!(
                    value.to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            }),
            distrust_saved: false,
            saved: None,
            memory_only: None,
            kept_text_limit: KEPT_TEXT_BYTES,
            kept_facts_limit: KEPT_FACTS_BYTES,
            build_batch_files: BUILD_BATCH_FILES,
            answer_while_rebuilding: false,
            long_rebuild_files: LONG_REBUILD_FILES,
            rebuilding: None,
            other_writer_quiet: OTHER_WRITER_QUIET,
            other_writer_patience: OTHER_WRITER_PATIENCE,
            fold_side_file_bytes: FOLD_SIDE_FILE_BYTES,
        }
    }

    /// An explicit directory, independent of environment overrides. Useful for
    /// embedders and isolated tests; this directory contains disposable data.
    pub fn with_directory(directory: PathBuf) -> Self {
        Self {
            directory: Some(directory),
            enabled: true,
            previous: None,
            watching: None,
            watch_enabled: true,
            distrust_saved: false,
            saved: None,
            memory_only: None,
            kept_text_limit: KEPT_TEXT_BYTES,
            kept_facts_limit: KEPT_FACTS_BYTES,
            build_batch_files: BUILD_BATCH_FILES,
            answer_while_rebuilding: false,
            long_rebuild_files: LONG_REBUILD_FILES,
            rebuilding: None,
            other_writer_quiet: OTHER_WRITER_QUIET,
            other_writer_patience: OTHER_WRITER_PATIENCE,
            fold_side_file_bytes: FOLD_SIDE_FILE_BYTES,
        }
    }

    pub fn disabled() -> Self {
        Self {
            directory: None,
            enabled: false,
            previous: None,
            watching: None,
            watch_enabled: false,
            distrust_saved: false,
            saved: None,
            memory_only: None,
            kept_text_limit: KEPT_TEXT_BYTES,
            kept_facts_limit: KEPT_FACTS_BYTES,
            build_batch_files: BUILD_BATCH_FILES,
            answer_while_rebuilding: false,
            long_rebuild_files: LONG_REBUILD_FILES,
            rebuilding: None,
            other_writer_quiet: OTHER_WRITER_QUIET,
            other_writer_patience: OTHER_WRITER_PATIENCE,
            fold_side_file_bytes: FOLD_SIDE_FILE_BYTES,
        }
    }

    /// Whether a load is retained in memory for the next request.
    pub fn retains_snapshots(&self) -> bool {
        self.enabled
    }

    /// Keep disk caching, but fully read contents on each load. One-shot
    /// callers avoid starting a watcher that cannot benefit later requests.
    pub fn without_watching(mut self) -> Self {
        self.watch_enabled = false;
        self.watching = None;
        self
    }

    /// While a change to thousands of files is indexed, searches are
    /// answered from the index of before the change, and say so. For a
    /// process that goes on to serve later searches; one that answers once
    /// has to wait for the change in any case.
    pub fn answering_while_rebuilding(mut self) -> Self {
        self.answer_while_rebuilding = true;
        self
    }

    pub fn load(&mut self, root: &Path) -> Result<CachedWorkspace> {
        // Another process may change the saved index between this one
        // reading it and writing to it: read it again. One change is over
        // at once. A process that is building the index writes it a batch
        // at a time, for seconds or minutes: that one is waited for, and
        // what it built is then read instead of being built here as well.
        let started = Instant::now();
        let mut moved = 0;
        loop {
            match self.load_once(root) {
                Err(error) if error.is::<store::Moved>() => {
                    // What this load read of the files went into no
                    // snapshot: the next one reads them again.
                    self.previous = None;
                    if let Some(watcher) = self.watching.as_mut() {
                        watcher.forget_contents();
                    }
                    moved += 1;
                    if moved > 1 && !self.other_writer_is_done(root, started) {
                        return self.without_saved_index(
                            root,
                            "Cache save: another process kept writing the saved index".into(),
                        );
                    }
                }
                loaded => return loaded,
            }
        }
    }

    /// Wait until the saved index has been left alone for a while. `false`
    /// when it is still being written once this load has taken too long.
    fn other_writer_is_done(&self, root: &Path, started: Instant) -> bool {
        let moment = || {
            let root = root.canonicalize().ok()?;
            let path = self.cache_path(&root)?;
            let store = store::Store::open(&path, FORMAT_VERSION, &root).ok()??;
            store.moment().ok()
        };
        let mut last = moment();
        let mut since = Instant::now();
        loop {
            if last.is_none() || since.elapsed() >= self.other_writer_quiet {
                // No index to wait for, or nobody is writing it.
                return true;
            }
            if started.elapsed() >= self.other_writer_patience {
                return false;
            }
            thread::sleep((self.other_writer_quiet / 8).min(Duration::from_millis(250)));
            let now = moment();
            if now != last {
                last = now;
                since = Instant::now();
            }
        }
    }

    fn load_once(&mut self, root: &Path) -> Result<CachedWorkspace> {
        let started = Instant::now();
        let root = root
            .canonicalize()
            .context("Cannot resolve workspace root")?;
        let mut timings = CacheTimings::default();
        let mut rebuild_ended = false;
        // A large change is being indexed apart: answer from before it.
        if let Some(rebuild) = &mut self.rebuilding
            && rebuild.root == root
        {
            let unreadable = self
                .saved
                .as_ref()
                .is_some_and(|opened| opened.texts.failed() || opened.index.failed());
            if !rebuild.is_done()
                && !unreadable
                && let Some(previous) = self.previous.as_ref().filter(|p| p.record.root == root)
            {
                timings.status = "stale".into();
                timings.rebuilding_files = Some(rebuild.changed);
                timings.reused_files = previous.record.files.len();
                timings.total_ms = elapsed_ms(started);
                return Ok(CachedWorkspace {
                    snapshot: Arc::clone(&previous.snapshot),
                    timings,
                });
            }
            // Nothing to answer from, or it is ready: its result is the
            // saved index, read below like one another process wrote. What
            // the watcher took in of the change went into no snapshot here.
            rebuild.wait();
            self.rebuilding = None;
            rebuild_ended = true;
            if let Some(watcher) = self.watching.as_mut() {
                watcher.forget_contents();
            }
        }
        // A selected scope has its own relative paths and BM25 statistics.
        // After a while in memory the saved index gets another try.
        const MEMORY_ONLY_SECONDS: u64 = 60;
        if self
            .memory_only
            .is_some_and(|since| since.elapsed().as_secs() >= MEMORY_ONLY_SECONDS)
        {
            self.memory_only = None;
        }
        let cache_path = if self.enabled && self.memory_only.is_none() {
            self.cache_path(&root).filter(|path| {
                if path.starts_with(&root) {
                    timings.fallback_reason =
                        Some("Disk cache must be outside the searched directory".into());
                    false
                } else {
                    true
                }
            })
        } else {
            None
        };
        // What was read from the saved index could not be read again: text,
        // or the word lists of the generation in memory.
        if !self.distrust_saved
            && let Some(opened) = &self.saved
            && (opened.texts.failed() || opened.index.failed())
        {
            let now = opened.index.with(|store| store.moment());
            // Held by another process when it was read, or now: no damage.
            let busy = opened.index.was_busy() || now.as_ref().is_err_and(store::is_busy);
            let now = now.ok();
            let ours = self.previous.as_ref().and_then(|p| p.record.moment);
            if !busy && (now.is_none() || now == ours) {
                // Damage, not a newer generation: the saved index goes.
                opened.index.remove();
                return self.load_from_files(&root);
            }
            // Another process moved the index on, or held it; read it again
            // below.
            self.previous = None;
            self.saved = None;
        }
        // Records that are in the saved index are only good while it is in
        // the state they were read at.
        if let Some(previous) = &self.previous
            && previous.record.root == root
            && let Some(ours) = previous.record.moment
        {
            let now = self
                .saved
                .as_ref()
                .and_then(|opened| opened.index.with(|store| store.moment()).ok());
            if now != Some(ours) {
                self.previous = None;
                self.saved = None;
            }
        }
        let has_previous = self.enabled
            && self
                .previous
                .as_ref()
                .is_some_and(|previous| previous.record.root == root);
        if self.enabled
            && self.watch_enabled
            && self
                .watching
                .as_ref()
                .is_none_or(|watcher| watcher.root() != root)
        {
            // Scan fully until native registration finishes and once again at handoff.
            self.watching = Some(watch::WorkspaceWatch::new(&root));
        }
        // What reads text, word lists and facts back from the saved index.
        if self
            .saved
            .as_ref()
            .is_some_and(|opened| Some(&opened.path) != cache_path.as_ref())
        {
            self.saved = None;
        }
        let mut opened = cache_path.as_ref().map(|path| {
            self.saved
                .get_or_insert_with(|| Opened::new(path, &root))
                .clone()
        });
        // Deserialization can overlap fresh reads, but no disk data is used
        // until discovery succeeds and its content manifest has been compared.
        // Same-root memory snapshots never trigger a redundant disk load.
        let mut captured = scan_and_load_snapshot(
            &root,
            if has_previous {
                None
            } else {
                cache_path.as_deref()
            },
            self.watching.as_mut(),
            !self.distrust_saved,
            opened.as_ref().map(|opened| &opened.facts),
        )?;
        let skipped = std::mem::take(&mut captured.capture.skipped);
        let sources = captured.capture.sources;
        let coverage = Coverage::new(
            sources.len(),
            skipped,
            captured.capture.not_source,
            captured.capture.over_budget,
            captured.capture.budget,
            captured.capture.over_disk,
        );
        timings.read_files = captured.capture.read_files;
        timings.reused_contents = captured.capture.reused_contents;
        timings.validation = captured.capture.validation.into();
        timings.validation_reason = captured.capture.validation_reason.into();
        if let Some(reason) = captured.capture.reason {
            timings.fallback_reason = Some(reason);
        }
        timings.scan_ms = captured.scan_ms;
        timings.load_ms = captured.load_ms;
        timings.scan_load_overlapped = captured.overlapped;
        if self.enabled
            && let Some(previous) = &mut self.previous
            && previous.record.root == root
            && same_manifest(&previous.record.files, &sources)
        {
            timings.status = "memory".into();
            timings.aggregate_reused = true;
            timings.reused_files = sources.len();
            // Searches read text back from the saved index and keep it while
            // they run. Once that is a lot, later searches start without it;
            // one still running keeps the snapshot it has.
            if self
                .saved
                .as_ref()
                .is_some_and(|opened| opened.texts.kept_bytes() > self.kept_text_limit)
                && previous.snapshot.kept_text_bytes() > self.kept_text_limit
            {
                previous.snapshot =
                    Arc::new(previous.snapshot.without_kept_text(&previous.record.files));
            }
            // The same for the facts of the files searches looked into.
            if self
                .saved
                .as_ref()
                .is_some_and(|opened| opened.facts.kept_bytes() > self.kept_facts_limit)
            {
                for file in &mut previous.record.files {
                    file.navigation = Arc::new(file.navigation.forgotten());
                }
                previous.snapshot =
                    Arc::new(previous.snapshot.with_facts_of(&previous.record.files));
            }
            timings.total_ms = elapsed_ms(started);
            return Ok(CachedWorkspace {
                snapshot: Arc::clone(&previous.snapshot),
                timings,
            });
        }

        // A change to thousands of files takes seconds to index. A server
        // answers this search, and those until it is done, from the index
        // it has, and has the change indexed on a thread of its own.
        // Not when one such indexing has just ended and the change is still
        // to be indexed: it failed, or could not write the saved index, and
        // would again. This search indexes the change itself.
        if self.answer_while_rebuilding
            && self.rebuilding.is_none()
            && !rebuild_ended
            && !self.distrust_saved
            && cache_path.is_some()
            && let Some(previous) = &self.previous
            && previous.record.root == root
            && previous.record.moment.is_some()
        {
            let known: HashMap<&str, &str> = previous
                .record
                .files
                .iter()
                .map(|file| (file.path.as_str(), file.digest.as_str()))
                .collect();
            let changed = sources
                .iter()
                .filter(|source| known.get(source.path.as_str()) != Some(&source.digest.as_str()))
                .count();
            if changed >= self.long_rebuild_files {
                let done = Arc::new(AtomicBool::new(false));
                let (finished, directory, folder) =
                    (Arc::clone(&done), self.directory.clone(), root.clone());
                let batch = self.build_batch_files;
                let spawned = thread::Builder::new()
                    .name("oko-rebuild".into())
                    .spawn(move || {
                        // A cache of its own, which reads the saved index,
                        // indexes what changed and saves it.
                        let mut cache = WorkspaceCache::disabled();
                        cache.enabled = true;
                        cache.directory = directory;
                        cache.build_batch_files = batch;
                        let _ = cache.load(&folder);
                        finished.store(true, Ordering::Relaxed);
                    });
                if let Ok(thread) = spawned {
                    self.rebuilding = Some(Rebuild {
                        root: root.clone(),
                        changed,
                        done,
                        thread: Some(thread),
                    });
                    timings.status = "stale".into();
                    timings.rebuilding_files = Some(changed);
                    timings.reused_files = previous.record.files.len();
                    timings.total_ms = elapsed_ms(started);
                    return Ok(CachedWorkspace {
                        snapshot: Arc::clone(&previous.snapshot),
                        timings,
                    });
                }
            }
        }
        let previous = self.previous.take().filter(|p| p.record.root == root);
        let mut loaded_disk = false;
        // The saved index could not be read: it is replaced, not added to.
        let mut damaged = false;
        let mut old_snapshot = None;
        let mut record = if self.enabled {
            if let Some(previous) = previous {
                old_snapshot = Some(previous.snapshot);
                Some(previous.record)
            } else if let Some(loaded) = captured.disk {
                match loaded {
                    Ok(record) => {
                        loaded_disk = true;
                        Some(record)
                    }
                    Err(error) => {
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_none_or(|error| error.kind() != std::io::ErrorKind::NotFound)
                        {
                            timings.fallback_reason = Some(format!("Cache load: {error}"));
                            // Held by another process just now: not damage.
                            damaged = !store::is_busy(&error);
                        }
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        if damaged && let Some(path) = &cache_path {
            store::remove(path);
        }
        // An index that is made anew is read by a new reader.
        if damaged && let Some(path) = &cache_path {
            let anew = Opened::new(path, &root);
            self.saved = Some(anew.clone());
            opened = Some(anew);
        }
        let texts = opened.as_ref().map(|opened| Arc::clone(&opened.texts));
        // The state of the saved index the records at hand are of: what a
        // write must find it in.
        let expected = record.as_ref().and_then(|record| record.moment);
        let unchanged_disk = loaded_disk
            && record
                .as_ref()
                .is_some_and(|r| same_manifest(&r.files, &sources));
        let had_record = record.is_some();
        // A file whose bytes did not change keeps the chunks the previous
        // snapshot built from them: no second copy of its text is kept to
        // rebuild them from. Text those chunks read back from the saved
        // index comes along, unless that has grown to a lot.
        let forget = texts
            .as_ref()
            .is_some_and(|texts| texts.kept_bytes() > self.kept_text_limit);
        let old_chunks = old_snapshot
            .filter(|_| !self.distrust_saved)
            .and_then(|snapshot| {
                chunks_by_file(
                    snapshot,
                    record.as_ref().map_or(&[], |r| r.files.as_slice()),
                    forget,
                )
            });
        // A fresh process has no chunks in memory. The saved index it read
        // its records from holds the text of each of them: their chunks are
        // made without reading it.
        let saved = texts
            .as_ref()
            .filter(|_| loaded_disk && !self.distrust_saved);
        let mut old_files: HashMap<String, (CachedFile, Option<Kept>)> = record
            .take()
            .into_iter()
            .flat_map(|r| r.files)
            .zip(
                old_chunks
                    .into_iter()
                    .flatten()
                    .map(Some)
                    .chain(std::iter::repeat_with(|| None)),
            )
            .map(|(file, chunks)| {
                let kept = chunks.map(Kept::Chunks).or_else(|| {
                    saved
                        .filter(|_| matches!(file.record, Record::Saved(..)))
                        .map(|texts| Kept::Saved(search::SavedFile::new(texts, &file.digest)))
                });
                (file.path.clone(), (file, kept))
            })
            .collect();
        let held = |source: &search::WorkspaceFile| {
            old_files
                .get(&source.path)
                .is_some_and(|(file, kept)| kept.is_some() && file.digest == source.digest)
        };
        if sources
            .iter()
            .any(|source| source.retained && !held(source))
        {
            // Nothing holds the content of a file that was not read: the
            // snapshot in memory is gone (an earlier load failed part-way),
            // or the saved index has no text for it.
            drop(old_files);
            return self.load_from_files(&root);
        }
        // What to save as each file's stamp. One too fresh to tell a later
        // write apart is left out, as is one that was not taken: that file
        // is read again next time.
        let captured_at = std::time::SystemTime::now();
        let stamps: HashMap<String, Vec<u8>> = if cache_path.is_some() {
            sources
                .iter()
                .filter_map(|source| {
                    let stamp = source
                        .stamp
                        .as_ref()
                        .filter(|stamp| stamp.can_reuse(captured_at))?;
                    Some((source.path.clone(), postcard::to_allocvec(stamp).ok()?))
                })
                .collect()
        } else {
            HashMap::new()
        };
        let workers = preparation_workers(sources.len());
        let present: HashSet<String> = sources.iter().map(|s| s.path.clone()).collect();
        let jobs: Vec<PrepareJob> = sources
            .into_iter()
            .map(|source| match old_files.remove(&source.path) {
                Some((cached, kept)) => (source, Some(cached), kept),
                None => (source, None, None),
            })
            .collect();
        // Release deleted files before assembling the corpus.
        drop(old_files);
        let pack = match cache_path {
            None => PackText::No,
            Some(_) if self.distrust_saved => PackText::Every,
            Some(_) => PackText::Rebuilt,
        };
        // The saved index is brought in line: with nothing new this only
        // compares the saved digests and stamps with the present ones.
        // Rankings then read its word lists, and chunks their text.
        let mut writing = match (&cache_path, &opened) {
            (Some(path), Some(_)) => {
                match Writing::begin(path, &root, expected, self.fold_side_file_bytes) {
                    Ok(writing) => Some(writing),
                    Err(error) => {
                        drop(jobs);
                        return self.without_saved_index(&root, format!("Cache save: {error}"));
                    }
                }
            }
            _ => None,
        };
        // Rows of files that are gone are dropped with the first batch.
        let mut removed = writing
            .as_ref()
            .map(|writing| writing.absent(&present))
            .unwrap_or_default();
        drop(present);
        // Facts a search unpacked stay unpacked; once that is a lot, the
        // files start over with none.
        let forget_facts = opened
            .as_ref()
            .is_some_and(|opened| opened.facts.kept_bytes() > self.kept_facts_limit);
        let mut chunks: Vec<Chunk> = Vec::new();
        let mut files: Vec<CachedFile> = Vec::with_capacity(jobs.len());
        let mut moment = None;
        let (mut preparing, mut saving) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
        // Files are prepared and saved a batch at a time: what a file needs
        // while it is prepared (its text, twice over, and its word tables)
        // is let go once its rows are saved, so a large folder never has all
        // of that in memory at once. A file that only carries over what it
        // had is no work and does not count towards a batch.
        let mut jobs = jobs.into_iter().peekable();
        loop {
            let mut batch = Vec::new();
            let mut work = 0;
            while work < self.build_batch_files.max(1)
                && let Some(job) = jobs.next()
            {
                let carried = matches!(
                    &job,
                    (source, Some(cached), Some(_)) if cached.digest == source.digest
                );
                work += usize::from(!carried);
                batch.push(job);
            }
            let started = Instant::now();
            let Some(prepared_files) = prepare_files(batch, workers, pack)? else {
                // The saved text of a file that was not read could not be used.
                return self.load_from_files(&root);
            };
            let (first_file, mut first_chunk) = (files.len(), chunks.len());
            // The packed text of the files read now, for their saved rows.
            let mut packed: HashMap<String, store::StoredText> = HashMap::new();
            for prepared in prepared_files {
                if let Some(text) = prepared.text {
                    packed.insert(prepared.file.path.clone(), text);
                }
                timings.reused_files += usize::from(prepared.reused);
                timings.rebuilt_files += usize::from(!prepared.reused);
                chunks.extend(prepared.chunks);
                files.push(prepared.file);
            }
            preparing += started.elapsed();
            if let (Some(writing), Some(opened)) = (&mut writing, &opened) {
                let started = Instant::now();
                let batch = &mut files[first_file..];
                let written = match write_snapshot(writing, batch, &removed, packed, &stamps) {
                    Ok(written) if written.unsaved.is_empty() => written,
                    Err(error) if error.is::<store::Moved>() => return Err(error),
                    unusable => {
                        drop((chunks, files, jobs));
                        return self.without_saved_index(
                            &root,
                            match unusable {
                                Err(error) => format!("Cache save: {error}"),
                                Ok(_) => "Cache save: a file's text was not at hand".into(),
                            },
                        );
                    }
                };
                removed.clear();
                writing.fold_if_large();
                let mut kept = written.kept;
                for file in batch {
                    if let Some((id, meta)) = kept.remove(&file.path) {
                        file.record = Record::Saved(id, meta);
                        // Its facts went into the saved index with its row.
                        file.navigation = Arc::new(PackedFacts::left_in(
                            &opened.facts,
                            file.navigation.saved().0,
                            &file.path,
                            &file.digest,
                        ));
                    } else if forget_facts {
                        file.navigation = Arc::new(file.navigation.forgotten());
                    }
                    // A chunk whose text went into the saved index, or was
                    // there already, lets go of its copy.
                    let count = file.record.chunk_count();
                    let run = &mut chunks[first_chunk..first_chunk + count];
                    first_chunk += count;
                    if run.iter().all(|chunk| chunk.text.saved_file().is_none()) && !run.is_empty()
                    {
                        let from = search::SavedFile::new(&opened.texts, &file.digest);
                        for chunk in run {
                            if let Some(text) =
                                search::Text::saved(&from, chunk.start_line, chunk.end_line)
                            {
                                chunk.text = text;
                            }
                        }
                    }
                }
                moment = Some(written.moment);
                saving += started.elapsed();
            }
            if jobs.peek().is_none() {
                break;
            }
        }
        timings.prepare_ms = preparing.as_millis().try_into().unwrap_or(u64::MAX);
        timings.save_ms = saving.as_millis().try_into().unwrap_or(u64::MAX);
        if let Some(writing) = writing
            && writing.finish().is_ok_and(|size| size > MAX_SNAPSHOT_BYTES)
        {
            timings.fallback_reason =
                Some("Cache save: Snapshot exceeds the cache size limit".into());
        }
        timings.status = if !self.enabled {
            "disabled"
        } else if unchanged_disk && timings.rebuilt_files == 0 {
            "disk"
        } else if had_record {
            "refresh"
        } else {
            "cold"
        }
        .into();
        let ranker = if let (Some(at), Some(opened)) = (moment, &opened) {
            let aggregate_started = Instant::now();
            let lists: Arc<dyn search::Lists> = Arc::new(ListsAt {
                index: Arc::clone(&opened.index),
                at,
            });
            let index = search::StoredIndex::new(
                lists,
                files.iter().filter_map(|file| match &file.record {
                    Record::Saved(id, meta) => Some((*id, Arc::clone(meta))),
                    Record::Held(_) => None,
                }),
            )?;
            if index.chunk_count() != chunks.len() {
                bail!("The saved index does not hold every file's record");
            }
            timings.aggregate_reused = unchanged_disk && timings.rebuilt_files == 0;
            timings.aggregate_ms = elapsed_ms(aggregate_started);
            *opened
                .index
                .read_at
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(at);
            search::Ranker::Stored(Arc::new(index))
        } else {
            let aggregate_started = Instant::now();
            // Corpus-wide counts are cheap to rebuild from the records, so
            // they are not saved.
            let held = |files: &[CachedFile]| -> Result<search::Tables> {
                let records: Vec<&PreparedFile> = files
                    .iter()
                    .map(|file| match &file.record {
                        Record::Held(record) => Ok(record),
                        Record::Saved(..) => bail!("A file's record is not in memory"),
                    })
                    .collect::<Result<_>>()?;
                search::Tables::from_files(&chunks, records)
            };
            let tables = match held(&files) {
                Ok(tables) => tables,
                Err(error) => {
                    // Even an unexpected cache incompatibility must not break a
                    // search that can be computed from the captured source.
                    timings.fallback_reason = Some(format!("Cache assembly: {error}"));
                    let mut preparer = search::FilePreparer::default();
                    for (file, file_chunks) in files
                        .iter_mut()
                        .zip(chunks.chunk_by(|a, b| a.path == b.path))
                    {
                        file.record = Record::Held(preparer.prepare_file(file_chunks));
                    }
                    timings.rebuilt_files = files.len();
                    timings.reused_files = 0;
                    held(&files)?
                }
            };
            timings.aggregate_ms = elapsed_ms(aggregate_started);
            search::Ranker::Held(Arc::new(tables))
        };
        let navigation_started = Instant::now();
        let navigation = NavigationIndex::new_packed(
            files
                .iter()
                .map(|file| (file.path.as_str(), Arc::clone(&file.navigation))),
        );
        timings.navigation_ms = elapsed_ms(navigation_started);
        let record = DiskSnapshot {
            root,
            files,
            moment,
        };
        let chunks: Arc<[Chunk]> = chunks.into();
        let words = match &ranker {
            search::Ranker::Held(_) => search::WordNumbers::Process,
            search::Ranker::Stored(index) => search::WordNumbers::Stored(Arc::clone(index)),
        };
        let ranges =
            search::register_file_ranges(&chunks, record.files.iter().map(names_of), words);
        let snapshot = Arc::new(WorkspaceSnapshot {
            prepared: PreparedCorpus::assembled(Arc::clone(&chunks), ranker),
            chunks,
            navigation: Arc::new(navigation),
            coverage,
            links: Arc::new(OnceLock::new()),
            ranges,
        });
        if self.enabled {
            self.previous = Some(MemorySnapshot {
                record,
                snapshot: Arc::clone(&snapshot),
            });
        }
        timings.total_ms = elapsed_ms(started);
        Ok(CachedWorkspace { snapshot, timings })
    }

    /// Start the load over without the saved index, which could not be
    /// written: everything is held in memory, for a while.
    fn without_saved_index(&mut self, root: &Path, reason: String) -> Result<CachedWorkspace> {
        self.memory_only = Some(Instant::now());
        // A load that already reads every file only has to start over.
        let mut loaded = if self.distrust_saved {
            self.saved = None;
            self.load_once(root)?
        } else {
            self.load_from_files(root)?
        };
        loaded.timings.fallback_reason = Some(reason);
        Ok(loaded)
    }

    /// Start the load over and read every file: what was remembered or saved
    /// of the files that were not read could not be used.
    fn load_from_files(&mut self, root: &Path) -> Result<CachedWorkspace> {
        if self.distrust_saved {
            bail!("Captured files are missing their content");
        }
        if let Some(watcher) = self.watching.as_mut() {
            watcher.forget_contents();
        }
        // Chunks of the snapshot in memory may read from the saved index.
        self.previous = None;
        self.saved = None;
        self.distrust_saved = true;
        let loaded = self.load(root);
        self.distrust_saved = false;
        loaded
    }

    fn cache_path(&self, root: &Path) -> Option<PathBuf> {
        let directory = resolve_cache_directory(self.directory.as_ref()?).ok()?;
        // Non-Unicode roots work in memory; avoid lossy namespace collisions on disk.
        let root = root.to_str()?;
        let namespace = Sha256::digest(root.as_bytes());
        Some(directory.join(format!("v{FORMAT_VERSION}-{namespace:x}.db")))
    }
}

struct CapturedWorkspace {
    capture: watch::CapturedSources,
    disk: Option<Result<DiskSnapshot>>,
    scan_ms: u64,
    load_ms: u64,
    overlapped: bool,
}

/// The files a saved index holds, as an earlier process captured them: path,
/// content digest and stamp, without text. Only files whose stamp was saved.
fn saved_sources(path: &Path, root: &Path) -> Vec<search::WorkspaceFile> {
    let Ok(Some(store)) = store::Store::open(path, FORMAT_VERSION, root) else {
        return Vec::new();
    };
    store
        .saved_files()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(path, saved)| {
            let stamp = postcard::from_bytes(&saved.stamp?).ok()?;
            Some(search::WorkspaceFile {
                path,
                text: Arc::from(""),
                digest: saved.digest,
                text_digest: [0; 32],
                stamp: Some(stamp),
                retained: true,
            })
        })
        .collect()
}

fn scan_and_load_snapshot(
    root: &Path,
    path: Option<&Path>,
    mut watcher: Option<&mut watch::WorkspaceWatch>,
    trust_saved: bool,
    facts: Option<&Arc<SavedFacts>>,
) -> Result<CapturedWorkspace> {
    // A fresh process starts from the stamps saved with the index, so only
    // files that changed since are read. Without a watcher, one that only
    // compares stands in for this capture; it also notes the stamps of the
    // files it reads, for the next process to start from.
    let mut once = None;
    if let Some(path) = path {
        let saved = if trust_saved {
            saved_sources(path, root)
        } else {
            Vec::new()
        };
        match &mut watcher {
            Some(watcher) => watcher.seed(saved),
            None => {
                let mut comparing = watch::WorkspaceWatch::without_events(root);
                comparing.seed(saved);
                once = Some(comparing);
            }
        }
    }
    let watcher = watcher.or(once.as_mut());
    let capture = || match watcher {
        Some(watcher) => watcher.capture(),
        None => watch::capture_full(root),
    };
    let Some(path) = path else {
        let started = Instant::now();
        return Ok(CapturedWorkspace {
            capture: capture()?,
            disk: None,
            scan_ms: elapsed_ms(started),
            load_ms: 0,
            overlapped: false,
        });
    };
    thread::scope(|scope| {
        let load = || {
            let started = Instant::now();
            let read = match facts {
                Some(facts) => read_snapshot(path, root, facts),
                None => Err(anyhow::anyhow!("No reader for the saved index")),
            };
            (read, elapsed_ms(started))
        };
        let loader = thread::Builder::new().spawn_scoped(scope, load);
        let started = Instant::now();
        let sources = capture();
        let scan_ms = elapsed_ms(started);
        // Always join, even if discovery failed. Disk errors remain cache misses
        // while the original discovery error remains authoritative.
        let (disk, load_ms, overlapped) = match loader {
            Ok(loader) => {
                let (disk, load_ms) = loader
                    .join()
                    .unwrap_or_else(|_| (Err(anyhow::anyhow!("Cache loader failed")), 0));
                (disk, load_ms, true)
            }
            Err(_) => {
                let (disk, load_ms) = load();
                (disk, load_ms, false)
            }
        };
        Ok(CapturedWorkspace {
            capture: sources?,
            disk: Some(disk),
            scan_ms,
            load_ms,
            overlapped,
        })
    })
}

/// What is at hand of a file's content from before this capture.
enum Kept {
    /// The chunks the previous snapshot in memory held for it.
    Chunks(Vec<Chunk>),
    /// Its text is in the saved index, with the record it was saved with.
    Saved(Arc<search::SavedFile>),
}

/// The saved index of one folder, opened when first read, and whether a
/// read of it let anyone down.
struct SavedIndex {
    path: PathBuf,
    root: PathBuf,
    store: Mutex<Option<store::Store>>,
    failed: AtomicBool,
    /// A read failed because another process held the saved index: nothing
    /// is wrong with the index itself.
    busy: AtomicBool,
    /// The state of the saved index that the latest snapshot here was made
    /// at: what this process reads it as.
    read_at: Mutex<Option<store::Moment>>,
}
impl SavedIndex {
    fn with<T>(&self, read: impl FnOnce(&mut store::Store) -> Result<T>) -> Result<T> {
        let result = (|| {
            let mut store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
            if store.is_none() {
                *store = store::Store::open(&self.path, FORMAT_VERSION, &self.root)?;
            }
            read(store.as_mut().context("The saved index is gone")?)
        })();
        if result.as_ref().is_err_and(store::is_busy) {
            self.busy.store(true, Ordering::Relaxed);
        }
        result
    }
    fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }
    /// A read of it failed only because another process held it.
    fn was_busy(&self) -> bool {
        self.busy.load(Ordering::Relaxed)
    }
    /// Delete the saved index: it holds something that cannot be read back,
    /// so any process that starts later builds it again from the files. It
    /// stays if it has changed since it was read here, by another process
    /// or by a rebuild of this one: then what could not be read was an
    /// earlier state's, which is let go after a while, and nothing is wrong
    /// with the saved index as it is now. It stays, too, when the read
    /// failed because another process held it: that is no damage, and the
    /// other process may be in the middle of building it.
    fn remove(&self) {
        if self.was_busy() {
            return;
        }
        let mut store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        let read_at = *self.read_at.lock().unwrap_or_else(PoisonError::into_inner);
        let now = store::Store::open(&self.path, FORMAT_VERSION, &self.root)
            .and_then(|opened| opened.map(|store| store.moment()).transpose());
        *store = None;
        match (now, read_at) {
            (Err(error), _) if store::is_busy(&error) => return,
            (Ok(Some(now)), Some(read_at)) if now != read_at => return,
            _ => {}
        }
        store::remove(&self.path);
    }
}

/// The open saved index with what reads text back from it.
#[derive(Clone)]
struct Opened {
    path: PathBuf,
    index: Arc<SavedIndex>,
    texts: Arc<search::SavedTexts>,
    facts: Arc<SavedFacts>,
}
impl Opened {
    /// Text is found by content digest, unpacked and checked against the
    /// checksum saved with it. Text that cannot be read back takes the whole
    /// saved index with it.
    fn new(path: &Path, root: &Path) -> Self {
        let index = Arc::new(SavedIndex {
            path: path.to_owned(),
            root: root.to_owned(),
            store: Mutex::new(None),
            failed: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            read_at: Mutex::new(None),
        });
        let (reading, removing) = (Arc::clone(&index), Arc::clone(&index));
        let texts = search::SavedTexts::new(
            move |digest| {
                let saved = reading
                    .with(|store| store.text(digest))?
                    .context("The saved index has no text for this content")?;
                let text = unpack_text(&saved.packed)?;
                if <[u8; 32]>::from(Sha256::digest(text.as_bytes())) != saved.sum {
                    bail!("Saved text is damaged");
                }
                Ok(text)
            },
            move |_| removing.remove(),
        );
        let (reading, removing) = (Arc::clone(&index), Arc::clone(&index));
        let facts = SavedFacts::new(
            move |path, digest| reading.with(|store| store.facts(path, digest)),
            move || {
                removing.remove();
                if !removing.failed.swap(true, Ordering::Relaxed) {
                    search::note_unreadable();
                }
            },
        );
        Self {
            path: path.to_owned(),
            index,
            texts,
            facts,
        }
    }
}

/// The word lists of the saved index as they were at one moment of it.
struct ListsAt {
    index: Arc<SavedIndex>,
    at: store::Moment,
}
impl search::Lists for ListsAt {
    fn lists(&self, wanted: &[(u32, search::Kind)]) -> Result<Vec<Vec<u8>>> {
        let wanted: Vec<(u32, u8)> = wanted
            .iter()
            .map(|&(word, kind)| (word, kind.number()))
            .collect();
        self.index.with(|store| store.lists(self.at, &wanted))
    }
    fn numbers(&self, words: &[&str]) -> Result<Vec<Option<u32>>> {
        self.index.with(|store| store.known_words(words))
    }
    fn names(&self, numbers: &[u32]) -> Result<Vec<String>> {
        self.index.with(|store| store.words(numbers))
    }
    fn fail(&self) {
        if !self.index.failed.swap(true, Ordering::Relaxed) {
            search::note_unreadable();
        }
    }
}

/// A captured file, its record from before, and what is kept of its content.
type PrepareJob = (search::WorkspaceFile, Option<CachedFile>, Option<Kept>);

/// A snapshot's chunks split by file, in the order of `files`. The text is
/// moved when nothing else still reads the snapshot, and copied otherwise.
/// `None`: the chunks do not line up with `files`.
fn chunks_by_file(
    snapshot: Arc<WorkspaceSnapshot>,
    files: &[CachedFile],
    forget: bool,
) -> Option<Vec<Vec<Chunk>>> {
    let total: usize = files.iter().map(|file| file.record.chunk_count()).sum();
    if total != snapshot.chunks.len() {
        return None;
    }
    if forget {
        // Text read back from the saved index stays with the old snapshot.
        let mut all = search::without_kept_text(&snapshot.chunks);
        drop(snapshot);
        return split_by_file(&mut all, files);
    }
    let mut all: Vec<Chunk> = match Arc::try_unwrap(snapshot) {
        Ok(WorkspaceSnapshot {
            mut chunks,
            prepared,
            ranges,
            ..
        }) => {
            // The array is about to be emptied: forget where its files sat.
            drop(ranges);
            // The ranking tables share the chunk array; let go of them first.
            drop(prepared);
            match Arc::get_mut(&mut chunks) {
                Some(owned) => owned
                    .iter_mut()
                    .map(|chunk| Chunk {
                        path: std::mem::take(&mut chunk.path),
                        text: std::mem::take(&mut chunk.text),
                        ..*chunk
                    })
                    .collect(),
                None => chunks.to_vec(),
            }
        }
        Err(shared) => shared.chunks.to_vec(),
    };
    split_by_file(&mut all, files)
}
/// `all` cut into each file's chunks, in the order of `files`.
fn split_by_file(all: &mut Vec<Chunk>, files: &[CachedFile]) -> Option<Vec<Vec<Chunk>>> {
    let mut by_file = Vec::with_capacity(files.len());
    for file in files.iter().rev() {
        let chunks = all.split_off(all.len() - file.record.chunk_count());
        if chunks.iter().any(|chunk| chunk.path != file.path) {
            return None;
        }
        by_file.push(chunks);
    }
    by_file.reverse();
    Some(by_file)
}
struct PreparedSource {
    file: CachedFile,
    chunks: Vec<Chunk>,
    reused: bool,
    /// The captured text, packed for the saved index: only for a record
    /// built now, and only when there is a saved index to put it in.
    text: Option<store::StoredText>,
}

/// Which files' text to pack for the saved index while preparing.
#[derive(Clone, Copy, PartialEq)]
enum PackText {
    /// There is no saved index.
    No,
    /// Files whose record is built now: the others' rows hold their text.
    Rebuilt,
    /// Every file read: the saved text could not be used and is replaced.
    Every,
}

/// A file's text as the saved index holds it.
fn pack_text(text: &str) -> Vec<u8> {
    lz4_flex::compress_prepend_size(text.as_bytes())
}
/// The text `pack_text` packed.
fn unpack_text(packed: &[u8]) -> Result<String> {
    Ok(String::from_utf8(lz4_flex::decompress_size_prepended(
        packed,
    )?)?)
}

fn preparation_workers(files: usize) -> usize {
    if files < 64 {
        1
    } else {
        thread::available_parallelism().map_or(1, |count| count.get().min(4))
    }
}

/// `None`: the file was not read now and what was kept of it cannot be
/// used. The caller starts over and reads every file.
fn prepare_source(
    job: PrepareJob,
    preparer: &mut search::FilePreparer,
    navigator: &mut NavigationPreparer,
    pack: PackText,
) -> Option<PreparedSource> {
    let (source, cached, kept) = job;
    // The same bytes as the file the previous snapshot held: its record and
    // its chunks are this file's, with nothing to read or hash again.
    let cached = match (cached, kept) {
        (Some(file), Some(kept)) if file.digest == source.digest => {
            let chunks = match kept {
                Kept::Chunks(chunks) => Some(chunks),
                // The record was saved with this text, and read back whole.
                Kept::Saved(saved) => match &file.record {
                    Record::Held(record) => record.saved_chunks(&saved),
                    Record::Saved(_, kept) => kept.saved_chunks(&source.path, &saved),
                },
            };
            match chunks {
                Some(chunks) => {
                    return Some(PreparedSource {
                        file: CachedFile {
                            path: source.path,
                            digest: source.digest,
                            record: file.record,
                            navigation: file.navigation,
                        },
                        chunks,
                        reused: true,
                        text: None,
                    });
                }
                // The file was read too: prepare it from its own text below.
                None => Some(file),
            }
        }
        (cached, _) => cached,
    };
    if source.retained {
        // The file was not read, and nothing usable was kept of it.
        return None;
    }
    let cached = cached
        .filter(|file| {
            file.digest == source.digest
                && file
                    .navigation
                    .matches_captured_source(source.text.len(), &source.text_digest)
        })
        .and_then(|file| match file.record {
            Record::Held(record) => record
                .restore_chunks(&source.path, &source.text)
                .map(|chunks| (record, file.navigation, chunks)),
            // Its record is in the saved index, which is not being trusted.
            Record::Saved(..) => None,
        });
    let (prepared, navigation, chunks, reused) = if let Some((record, navigation, chunks)) = cached
    {
        (record, navigation, chunks, true)
    } else if search::is_big_source(&source.path, &source.text) {
        // Over the lexical cap: the parser decides what is worth indexing.
        let navigation = navigator.prepare(&source.path, &source.text);
        let chunks = search::chunk_definitions(&source.path, &source.text, &navigation.definitions);
        (
            preparer.prepare_definition_chunks(&source.path, &chunks),
            Arc::new(PackedFacts::pack(&navigation)),
            chunks,
            false,
        )
    } else {
        // Parsed files are chunked along their definitions; the rest by lines.
        let navigation = navigator.prepare(&source.path, &source.text);
        let chunks = if navigation.has_definitions() {
            search::chunk_by_definitions(&source.path, &source.text, &navigation.definitions)
        } else {
            search::chunk_text(&source.path, &source.text)
        };
        (
            preparer.prepare_file(&chunks),
            Arc::new(PackedFacts::pack(&navigation)),
            chunks,
            false,
        )
    };
    Some(PreparedSource {
        text: (pack == PackText::Every || (pack == PackText::Rebuilt && !reused)).then(|| {
            store::StoredText {
                packed: pack_text(&source.text),
                // The digest of the text as captured, which is what is packed.
                sum: source.text_digest,
            }
        }),
        file: CachedFile {
            path: source.path,
            digest: source.digest,
            record: Record::Held(prepared),
            navigation,
        },
        chunks,
        reused,
    })
}

fn prepare_files(
    jobs: Vec<PrepareJob>,
    workers: usize,
    pack: PackText,
) -> Result<Option<Vec<PreparedSource>>> {
    if workers <= 1 || jobs.len() < 2 {
        let mut preparer = search::FilePreparer::default();
        let mut navigator = NavigationPreparer::default();
        return Ok(jobs
            .into_iter()
            .map(|job| prepare_source(job, &mut preparer, &mut navigator, pack))
            .collect());
    }
    let next = Mutex::new(jobs.into_iter().enumerate());
    let work = || -> Result<Vec<(usize, Option<PreparedSource>)>> {
        // Stemming maps are private to workers. Only already captured jobs
        // cross threads; preparation never reads the filesystem again.
        let mut preparer = search::FilePreparer::default();
        let mut navigator = NavigationPreparer::default();
        let mut completed = Vec::new();
        loop {
            let job = next
                .lock()
                .map_err(|_| anyhow::anyhow!("Preparation queue failed"))?
                .next();
            let Some((index, job)) = job else {
                break;
            };
            completed.push((
                index,
                prepare_source(job, &mut preparer, &mut navigator, pack),
            ));
        }
        Ok(completed)
    };
    thread::scope(|scope| {
        // The caller is one worker. Failed spawns simply leave more jobs for
        // it and the successfully started workers; no work can be lost.
        let handles: Vec<_> = (1..workers.min(4))
            .filter_map(|_| thread::Builder::new().spawn_scoped(scope, work).ok())
            .collect();
        let mut completed = Vec::new();
        let mut first_error = None;
        let mut collect = |result: Result<Vec<(usize, Option<PreparedSource>)>>| match result {
            Ok(batch) => completed.extend(batch),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        };
        collect(work());
        for handle in handles {
            collect(
                handle
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("Preparation worker failed"))),
            );
        }
        // Join every worker before propagating any failure. Otherwise scoped
        // auto-joining could re-panic while unwinding an earlier worker error.
        if let Some(error) = first_error {
            return Err(error);
        }
        completed.sort_unstable_by_key(|(index, _)| *index);
        Ok(completed
            .into_iter()
            .map(|(_, prepared)| prepared)
            .collect())
    })
}

// Resolve existing symlink ancestors even before the cache directory exists.
// This also prevents an override beneath the search root from indexing itself.
fn resolve_cache_directory(path: &Path) -> std::io::Result<PathBuf> {
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let Some(name) = path.file_name() else {
                return Err(error);
            };
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            Ok(resolve_cache_directory(parent)?.join(name))
        }
        Err(error) => Err(error),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}
fn same_manifest(files: &[CachedFile], sources: &[search::WorkspaceFile]) -> bool {
    files.len() == sources.len()
        && files
            .iter()
            .zip(sources)
            .all(|(cached, source)| cached.path == source.path && cached.digest == source.digest)
}

fn read_snapshot(path: &Path, root: &Path, facts: &Arc<SavedFacts>) -> Result<DiskSnapshot> {
    // A missing file is an ordinary first run; its error kind says so.
    if fs::metadata(path)?.len() > MAX_SNAPSHOT_BYTES {
        bail!("Snapshot exceeds the cache size limit");
    }
    let mut store = store::Store::open(path, FORMAT_VERSION, root)?
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
    let saved = store.load()?;
    drop(store);
    let mut files = Vec::with_capacity(saved.files.len());
    for stored in saved.files {
        // The record itself stays in the saved index, with its word lists.
        let (kept, remaining): (search::FileMeta, _) = postcard::take_from_bytes(&stored.kept)?;
        if !remaining.is_empty() {
            bail!("Trailing bytes in a cache snapshot record");
        }
        if kept.largest_word() > saved.words {
            bail!("Cache snapshot words do not cover its records");
        }
        files.push(CachedFile {
            record: Record::Saved(stored.id, Arc::new(kept)),
            // The facts stay packed until a search looks into the file.
            // The facts stay in the saved index until a search looks into
            // the file.
            navigation: Arc::new(PackedFacts::left_in(
                facts,
                &stored.summary,
                &stored.path,
                &stored.digest,
            )),
            path: stored.path,
            digest: stored.digest,
        });
    }
    files.sort_by(|a, b| search::compare_text(&a.path, &b.path));
    if files
        .windows(2)
        .any(|pair| search::compare_text(&pair[0].path, &pair[1].path) != std::cmp::Ordering::Less)
    {
        bail!("Cache snapshot has duplicate paths");
    }
    Ok(DiskSnapshot {
        root: root.to_owned(),
        files,
        moment: Some(saved.moment),
    })
}

/// Which word lists a file is in, as the saved index keeps it with the
/// file's row to take the file out of them again: a checksum, then every
/// (word, kind).
fn seal_lists(postings: &search::Postings) -> Result<Vec<u8>> {
    let lists: Vec<(u32, u8)> = postings
        .entries
        .iter()
        .map(|(word, kind, _)| (*word, kind.number()))
        .collect();
    let body = postcard::to_allocvec(&lists)?;
    let mut sealed = Sha256::digest(&body).to_vec();
    sealed.extend_from_slice(&body);
    Ok(sealed)
}
/// The (word, kind) lists `seal_lists` sealed.
fn sealed_lists(sealed: &[u8]) -> Result<Vec<(u32, u8)>> {
    let (sum, body) = sealed
        .split_at_checked(32)
        .context("A saved record is cut short")?;
    if sum != Sha256::digest(body).as_slice() {
        bail!("A saved record is damaged");
    }
    let (lists, remaining): (Vec<(u32, u8)>, _) = postcard::take_from_bytes(body)?;
    if !remaining.is_empty() {
        bail!("Trailing bytes in a saved record");
    }
    Ok(lists)
}

/// One file's row for the saved index, and what stays in memory of its
/// record. `renumber` gives the saved index's number of each word.
fn stored_row(
    file: &CachedFile,
    record: &PreparedFile,
    renumber: &[u32],
    text: Option<store::StoredText>,
    stamp: Option<Vec<u8>>,
) -> Result<(store::StoredFile, Arc<search::FileMeta>)> {
    let record = record
        .renumbered(renumber)
        .context("A record holds a word without a number")?;
    let meta = record.meta().context("A record is too large to save")?;
    let postings = record.postings();
    let row = store::StoredFile {
        id: 0,
        path: file.path.clone(),
        digest: file.digest.clone(),
        record: seal_lists(&postings)?,
        kept: postcard::to_allocvec(&meta)?,
        summary: file.navigation.saved().0.to_vec(),
        facts: file.navigation.saved().1.to_vec(),
        postings: postings
            .entries
            .into_iter()
            .map(|(word, kind, range)| (word, kind.number(), range))
            .collect(),
        posting_bytes: postings.bytes,
        text,
        stamp,
    };
    Ok((row, Arc::new(meta)))
}

/// The saved index while a load brings it in line with the files, a batch
/// of them at a time.
struct Writing {
    path: PathBuf,
    store: store::Store,
    /// What was saved for each path when the writing began.
    saved: HashMap<String, store::SavedFile>,
    /// The state the saved index must be in for the next batch: the one the
    /// records at hand were read at, then the one each batch leaves.
    expected: Option<store::Moment>,
    /// The index was empty when the writing began.
    first: bool,
    /// The size of the side file at which a first build folds it in.
    fold_bytes: u64,
}
impl Writing {
    fn begin(
        path: &Path,
        root: &Path,
        expected: Option<store::Moment>,
        fold_bytes: u64,
    ) -> Result<Self> {
        let store = store::Store::create(path, FORMAT_VERSION, root)?;
        Ok(Self {
            path: path.to_owned(),
            saved: store.saved_files()?,
            store,
            expected,
            first: false,
            fold_bytes,
        })
    }

    /// The saved index's side file.
    fn side_file(&self) -> PathBuf {
        let mut side = self.path.as_os_str().to_owned();
        side.push("-wal");
        side.into()
    }

    /// After a batch of a first build: fold the side file into the main
    /// file once it is large. Any other writing is folded in as it goes.
    fn fold_if_large(&self) {
        if self.first
            && fs::metadata(self.side_file()).is_ok_and(|side| side.len() >= self.fold_bytes)
        {
            self.store.fold();
        }
    }

    /// The rows of files that are saved and not among `present`.
    fn absent(&self, present: &HashSet<String>) -> Vec<String> {
        self.saved
            .keys()
            .filter(|path| !present.contains(*path))
            .cloned()
            .collect()
    }

    /// Close the saved index and return its size in bytes.
    fn finish(self) -> Result<u64> {
        let size = self.store.size_bytes();
        if self.first {
            // The whole index was written: the last step of saving it does
            // not keep the first search waiting.
            // (If no thread can be had, the index is closed here and now.)
            let store = self.store;
            let _ = thread::Builder::new()
                .name("oko-save".into())
                .spawn(move || store.settle());
        } else {
            drop(self.store);
        }
        remove_stale_versions(&self.path);
        // Even an oversized index stays in place while chunks read from it.
        size
    }
}

/// Bring the saved index in line with one batch of `files`. Only what
/// differs is written: the files whose record is held here, which are those
/// built now, with their word lists; the rows of `removed` paths are dropped,
/// their word lists with them. `packed` holds the packed text of the files
/// read now, by path. `store::Moved` when the saved index is not in the state
/// the other files' records were read at.
fn write_snapshot(
    writing: &mut Writing,
    files: &[CachedFile],
    removed: &[String],
    mut packed: HashMap<String, store::StoredText>,
    stamps: &HashMap<String, Vec<u8>>,
) -> Result<Written> {
    let expected = writing.expected;
    let Writing { store, saved, .. } = writing;
    let changed: Vec<(&CachedFile, &PreparedFile)> = files
        .iter()
        .filter_map(|file| match &file.record {
            Record::Held(record) => Some((file, record)),
            Record::Saved(..) => None,
        })
        .collect();
    // A row that stays takes the file's present stamp when that is known and
    // differs: a file touched without a change is then not read on every
    // start. With no stamp to go by the saved one stays; it belongs to this
    // content, and if the file's stamp has moved on the file is read again.
    let restamped: Vec<(&str, &str, Option<&[u8]>)> = files
        .iter()
        .filter(|file| matches!(file.record, Record::Saved(..)))
        .filter_map(|file| {
            let stamp = stamps.get(&file.path)?;
            let row = saved.get(&file.path)?;
            (row.digest == file.digest && row.stamp.as_ref() != Some(stamp)).then_some((
                file.path.as_str(),
                file.digest.as_str(),
                Some(stamp.as_slice()),
            ))
        })
        .collect();
    let removed: Vec<&str> = removed.iter().map(String::as_str).collect();
    let mut written = Written {
        unsaved: HashSet::new(),
        moment: store.moment()?,
        kept: HashMap::new(),
    };
    if changed.is_empty() && removed.is_empty() && restamped.is_empty() {
        let unchanged = match expected {
            Some(expected) => expected == written.moment,
            None => written.moment.generation == 0,
        };
        if !unchanged {
            return Err(store::Moved.into());
        }
    } else {
        // The words of the changed records, under the saved index's numbers.
        let words = search::used_words(changed.iter().map(|(_, record)| *record));
        let texts: Vec<&str> = words.iter().map(|(_, word)| word.as_str()).collect();
        let numbers = store.word_numbers(&texts)?;
        let mut renumber = vec![u32::MAX; words.last().map_or(0, |(id, _)| *id as usize + 1)];
        for ((id, _), number) in words.iter().zip(numbers) {
            renumber[*id as usize] = number;
        }
        let mut kept: HashMap<String, Arc<search::FileMeta>> = HashMap::new();
        // Each file with the text and stamp for its row.
        type Job<'a> = (
            &'a CachedFile,
            &'a PreparedFile,
            Option<store::StoredText>,
            Option<Vec<u8>>,
        );
        let jobs: Vec<Job<'_>> = changed
            .iter()
            .map(|(file, record)| {
                (
                    *file,
                    *record,
                    packed.remove(&file.path),
                    stamps.get(&file.path).cloned(),
                )
            })
            .collect();
        let workers = preparation_workers(jobs.len());
        let renumber = &renumber;
        // The saved index takes each row before the next is made, so the
        // rows of a first build are never all in memory. With many files
        // they are made on other threads, a few ahead of the writing.
        let jobs = Mutex::new(jobs.into_iter());
        let jobs = &jobs;
        let replaced = thread::scope(|scope| -> Result<store::Replaced> {
            let next = move || {
                jobs.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .next()
                    .map(|(file, record, text, stamp)| {
                        stored_row(file, record, renumber, text, stamp)
                    })
            };
            let (sender, made) = std::sync::mpsc::sync_channel(64);
            let started = (1..workers)
                .filter(|_| {
                    let sender = sender.clone();
                    thread::Builder::new()
                        .spawn_scoped(scope, move || {
                            while let Some(row) = next() {
                                if sender.send(row).is_err() {
                                    break;
                                }
                            }
                        })
                        .is_ok()
                })
                .count();
            drop(sender);
            // This thread makes rows only when no other does.
            let mut rows = std::iter::from_fn(|| {
                if started > 0 {
                    made.recv().ok()
                } else {
                    next()
                }
            })
            .map(|row| {
                let (row, meta) = row?;
                kept.insert(row.path.clone(), meta);
                Ok(row)
            });
            let replaced = store.replace(expected, &removed, &mut rows, &restamped, &sealed_lists);
            // Lets the other threads end if the writing stopped early.
            drop(rows);
            drop(made);
            replaced
        })?;
        written.moment = replaced.moment;
        writing.first |= replaced.first;
        written.unsaved.extend(replaced.unsaved);
        for (path, id) in replaced.ids {
            if let Some(meta) = kept.remove(&path) {
                written.kept.insert(path, (id, meta));
            }
        }
    }
    writing.expected = Some(written.moment);
    Ok(written)
}

/// What `write_snapshot` did.
struct Written {
    /// Files without a saved row: their text was not at hand and the saved
    /// index does not hold it.
    unsaved: HashSet<String>,
    /// The state the saved index is in now.
    moment: store::Moment,
    /// The number of each file saved, and what stays in memory of its record.
    kept: HashMap<String, (u32, Arc<search::FileMeta>)>,
}

/// Delete this root's snapshots written by other format versions. Each format
/// has its own file name, so a version bump would otherwise leave the old
/// snapshot on disk for good.
fn remove_stale_versions(path: &Path) {
    /// (format version, namespace) of `v<digits>-<namespace>[.<anything>]`.
    fn parts(name: &str) -> Option<(&str, &str)> {
        let (version, rest) = name.strip_prefix('v')?.split_once('-')?;
        (!version.is_empty() && version.bytes().all(|b| b.is_ascii_digit()))
            .then(|| (version, rest.split('.').next().unwrap_or(rest)))
    }
    let Some(current) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(parts)
    else {
        return;
    };
    let Some(directory) = path.parent() else {
        return;
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        // The same folder under another format: the old single-file snapshot,
        // or an older saved index with its side files.
        let stale = name
            .to_str()
            .and_then(parts)
            .is_some_and(|(version, namespace)| namespace == current.1 && version != current.0);
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the parsers extract from one small file per language, pinned to
    /// the cache format. A visitor or chunking change alters it: bump
    /// `FORMAT_VERSION` so old caches are rebuilt, then update the digest.
    #[test]
    fn extracted_facts_are_pinned_to_the_cache_format() {
        let samples = [
            (
                "a.py",
                "class A:\n    def run(self):\n        return 1\n\nLIMIT = 3\n",
            ),
            (
                "a.go",
                "package a\n\nconst (\n\tX = 1\n\tY = 2\n)\n\nfunc (s *S) Run() {}\n",
            ),
            (
                "a.rs",
                "pub struct S;\nimpl S {\n    pub fn run(&self) {}\n}\npub const MAX: u8 = 1;\n",
            ),
            (
                "a.rb",
                "module M\n  class A\n    def run; end\n  end\nend\n",
            ),
            (
                "A.java",
                "public class A {\n  public static final int X = 1;\n  public void run() {}\n}\n",
            ),
            ("A.kt", "class A {\n    val x = 1\n    fun run() {}\n}\n"),
            (
                "a.ts",
                "export function run(): number {\n  return 1;\n}\nexport class A {}\n",
            ),
        ];
        let mut preparer = crate::navigation::NavigationPreparer::default();
        let mut digest = Sha256::new();
        for (path, text) in samples {
            let facts = preparer.prepare(path, text);
            digest.update(serde_json::to_vec(&facts.definitions).unwrap());
            for chunk in crate::search::chunk_text(path, text) {
                digest.update(format!(
                    "{}:{}-{}\n",
                    chunk.path, chunk.start_line, chunk.end_line
                ));
            }
        }
        let digest: String = digest
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            (FORMAT_VERSION, digest.as_str()),
            (
                18,
                "260335f39ee130ca268fb5c79f9bb4e2ff271ad40efb6ac2778d0e7dfbf7329d"
            ),
            "extracted facts changed: bump FORMAT_VERSION, then update the pinned digest"
        );
    }

    fn fixture() -> (tempfile::TempDir, tempfile::TempDir, WorkspaceCache) {
        let root = tempfile::tempdir().unwrap();
        let disk = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("store.rs"),
            "fn store_record() { persist(); }\n",
        )
        .unwrap();
        let mut cache = WorkspaceCache::with_directory(disk.path().to_path_buf());
        cache.load(root.path()).unwrap();
        (root, disk, cache)
    }

    #[test]
    fn text_read_back_from_the_saved_index_is_let_go_once_it_is_a_lot() {
        let (root, disk, _) = fixture();
        fs::write(root.path().join("other.rs"), "fn other() {}\n").unwrap();
        let texts_of = |snapshot: &WorkspaceSnapshot| -> Vec<String> {
            snapshot
                .chunks()
                .iter()
                .map(|c| c.text.to_string())
                .collect()
        };
        let expected = vec![
            "fn other() {}".to_owned(),
            "fn store_record() { persist(); }".to_owned(),
        ];
        let mut cache = WorkspaceCache::with_directory(disk.path().to_path_buf());
        cache.kept_text_limit = 0;
        // Built from the files, or restarted: no text stays in memory.
        let first = cache.load(root.path()).unwrap().snapshot;
        let texts = Arc::clone(&cache.saved.as_ref().unwrap().texts);
        assert!(first.chunks().iter().all(|c| c.text.saved_file().is_some()));
        assert_eq!(texts.kept_bytes(), 0);
        assert_eq!(texts_of(&first), expected);
        let kept = texts.kept_bytes();
        assert!(kept > 0);
        assert_eq!(first.kept_text_bytes(), kept);
        // Past the limit, the next search starts on a snapshot without it.
        // The one that read it keeps reading it.
        let second = cache.load(root.path()).unwrap();
        assert_eq!(second.timings.status, "memory");
        assert!(!Arc::ptr_eq(&first, &second.snapshot));
        assert_eq!(second.snapshot.kept_text_bytes(), 0);
        assert_eq!(texts.kept_bytes(), kept);
        assert_eq!(texts_of(&first), expected);
        drop(first);
        assert_eq!(texts.kept_bytes(), 0);
        assert_eq!(texts_of(&second.snapshot), expected);
        assert_eq!(
            second.snapshot.rank("store record"),
            search::rank_lexically(
                &search::workspace_chunks(root.path()).unwrap(),
                "store record"
            )
        );
        assert!(
            search::chunks_with_token(second.snapshot.chunks(), "persist")
                .is_some_and(|runs| runs.len() == 1)
        );
        // Which file may define a name is known from the records alone.
        let read = texts.kept_bytes();
        let defining = |names: &[&str]| -> Vec<String> {
            search::chunks_defining_any(second.snapshot.chunks(), names.iter().copied())
                .expect("recorded")
                .iter()
                .filter(|(_, declares)| *declares)
                .map(|(run, _)| run[0].path.clone())
                .collect()
        };
        assert_eq!(defining(&["store_record", "persist"]), ["store.rs"]);
        assert_eq!(
            defining(&["other", "store_record"]),
            ["other.rs", "store.rs"]
        );
        assert!(defining(&["persist"]).is_empty());
        assert_eq!(texts.kept_bytes(), read);
        // A changed file: the unchanged one's text is not carried over either.
        fs::write(root.path().join("other.rs"), "fn another() {}\n").unwrap();
        let third = cache.load(root.path()).unwrap();
        assert_eq!(third.timings.rebuilt_files, 1);
        drop(second);
        assert_eq!(texts.kept_bytes(), 0);
        assert_eq!(
            texts_of(&third.snapshot),
            ["fn another() {}", "fn store_record() { persist(); }"]
        );
        // Under the limit it is carried over.
        cache.kept_text_limit = usize::MAX;
        fs::write(root.path().join("other.rs"), "fn again() {}\n").unwrap();
        let fourth = cache.load(root.path()).unwrap();
        drop(third);
        assert!(texts.kept_bytes() > 0);
        assert_eq!(
            texts_of(&fourth.snapshot),
            ["fn again() {}", "fn store_record() { persist(); }"]
        );
        assert!(!texts.failed());
    }

    #[test]
    fn a_large_change_is_indexed_apart_while_searches_get_the_index_from_before() {
        for watching in [false, true] {
            large_change_indexed_apart(watching);
        }
    }
    fn large_change_indexed_apart(watching: bool) {
        let root = tempfile::tempdir().unwrap();
        let disk = tempfile::tempdir().unwrap();
        for index in 0..6 {
            fs::write(
                root.path().join(format!("file{index}.rs")),
                format!("fn before_{index}() {{ store_record(); }}\n"),
            )
            .unwrap();
        }
        let reference = |question: &str| {
            search::rank_lexically(&search::workspace_chunks(root.path()).unwrap(), question)
        };
        let mut cache =
            WorkspaceCache::with_directory(disk.path().to_path_buf()).answering_while_rebuilding();
        if !watching {
            cache = cache.without_watching();
        }
        cache.long_rebuild_files = 3;
        cache.build_batch_files = 2;
        let first = cache.load(root.path()).unwrap();
        let before = reference("store record before");
        assert_eq!(first.snapshot.rank("store record before"), before);
        // A small change is indexed by the search that finds it.
        fs::write(root.path().join("file0.rs"), "fn small_change() {}\n").unwrap();
        let small = cache.load(root.path()).unwrap();
        assert_eq!(small.timings.status, "refresh", "watching: {watching}");
        assert_eq!(small.timings.rebuilding_files, None);
        let before = reference("store record before");
        // A large one is not: the search gets what there was, and is told.
        for index in 1..5 {
            fs::write(
                root.path().join(format!("file{index}.rs")),
                format!("fn after_{index}() {{ store_record(); }}\n"),
            )
            .unwrap();
        }
        let stale = cache.load(root.path()).unwrap();
        assert_eq!(stale.timings.status, "stale");
        assert_eq!(stale.timings.rebuilding_files, Some(4));
        assert!(Arc::ptr_eq(&stale.snapshot, &small.snapshot));
        assert_eq!(stale.snapshot.rank("store record before"), before);
        assert_eq!(
            stale.snapshot.chunks()[1].text,
            "fn before_1() { store_record(); }"
        );
        // Once the change is indexed, the next search has it, with nothing
        // left to prepare; the old snapshot still reads what it started with.
        cache.rebuilding.as_mut().unwrap().wait();
        let fresh = cache.load(root.path()).unwrap();
        assert_eq!(fresh.timings.rebuilding_files, None);
        assert_eq!(fresh.timings.rebuilt_files, 0);
        assert!(cache.rebuilding.is_none());
        assert_eq!(
            fresh.snapshot.rank("store record after"),
            reference("store record after")
        );
        assert_eq!(
            fresh.snapshot.chunks()[1].text,
            "fn after_1() { store_record(); }"
        );
        assert_eq!(stale.snapshot.rank("store record before"), before);
        assert_eq!(
            stale.snapshot.chunks()[2].text,
            "fn before_2() { store_record(); }"
        );
        assert!(!cache.saved.as_ref().unwrap().texts.failed());
        // And it is the snapshot in memory again.
        let again = cache.load(root.path()).unwrap();
        assert!(Arc::ptr_eq(&again.snapshot, &fresh.snapshot));
    }

    #[test]
    fn two_caches_that_build_the_same_new_index_both_answer() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..48 {
            fs::write(
                root.path().join(format!("file{index:02}.rs")),
                format!("fn store_record_{index}() {{ persist(); }}\n"),
            )
            .unwrap();
        }
        // Files that are not new: a cache that watches the folder remembers
        // them by their stamps once it has read them.
        thread::sleep(Duration::from_millis(2100));
        for _ in 0..4 {
            let disk = tempfile::tempdir().unwrap();
            // As two servers started on a folder that has no saved index:
            // each writes it a batch at a time, and finds the other at it.
            let load = || {
                let mut cache = WorkspaceCache::with_directory(disk.path().to_path_buf());
                cache.build_batch_files = 3;
                cache.other_writer_quiet = Duration::from_millis(150);
                cache
                    .load(root.path())
                    .map(|loaded| loaded.snapshot.chunks().len())
            };
            let loads: Vec<Result<usize>> = thread::scope(|scope| {
                let handles = [scope.spawn(load), scope.spawn(load)];
                handles
                    .into_iter()
                    .map(|handle| handle.join().unwrap())
                    .collect()
            });
            for loaded in loads {
                assert_eq!(loaded.unwrap(), 48);
            }
            // Between them they left the whole index saved.
            let after = WorkspaceCache::with_directory(disk.path().to_path_buf())
                .without_watching()
                .load(root.path())
                .unwrap();
            assert_eq!(
                (after.timings.status.as_str(), after.timings.rebuilt_files),
                ("disk", 0)
            );
            assert_eq!(after.snapshot.chunks().len(), 48);
        }
    }

    #[test]
    fn a_saved_index_held_by_another_process_is_not_deleted() {
        let (root, disk, cache) = fixture();
        let root_path = root.path().canonicalize().unwrap();
        let path = cache.cache_path(&root_path).unwrap();
        drop(cache);
        let mut cache = WorkspaceCache::with_directory(disk.path().to_path_buf());
        let loaded = cache.load(root.path()).unwrap();
        assert_eq!(loaded.timings.status, "disk");
        let saved = cache.saved.as_ref().unwrap().clone();
        // A read that found the index held by another process: the reader
        // is let down, the index is not at fault and stays.
        saved.index.busy.store(true, Ordering::Relaxed);
        saved.index.failed.store(true, Ordering::Relaxed);
        saved.index.remove();
        assert!(path.exists());
        // The next load reads it again, and builds nothing.
        let again = cache.load(root.path()).unwrap();
        assert_eq!(
            (again.timings.status.as_str(), again.timings.rebuilt_files),
            ("disk", 0)
        );
        assert!(path.exists());
        let fresh = cache.saved.as_ref().unwrap();
        assert!(!fresh.index.failed() && !fresh.index.was_busy());
        assert_eq!(
            again.snapshot.chunks()[0].text,
            "fn store_record() { persist(); }"
        );
        // Without that, the same failure is damage: the index goes.
        fresh.index.failed.store(true, Ordering::Relaxed);
        fresh.index.remove();
        assert!(!path.exists());
    }

    #[test]
    fn a_rebuild_that_left_the_change_unindexed_is_not_started_again() {
        let root = tempfile::tempdir().unwrap();
        let disk = tempfile::tempdir().unwrap();
        for index in 0..6 {
            fs::write(
                root.path().join(format!("file{index}.rs")),
                format!("fn before_{index}() {{ store_record(); }}\n"),
            )
            .unwrap();
        }
        let mut cache = WorkspaceCache::with_directory(disk.path().to_path_buf())
            .answering_while_rebuilding()
            .without_watching();
        cache.long_rebuild_files = 3;
        cache.load(root.path()).unwrap();
        for index in 1..5 {
            fs::write(
                root.path().join(format!("file{index}.rs")),
                format!("fn after_{index}() {{ store_record(); }}\n"),
            )
            .unwrap();
        }
        // An indexing of that change which ended without saving anything,
        // as one that failed does.
        cache.rebuilding = Some(Rebuild {
            root: root.path().canonicalize().unwrap(),
            changed: 4,
            done: Arc::new(AtomicBool::new(true)),
            thread: None,
        });
        let loaded = cache.load(root.path()).unwrap();
        assert!(cache.rebuilding.is_none());
        assert_eq!(loaded.timings.rebuilding_files, None);
        assert_ne!(loaded.timings.status, "stale");
        assert_eq!(
            loaded.snapshot.chunks()[1].text,
            "fn after_1() { store_record(); }"
        );
        // A later large change is indexed apart again.
        for index in 1..5 {
            fs::write(
                root.path().join(format!("file{index}.rs")),
                format!("fn later_{index}() {{ store_record(); }}\n"),
            )
            .unwrap();
        }
        let stale = cache.load(root.path()).unwrap();
        assert_eq!(stale.timings.status, "stale");
        cache.rebuilding.as_mut().unwrap().wait();
    }

    #[test]
    fn a_build_in_small_batches_gives_what_one_build_gives() {
        let root = tempfile::tempdir().unwrap();
        let disk = tempfile::tempdir().unwrap();
        for index in 0..11 {
            fs::write(
                root.path().join(format!("file{index:02}.rs")),
                format!(
                    "fn store_record_{index}() {{ persist_{}(); }}\n// record {index}\n",
                    index % 3
                ),
            )
            .unwrap();
        }
        let questions = ["store record", "persist", "file07", "record 4"];
        let reference = |root: &Path| -> Vec<Vec<Chunk>> {
            let chunks = search::workspace_chunks(root).unwrap();
            questions
                .iter()
                .map(|question| search::rank_lexically(&chunks, question))
                .collect()
        };
        let ranked = |snapshot: &WorkspaceSnapshot| -> Vec<Vec<Chunk>> {
            questions
                .iter()
                .map(|question| snapshot.rank(question))
                .collect()
        };
        let mut cache = WorkspaceCache::with_directory(disk.path().to_path_buf());
        cache.build_batch_files = 3;
        let built = cache.load(root.path()).unwrap();
        assert_eq!(built.timings.rebuilt_files, 11);
        assert_eq!(ranked(&built.snapshot), reference(root.path()));
        // Four batches, each its own step of the saved index.
        let moment = cache.previous.as_ref().unwrap().record.moment.unwrap();
        assert_eq!(moment.generation, 4);
        assert!(
            built
                .snapshot
                .chunks()
                .iter()
                .all(|chunk| chunk.text.saved_file().is_some())
        );
        // Many files change, one goes, one comes: again in batches.
        for index in [1, 2, 5, 6, 7, 9] {
            fs::write(
                root.path().join(format!("file{index:02}.rs")),
                format!("fn changed_{index}() {{ store_record_0(); }}\n"),
            )
            .unwrap();
        }
        fs::remove_file(root.path().join("file03.rs")).unwrap();
        fs::write(root.path().join("new.rs"), "fn store_record_new() {}\n").unwrap();
        let changed = cache.load(root.path()).unwrap();
        assert_eq!(changed.timings.rebuilt_files, 7);
        assert_eq!(changed.timings.reused_files, 4);
        assert_eq!(ranked(&changed.snapshot), reference(root.path()));
        assert_eq!(
            built.snapshot.navigation().lookup("store_record_3").len(),
            1,
            "the snapshot from before still knows the file that went"
        );
        assert!(
            changed
                .snapshot
                .navigation()
                .lookup("store_record_3")
                .is_empty()
        );
        // A new process finds all of it saved.
        let again = WorkspaceCache::with_directory(disk.path().to_path_buf())
            .load(root.path())
            .unwrap();
        assert_eq!(again.timings.status, "disk");
        assert_eq!(again.timings.rebuilt_files, 0);
        assert_eq!(ranked(&again.snapshot), reference(root.path()));
        assert_eq!(
            again
                .snapshot
                .chunks()
                .iter()
                .map(|chunk| chunk.text.to_string())
                .collect::<Vec<_>>(),
            search::workspace_chunks(root.path())
                .unwrap()
                .iter()
                .map(|chunk| chunk.text.to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn facts_are_read_when_a_file_is_looked_into_and_let_go_once_they_are_a_lot() {
        let (root, disk, _) = fixture();
        fs::write(root.path().join("other.rs"), "fn other() {}\n").unwrap();
        let names = |snapshot: &WorkspaceSnapshot, path: &str| -> Vec<String> {
            snapshot
                .navigation()
                .definitions(path)
                .iter()
                .map(|definition| definition.name.clone())
                .collect()
        };
        let mut cache = WorkspaceCache::with_directory(disk.path().to_path_buf());
        cache.kept_facts_limit = 0;
        // Built now or read from the saved index: no file's facts are held.
        let first = cache.load(root.path()).unwrap().snapshot;
        let facts = Arc::clone(&cache.saved.as_ref().unwrap().facts);
        assert_eq!(facts.kept_bytes(), 0);
        // Names are found without them.
        assert_eq!(first.navigation().lookup("store_record").len(), 1);
        assert_eq!(facts.kept_bytes(), 0);
        assert_eq!(names(&first, "store.rs"), ["store_record"]);
        let kept = facts.kept_bytes();
        assert!(kept > 0);
        assert_eq!(names(&first, "other.rs"), ["other"]);
        assert!(facts.kept_bytes() > kept);
        // Past the limit the next search starts without them; the one that
        // unpacked them keeps them.
        let second = cache.load(root.path()).unwrap();
        assert_eq!(second.timings.status, "memory");
        assert!(!Arc::ptr_eq(&first, &second.snapshot));
        assert_eq!(names(&first, "store.rs"), ["store_record"]);
        drop(first);
        assert_eq!(facts.kept_bytes(), 0);
        assert_eq!(names(&second.snapshot, "other.rs"), ["other"]);
        assert_eq!(second.snapshot.navigation().lookup("other").len(), 1);
        assert!(
            search::chunks_with_token(second.snapshot.chunks(), "persist")
                .is_some_and(|runs| runs.len() == 1)
        );
        // A changed file: the others start without theirs too.
        fs::write(root.path().join("other.rs"), "fn another() {}\n").unwrap();
        let third = cache.load(root.path()).unwrap();
        assert_eq!(third.timings.rebuilt_files, 1);
        drop(second);
        assert_eq!(facts.kept_bytes(), 0);
        assert_eq!(names(&third.snapshot, "other.rs"), ["another"]);
        assert_eq!(names(&third.snapshot, "store.rs"), ["store_record"]);
    }

    #[test]
    fn a_definition_under_an_empty_name_keeps_its_files_facts() {
        let (root, disk, cache) = fixture();
        let root_path = root.path().canonicalize().unwrap();
        let path = cache.cache_path(&root_path).unwrap();
        drop(cache);
        // A method under the key "", as old selector engines have.
        fs::write(
            root.path().join("selector.js"),
            "var Expr = {\n  relative: {\n    \"\": function (checkSet, part) {\n      return part;\n    }\n  }\n};\nfunction find(selector) {\n  return selector;\n}\n",
        )
        .unwrap();
        // Built now, then read from the saved index by another process.
        for status in ["refresh", "disk"] {
            let mut cache = WorkspaceCache::with_directory(disk.path().to_path_buf());
            let loaded = cache.load(root.path()).unwrap();
            assert_eq!(loaded.timings.status, status);
            let names: Vec<String> = loaded
                .snapshot
                .navigation()
                .definitions("selector.js")
                .iter()
                .map(|definition| definition.name.clone())
                .collect();
            assert!(
                names.contains(&String::new()) && names.contains(&"find".to_owned()),
                "{names:?}"
            );
            let saved = cache.saved.as_ref().unwrap();
            assert!(!saved.index.failed() && !saved.texts.failed());
            let again = cache.load(root.path()).unwrap();
            assert_eq!(
                (again.timings.status.as_str(), again.timings.rebuilt_files),
                ("memory", 0)
            );
            assert!(path.exists());
        }
    }

    #[test]
    fn facts_saved_not_well_formed_read_as_none_and_the_index_stays() {
        let (root, disk, cache) = fixture();
        let root_path = root.path().canonicalize().unwrap();
        let path = cache.cache_path(&root_path).unwrap();
        drop(cache);
        // Facts that do not unpack, under a checksum that is theirs: they
        // were saved so. That is not damage to the saved index.
        let data = [0u8];
        raw(&path)
            .execute(
                "UPDATE facts SET data = ?1, sum = ?2",
                (data.as_slice(), Sha256::digest(data).as_slice()),
            )
            .unwrap();
        let mut restart = WorkspaceCache::with_directory(disk.path().to_path_buf());
        let loaded = restart.load(root.path()).unwrap();
        assert_eq!(loaded.timings.status, "disk");
        assert!(
            loaded
                .snapshot
                .navigation()
                .definitions("store.rs")
                .is_empty()
        );
        let saved = restart.saved.as_ref().unwrap();
        assert!(!saved.index.failed() && !saved.texts.failed());
        let again = restart.load(root.path()).unwrap();
        assert_eq!(
            (again.timings.status.as_str(), again.timings.rebuilt_files),
            ("memory", 0)
        );
        assert!(path.exists());
    }

    #[test]
    fn damaged_facts_read_as_none_and_the_index_is_built_again() {
        let (root, disk, cache) = fixture();
        let root_path = root.path().canonicalize().unwrap();
        let path = cache.cache_path(&root_path).unwrap();
        drop(cache);
        raw(&path)
            .execute("UPDATE facts SET data = x'00'", [])
            .unwrap();
        let mut restart = WorkspaceCache::with_directory(disk.path().to_path_buf());
        let loaded = restart.load(root.path()).unwrap();
        assert_eq!(loaded.timings.status, "disk");
        let failures = search::text_failures();
        assert!(
            loaded
                .snapshot
                .navigation()
                .definitions("store.rs")
                .is_empty()
        );
        assert!(search::text_failures() > failures);
        let rebuilt = restart.load(root.path()).unwrap();
        assert_eq!(rebuilt.timings.rebuilt_files, 1);
        assert_eq!(
            rebuilt.snapshot.navigation().definitions("store.rs")[0].name,
            "store_record"
        );
        let again = WorkspaceCache::with_directory(disk.path().to_path_buf())
            .load(root.path())
            .unwrap();
        assert_eq!(again.timings.status, "disk");
        assert_eq!(
            again.snapshot.navigation().definitions("store.rs")[0].name,
            "store_record"
        );
    }

    #[test]
    fn a_search_still_running_reads_the_text_it_started_with_after_a_change() {
        let (root, disk, _) = fixture();
        let mut cache = WorkspaceCache::with_directory(disk.path().to_path_buf());
        let before = cache.load(root.path()).unwrap().snapshot;
        assert!(before.chunks()[0].text.saved_file().is_some());
        let ranked_before = search::rank_lexically(
            &search::workspace_chunks(root.path()).unwrap(),
            "store record",
        );
        assert!(!ranked_before.is_empty());
        // The file changes and another search loads it, here and in another
        // process, before the first has looked at the text.
        fs::write(root.path().join("store.rs"), "fn changed() {}\n").unwrap();
        let after = cache.load(root.path()).unwrap().snapshot;
        let elsewhere = WorkspaceCache::with_directory(disk.path().to_path_buf())
            .load(root.path())
            .unwrap()
            .snapshot;
        assert_eq!(before.chunks()[0].text, "fn store_record() { persist(); }");
        assert_eq!(after.chunks()[0].text, "fn changed() {}");
        assert_eq!(elsewhere.chunks()[0].text, "fn changed() {}");
        // So are the facts of the file, read only now.
        let names = |snapshot: &WorkspaceSnapshot| -> Vec<String> {
            snapshot
                .navigation()
                .definitions("store.rs")
                .iter()
                .map(|definition| definition.name.clone())
                .collect()
        };
        assert_eq!(names(&before), ["store_record"]);
        assert_eq!(names(&after), ["changed"]);
        assert_eq!(names(&elsewhere), ["changed"]);
        // Its word lists too are those of the files as it captured them.
        let failures = search::text_failures();
        assert_eq!(before.rank("store record"), ranked_before);
        let ranked_after = search::rank_lexically(
            &search::workspace_chunks(root.path()).unwrap(),
            "store record",
        );
        assert_ne!(ranked_after, ranked_before);
        assert_eq!(after.rank("store record"), ranked_after);
        assert_eq!(after.rank("changed").len(), 1);
        assert_eq!(elsewhere.rank("changed"), after.rank("changed"));
        assert_eq!(search::text_failures(), failures);
        assert!(!cache.saved.as_ref().unwrap().texts.failed());
    }

    #[test]
    fn writing_a_snapshot_removes_this_roots_older_format_versions() {
        let root = tempfile::tempdir().unwrap();
        let disk = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.rs"), "fn a() {}\n").unwrap();
        let mut cache = WorkspaceCache::with_directory(disk.path().to_owned());
        let current = cache
            .cache_path(&root.path().canonicalize().unwrap())
            .unwrap();
        let name = current.file_name().unwrap().to_str().unwrap().to_owned();
        let suffix = name.split_once('-').unwrap().1.to_owned();
        let stale = disk.path().join(format!("v4-{suffix}"));
        let namespace = suffix.split('.').next().unwrap();
        // The single-file snapshot of earlier releases, and a side file.
        let old_blob = disk.path().join(format!("v8-{namespace}.bin"));
        let old_side = disk.path().join(format!("v4-{suffix}-wal"));
        let other_root = disk.path().join("v4-0000.bin");
        let unrelated = disk.path().join(format!("x4-{suffix}"));
        for path in [&stale, &old_blob, &old_side, &other_root, &unrelated] {
            fs::write(path, b"old").unwrap();
        }
        cache.load(root.path()).unwrap();
        assert!(current.exists());
        assert!(!stale.exists(), "the same root's older version is removed");
        assert!(!old_blob.exists(), "whatever its file extension");
        assert!(!old_side.exists(), "with its side files");
        assert!(other_root.exists(), "other roots are untouched");
        assert!(unrelated.exists(), "only v<digits>- files are considered");
    }

    #[test]
    fn implementation_ranking_matches_cold_memory_disk_and_disabled_cache() {
        let root = tempfile::tempdir().unwrap();
        let disk = tempfile::tempdir().unwrap();
        for index in 0..35 {
            fs::write(
                root.path().join(format!("guide{index}.md")),
                "select tenant destination\n",
            )
            .unwrap();
        }
        fs::write(
            root.path().join("handler.ts"),
            "export function choose() {\n  return tenant.destination;\n}\n",
        )
        .unwrap();
        let mut cache = WorkspaceCache::with_directory(disk.path().to_owned());
        let cold = cache.load(root.path()).unwrap();
        let question = "select tenant destination";
        let expected = search::rank_lexically_with_intent(
            cold.snapshot.chunks(),
            question,
            RankingIntent::Implementation,
        );
        assert!(expected.iter().any(|chunk| chunk.path == "handler.ts"));
        assert_eq!(
            cold.snapshot
                .rank_with_intent(question, RankingIntent::Implementation),
            expected
        );
        let memory = cache.load(root.path()).unwrap();
        let loaded = WorkspaceCache::with_directory(disk.path().to_owned())
            .load(root.path())
            .unwrap();
        let disabled = WorkspaceCache::disabled().load(root.path()).unwrap();
        assert_eq!(memory.timings.status, "memory");
        assert_eq!(loaded.timings.status, "disk");
        assert!(loaded.timings.aggregate_reused);
        for snapshot in [&memory.snapshot, &loaded.snapshot, &disabled.snapshot] {
            assert_eq!(
                snapshot.rank_with_intent(question, RankingIntent::Implementation),
                expected
            );
        }
    }

    /// Where a loaded index's memory goes, for a real repository.
    ///
    ///   OKO_STATS_ROOT=/path/to/repo cargo test --release --lib memory_by_part -- --ignored --nocapture
    ///
    /// Counts what each part holds and sizes it by its types and string
    /// lengths plus 16 bytes per heap block: an estimate, not a measurement.
    #[test]
    #[ignore]
    fn memory_by_part() {
        use std::mem::size_of;
        const BLOCK: usize = 16;
        let root = std::env::var("OKO_STATS_ROOT").expect("OKO_STATS_ROOT");
        let disk = tempfile::tempdir().unwrap();
        let mut cache = WorkspaceCache::with_directory(disk.path().to_owned()).without_watching();
        let loaded = cache.load(Path::new(&root)).unwrap();
        let record = &cache.previous.as_ref().unwrap().record;
        let chunks = loaded.snapshot.chunks();
        let text: usize = chunks.iter().map(|c| c.text.kept_bytes() + BLOCK).sum();
        let chunk_paths: usize = chunks.iter().map(|c| c.path.capacity() + BLOCK).sum();
        let chunk_structs = std::mem::size_of_val(chunks);
        let (mut definitions, mut references, mut imports) = (0usize, 0usize, 0usize);
        let (mut definition_bytes, mut reference_bytes, mut import_bytes) =
            (0usize, 0usize, 0usize);
        let mut packed_bytes = 0usize;
        let mut summary_bytes = 0usize;
        for file in &record.files {
            let (summary, packed) = file.navigation.saved();
            packed_bytes += summary.len() + packed.len();
            summary_bytes += summary.len();
            let facts = file.navigation.facts();
            definitions += facts.definitions.len();
            references += facts.references.len();
            imports += facts.imports.len();
            definition_bytes += facts.definitions.capacity()
                * size_of::<crate::navigation::Definition>()
                + facts
                    .definitions
                    .iter()
                    .map(|d| d.name.capacity() + d.qualified.capacity() + 2 * BLOCK)
                    .sum::<usize>();
            reference_bytes += facts.references.capacity()
                * size_of::<crate::navigation::Reference>()
                + facts
                    .references
                    .iter()
                    .map(|r| r.name.capacity() + BLOCK)
                    .sum::<usize>();
            import_bytes += facts.imports.capacity() * size_of::<crate::navigation::Import>()
                + facts
                    .imports
                    .iter()
                    .map(|i| {
                        i.local.capacity()
                            + i.imported.capacity()
                            + i.specifier.capacity()
                            + 3 * BLOCK
                    })
                    .sum::<usize>();
        }
        let prepared =
            search::memory_of(record.files.iter().filter_map(|file| match &file.record {
                Record::Held(record) => Some(record),
                Record::Saved(..) => None,
            }));
        let mb = |bytes: usize| (bytes as f64 / 1e6 * 10.0).round() / 10.0;
        println!(
            "MEMORY {}",
            serde_json::json!({
                "root": root, "files": record.files.len(), "chunks": chunks.len(),
                "chunkTextMb": mb(text), "chunkPathsMb": mb(chunk_paths), "chunkStructsMb": mb(chunk_structs),
                "definitions": definitions, "definitionsMb": mb(definition_bytes),
                "references": references, "referencesMb": mb(reference_bytes),
                "referenceStructBytes": size_of::<crate::navigation::Reference>(),
                "imports": imports, "importsMb": mb(import_bytes),
                "packedFactsMb": mb(packed_bytes),
                "packedSummariesMb": mb(summary_bytes),
                "wordTables": prepared,
            })
        );
    }

    /// The heap bytes each part of a restarted index holds, measured by
    /// letting the parts go one at a time:
    ///   OKO_STATS_ROOT=/path/to/repo cargo test --release --lib live_memory_by_part -- --ignored --nocapture --test-threads 1
    #[test]
    #[ignore]
    fn live_memory_by_part() {
        let root = std::env::var("OKO_STATS_ROOT").expect("OKO_STATS_ROOT");
        let disk = tempfile::tempdir().unwrap();
        let live = crate::live_heap::bytes;
        let mb = |bytes: usize| (bytes as f64 / 1e6 * 10.0).round() / 10.0;
        let empty = live();
        WorkspaceCache::with_directory(disk.path().to_owned())
            .without_watching()
            .load(Path::new(&root))
            .unwrap();
        let after_build = live();
        let mut cache = WorkspaceCache::with_directory(disk.path().to_owned()).without_watching();
        let loaded = cache.load(Path::new(&root)).unwrap();
        let restarted = live();
        let previous = cache.previous.take().unwrap();
        drop(loaded);
        let mut at = live();
        let mut parts = serde_json::Map::new();
        let mut freed = |name: &str, parts: &mut serde_json::Map<String, serde_json::Value>| {
            let now = live();
            parts.insert(name.into(), serde_json::json!(mb(at.saturating_sub(now))));
            at = now;
        };
        let WorkspaceSnapshot {
            chunks,
            prepared,
            navigation,
            links,
            ranges,
            coverage,
        } = Arc::try_unwrap(previous.snapshot).ok().expect("one owner");
        drop((links, coverage));
        drop(prepared);
        freed("rankingTablesMb", &mut parts);
        drop(ranges);
        freed("fileRangesMb", &mut parts);
        drop(navigation);
        freed("navigationIndexMb", &mut parts);
        drop(chunks);
        freed("chunksMb", &mut parts);
        let mut records = previous.record.files;
        for file in &mut records {
            file.navigation = Arc::new(PackedFacts::pack(&Default::default()));
        }
        freed("packedFactsMb", &mut parts);
        let paths: usize = records.len();
        drop(records);
        freed("fileRecordsMb", &mut parts);
        drop(cache);
        freed("cacheMb", &mut parts);
        println!(
            "LIVE {}",
            serde_json::json!({
                "root": root, "files": paths,
                "afterBuildMb": mb(after_build - empty),
                "restartedMb": mb(restarted - after_build),
                "restartedTotalMb": mb(restarted - empty),
                "leftAfterBuildMb": mb(after_build - empty),
                "parts": parts,
                "leftMb": mb(at - empty),
            })
        );
    }

    /// The saved index, opened as plain SQLite to damage it on purpose.
    fn raw(path: &Path) -> rusqlite::Connection {
        rusqlite::Connection::open(path).unwrap()
    }

    #[test]
    fn incompatible_and_structurally_invalid_snapshots_rebuild() {
        for corruption in ["version", "root", "ranges", "trailing", "checksum"] {
            let (root, disk, cache) = fixture();
            let root_path = root.path().canonicalize().unwrap();
            let path = cache.cache_path(&root_path).unwrap();
            // What the saved index keeps of the one file's record, replaced
            // under a checksum that matches.
            let reseal = |change: &dyn Fn(Vec<u8>) -> Vec<u8>| {
                let raw = raw(&path);
                let (kept, summary): (Vec<u8>, Vec<u8>) = raw
                    .query_row("SELECT kept, summary FROM files", [], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .unwrap();
                let kept = change(kept);
                let mut sum = Sha256::new();
                for part in [&kept, &summary] {
                    sum.update((part.len() as u64).to_le_bytes());
                    sum.update(part);
                }
                raw.execute(
                    "UPDATE files SET kept = ?1, sum = ?2",
                    (&kept, sum.finalize().as_slice()),
                )
                .unwrap();
            };
            match corruption {
                "version" => {
                    raw(&path)
                        .execute("UPDATE meta SET value = '0' WHERE key = 'format'", [])
                        .unwrap();
                }
                "root" => {
                    raw(&path)
                        .execute(
                            "UPDATE meta SET value = '/elsewhere' WHERE key = 'root'",
                            [],
                        )
                        .unwrap();
                }
                "ranges" => reseal(&|kept| {
                    let kept: search::FileMeta = postcard::from_bytes(&kept).unwrap();
                    let mut kept = serde_json::to_value(&kept).unwrap();
                    kept["chunks"][0][0] = serde_json::json!(u32::MAX);
                    let kept: search::FileMeta = serde_json::from_value(kept).unwrap();
                    postcard::to_allocvec(&kept).unwrap()
                }),
                // A byte too many.
                "trailing" => reseal(&|mut kept| {
                    kept.push(0);
                    kept
                }),
                "checksum" => {
                    raw(&path)
                        .execute("UPDATE files SET sum = x'00'", [])
                        .unwrap();
                }
                _ => unreachable!(),
            }
            let mut restart = WorkspaceCache::with_directory(disk.path().to_path_buf());
            let loaded = restart.load(root.path()).unwrap();
            assert_eq!(loaded.timings.rebuilt_files, 1, "{corruption}");
            assert_eq!(
                loaded.snapshot.rank("store record"),
                search::rank_lexically(
                    &search::workspace_chunks(root.path()).unwrap(),
                    "store record"
                )
            );
            assert_eq!(
                restart.load(root.path()).unwrap().timings.rebuilt_files,
                0,
                "{corruption}"
            );
            // The repair reached the disk: a new process has nothing to rebuild.
            let again = WorkspaceCache::with_directory(disk.path().to_path_buf())
                .load(root.path())
                .unwrap();
            assert_eq!(again.timings.rebuilt_files, 0, "{corruption}");
            assert_eq!(again.timings.status, "disk", "{corruption}");
        }
    }

    #[test]
    fn a_word_table_that_lost_words_is_built_again() {
        let (root, disk, cache) = fixture();
        let root_path = root.path().canonicalize().unwrap();
        let path = cache.cache_path(&root_path).unwrap();
        raw(&path).execute("DELETE FROM words", []).unwrap();
        let facts = Opened::new(&path, &root_path).facts;
        assert!(read_snapshot(&path, &root_path, &facts).is_err());
        let loaded = WorkspaceCache::with_directory(disk.path().to_path_buf())
            .load(root.path())
            .unwrap();
        assert_eq!(loaded.timings.rebuilt_files, 1);
        assert!(
            loaded
                .timings
                .fallback_reason
                .as_deref()
                .unwrap()
                .contains("words")
        );
        assert_eq!(
            loaded.snapshot.rank("store record"),
            search::rank_lexically(
                &search::workspace_chunks(root.path()).unwrap(),
                "store record"
            )
        );
        let again = WorkspaceCache::with_directory(disk.path().to_path_buf())
            .load(root.path())
            .unwrap();
        assert_eq!(again.timings.status, "disk");
    }

    #[test]
    fn damaged_word_lists_are_noticed_by_a_search_and_the_index_is_built_again() {
        for damage in [
            "UPDATE postings SET data = x'ff'",
            // The lists of some other index: its state does not match.
            "UPDATE meta SET value = '12345' WHERE key = 'index'",
        ] {
            let (root, disk, cache) = fixture();
            let root_path = root.path().canonicalize().unwrap();
            let path = cache.cache_path(&root_path).unwrap();
            let expected = search::rank_lexically(
                &search::workspace_chunks(root.path()).unwrap(),
                "store record",
            );
            assert!(!expected.is_empty());
            drop(cache);
            let mut restart = WorkspaceCache::with_directory(disk.path().to_path_buf());
            let loaded = restart.load(root.path()).unwrap();
            assert_eq!(loaded.timings.status, "disk", "{damage}");
            raw(&path).execute(damage, []).unwrap();
            // The search that reads the lists gets nothing, and says so.
            let failures = search::text_failures();
            let ranked = loaded.snapshot.rank("store record");
            assert!(ranked.is_empty(), "{damage}");
            assert!(search::text_failures() > failures, "{damage}");
            // The next load builds the saved index again from the files.
            // (An index that only changed its identity is read again as it is.)
            let rebuilt = restart.load(root.path()).unwrap();
            assert_eq!(
                rebuilt.timings.rebuilt_files,
                usize::from(damage.contains("postings")),
                "{damage}"
            );
            assert_eq!(rebuilt.snapshot.rank("store record"), expected, "{damage}");
            let again = WorkspaceCache::with_directory(disk.path().to_path_buf())
                .load(root.path())
                .unwrap();
            assert_eq!(again.timings.status, "disk", "{damage}");
            assert_eq!(again.snapshot.rank("store record"), expected, "{damage}");
        }
    }

    #[test]
    fn saved_rows_hold_the_text_their_records_were_built_from() {
        let root = tempfile::tempdir().unwrap();
        let disk = tempfile::tempdir().unwrap();
        let first = "fn first() {}\n// caf\u{e9}\n";
        fs::write(root.path().join("a.rs"), first).unwrap();
        fs::write(root.path().join("b.md"), "\u{feff}# Notes\r\nline two\n").unwrap();
        let mut cache = WorkspaceCache::with_directory(disk.path().to_path_buf());
        cache.load(root.path()).unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let path = cache.cache_path(&root_path).unwrap();
        let text = |file: &str| -> Option<String> {
            let store = store::Store::open(&path, FORMAT_VERSION, &root_path)
                .unwrap()
                .expect("saved");
            let digest = store.saved_files().unwrap().get(file)?.digest.clone();
            store
                .text(&digest)
                .unwrap()
                .map(|saved| unpack_text(&saved.packed).unwrap())
        };
        assert_eq!(text("a.rs").as_deref(), Some(first));
        // As captured: without the byte-order mark, line endings untouched.
        assert_eq!(text("b.md").as_deref(), Some("# Notes\r\nline two\n"));
        assert_eq!(text("missing.rs"), None);
        let second = "fn second() {}\n";
        fs::write(root.path().join("a.rs"), second).unwrap();
        // A running server and a fresh process both save the new text.
        cache.load(root.path()).unwrap();
        assert_eq!(text("a.rs").as_deref(), Some(second));
        fs::write(root.path().join("a.rs"), first).unwrap();
        WorkspaceCache::with_directory(disk.path().to_path_buf())
            .load(root.path())
            .unwrap();
        assert_eq!(text("a.rs").as_deref(), Some(first));
        assert_eq!(text("b.md").as_deref(), Some("# Notes\r\nline two\n"));
    }

    #[test]
    fn one_changed_file_rewrites_only_its_saved_row() {
        let root = tempfile::tempdir().unwrap();
        let disk = tempfile::tempdir().unwrap();
        for name in ["a.rs", "b.rs", "c.rs"] {
            fs::write(
                root.path().join(name),
                format!("fn {}() {{}}\n", &name[..1]),
            )
            .unwrap();
        }
        let mut cache = WorkspaceCache::with_directory(disk.path().to_path_buf());
        cache.load(root.path()).unwrap();
        let path = cache
            .cache_path(&root.path().canonicalize().unwrap())
            .unwrap();
        // SQLite's own row ids: a rewritten or new row gets a higher one.
        let rows = || -> Vec<(String, i64)> {
            let raw = raw(&path);
            let mut statement = raw
                .prepare("SELECT path, rowid FROM files ORDER BY path")
                .unwrap();
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let before = rows();
        assert_eq!(before.len(), 3);
        fs::write(root.path().join("b.rs"), "fn b_changed() {}\n").unwrap();
        fs::remove_file(root.path().join("c.rs")).unwrap();
        fs::write(root.path().join("d.rs"), "fn d() {}\n").unwrap();
        let mut restart = WorkspaceCache::with_directory(disk.path().to_path_buf());
        let loaded = restart.load(root.path()).unwrap();
        assert_eq!(loaded.timings.rebuilt_files, 2);
        let after = rows();
        assert_eq!(
            after
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>(),
            ["a.rs", "b.rs", "d.rs"]
        );
        assert_eq!(after[0], before[0], "an unchanged file keeps its row");
        assert_eq!(
            restart
                .load(root.path())
                .unwrap()
                .snapshot
                .rank("b changed"),
            search::rank_lexically(&search::workspace_chunks(root.path()).unwrap(), "b changed")
        );
        let again = WorkspaceCache::with_directory(disk.path().to_path_buf())
            .load(root.path())
            .unwrap();
        assert_eq!(again.timings.status, "disk");
        assert_eq!(again.timings.rebuilt_files, 0);
    }

    #[test]
    fn cached_ranges_preserve_newlines_unicode_and_declaration_overlap() {
        for newline in ["\n", "\r\n", "\r"] {
            let root = tempfile::tempdir().unwrap();
            let disk = tempfile::tempdir().unwrap();
            for extension in ["rs", "py", "unknown"] {
                let mut lines = vec![
                    "\u{feff}// Unicode café document".to_owned(),
                    "fn archive_record() {".to_owned(),
                ];
                lines.extend((0..245).map(|index| format!("    persist_record({index});")));
                lines.extend([
                    "}".to_owned(),
                    "// Return current state".to_owned(),
                    "fn state() {}".to_owned(),
                ]);
                fs::write(
                    root.path().join(format!("source.{extension}")),
                    lines.join(newline),
                )
                .unwrap();
            }
            let cold = WorkspaceCache::with_directory(disk.path().to_path_buf())
                .load(root.path())
                .unwrap();
            let loaded = WorkspaceCache::with_directory(disk.path().to_path_buf())
                .load(root.path())
                .unwrap();
            assert!(loaded.timings.aggregate_reused);
            assert_eq!(loaded.timings.rebuilt_files, 0);
            assert_eq!(loaded.snapshot.chunks(), cold.snapshot.chunks());
            for intent in [
                RankingIntent::General,
                RankingIntent::Implementation,
                RankingIntent::Explanation,
            ] {
                assert_eq!(
                    loaded
                        .snapshot
                        .rank_with_intent("archive current record", intent),
                    search::rank_lexically_with_intent(
                        cold.snapshot.chunks(),
                        "archive current record",
                        intent
                    )
                );
            }
        }
    }

    #[test]
    fn parallel_preparation_preserves_fresh_cached_and_mixed_results() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..24 {
            fs::write(root.path().join(format!("{index:03}.rs")), format!(
                "// café archive transactions\r\npub fn archive_record_{index}() {{\r\n    recover_snapshot();\r\n}}\r\n"
            )).unwrap();
        }
        let capture = || search::workspace_files(root.path()).unwrap();
        let serial = prepare_files(
            capture()
                .into_iter()
                .map(|source| (source, None, None))
                .collect(),
            1,
            PackText::No,
        )
        .unwrap()
        .expect("every file was read");
        let expected: Vec<_> = serial
            .iter()
            .flat_map(|source| source.chunks.iter().cloned())
            .collect();
        let questions = ["archive transactions", "recover snapshot", "unmatched"];
        let check = |prepared: &[PreparedSource]| {
            let chunks: Vec<_> = prepared
                .iter()
                .flat_map(|source| source.chunks.iter().cloned())
                .collect();
            assert_eq!(chunks, expected);
            let corpus = PreparedCorpus::from_shared_files(
                Arc::from(chunks),
                prepared.iter().map(|source| match &source.file.record {
                    Record::Held(record) => record,
                    Record::Saved(..) => panic!("prepared now, so held"),
                }),
            )
            .unwrap();
            for question in questions {
                for intent in [
                    RankingIntent::General,
                    RankingIntent::Explanation,
                    RankingIntent::Implementation,
                ] {
                    assert_eq!(
                        corpus.rank_with_intent(question, |_| true, intent),
                        search::rank_lexically_with_intent(&expected, question, intent)
                    );
                }
            }
        };
        let parallel = prepare_files(
            capture()
                .into_iter()
                .map(|source| (source, None, None))
                .collect(),
            4,
            PackText::No,
        )
        .unwrap()
        .expect("every file was read");
        assert!(parallel.iter().all(|source| !source.reused));
        check(&parallel);
        let cached = prepare_files(
            capture()
                .into_iter()
                .zip(parallel)
                .map(|(source, prepared)| (source, Some(prepared.file), None))
                .collect(),
            4,
            PackText::No,
        )
        .unwrap()
        .expect("every file was read");
        assert!(cached.iter().all(|source| source.reused));
        check(&cached);
        let mixed = prepare_files(
            capture()
                .into_iter()
                .zip(cached)
                .enumerate()
                .map(|(index, (source, prepared))| {
                    (source, (index % 2 == 0).then_some(prepared.file), None)
                })
                .collect(),
            4,
            PackText::No,
        )
        .unwrap()
        .expect("every file was read");
        assert_eq!(mixed.iter().filter(|source| source.reused).count(), 12);
        check(&mixed);
    }

    #[test]
    fn interrupted_temporary_write_keeps_published_snapshot() {
        let (root, disk, _) = fixture();
        // Simulate a writer dying before persist: only the exact published name
        // is considered for reads; incomplete temporary files are irrelevant.
        fs::write(disk.path().join(".tmp-interrupted"), b"partial record").unwrap();
        let loaded = WorkspaceCache::with_directory(disk.path().to_path_buf())
            .load(root.path())
            .unwrap();
        assert_eq!(loaded.timings.status, "disk");
        assert_eq!(loaded.timings.rebuilt_files, 0);
    }

    #[test]
    fn cache_override_inside_source_is_not_written_or_indexed() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("store.rs"), "fn store_record() {}\n").unwrap();
        let directory = root.path().join("generated-cache");
        let mut cache = WorkspaceCache::with_directory(directory.clone());
        let first = cache.load(root.path()).unwrap();
        assert!(first.timings.fallback_reason.is_some());
        assert!(!directory.exists());
        assert_eq!(cache.load(root.path()).unwrap().timings.status, "memory");
    }

    #[test]
    fn saved_size_counts_each_page_once_before_the_side_file_is_folded_in() {
        let disk = tempfile::tempdir().unwrap();
        let path = disk.path().join("index.db");
        let root = Path::new("/work/project");
        let mut writing = Writing::begin(&path, root, None, FOLD_SIDE_FILE_BYTES).unwrap();
        writing.store.fold();
        let before = fs::metadata(&path).unwrap().len();
        // Keep the side file open when the writer closes. It contains both
        // new pages and replacements for pages already in the main file.
        let reader = store::Store::open(&path, FORMAT_VERSION, root)
            .unwrap()
            .unwrap();
        writing
            .store
            .word_numbers(&[&"x".repeat(128 * 1024)])
            .unwrap();
        let side = writing.side_file();
        let reported = writing.finish().unwrap();
        let combined = fs::metadata(&path).unwrap().len() + fs::metadata(side).unwrap().len();
        reader.fold();
        let saved = fs::metadata(&path).unwrap().len();
        assert!(before < saved && saved < combined);
        assert_eq!(reported, saved);
    }

    #[test]
    fn oversized_snapshot_is_a_cache_miss() {
        let (root, disk, cache) = fixture();
        let path = cache
            .cache_path(&root.path().canonicalize().unwrap())
            .unwrap();
        // A first build is folded into the main file in the background,
        // which would cut the file back to its size: have that done first.
        let folded = || -> i64 {
            raw(&path)
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
                .unwrap()
        };
        // Non-zero while the background step is at it.
        while folded() != 0 {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(MAX_SNAPSHOT_BYTES + 1)
            .unwrap();
        let loaded = WorkspaceCache::with_directory(disk.path().to_path_buf())
            .load(root.path())
            .unwrap();
        assert_eq!(loaded.timings.rebuilt_files, 1);
        assert!(loaded.timings.fallback_reason.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn published_snapshot_is_owner_private() {
        use std::os::unix::fs::PermissionsExt;
        let (root, _disk, cache) = fixture();
        let path = cache
            .cache_path(&root.path().canonicalize().unwrap())
            .unwrap();
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
