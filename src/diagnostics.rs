//! Opt-in, local diagnostic capture. Unlike the usage log, these files can contain
//! complete questions, source code, and responses. Callers must never pass keys,
//! authorization headers, environment dumps, or backend structs containing keys.
//!
//! `OKO_DIAGNOSTICS_DIR` enables capture in a new private process directory. The
//! existing destination's permissions are not changed. Each process is limited to
//! 128 MiB (`OKO_DIAGNOSTICS_MAX_BYTES`, 64 KiB..=1 GiB); each event is limited to
//! 8 MiB (`OKO_DIAGNOSTICS_EVENT_MAX_BYTES`, 1 KiB..=32 MiB, also bounded by the
//! process limit). A 1,024-event / 64 MiB queue bounds pending serialized data;
//! both limits apply independently. Oversized events and queue overflow are
//! recorded as losses, not silently clipped. Once
//! the process limit is reached, a reserved terminal record marks the capture
//! incomplete and capture stops. Old process directories are never deleted.
//!
//! Events are serialized on the caller and written on a background thread. This
//! keeps disk I/O out of searches, but enabled capture still adds serialization
//! overhead. `flush()` waits at most two seconds for a checkpoint; it should be
//! called before normal process exit. A missing checkpoint, loss records, or an
//! open span means a trace must not be treated as complete. A checkpoint describes
//! events received before that checkpoint, not future or still-running calls.
//!
//! `sequence` is an attempted-event ID, not file order: concurrent producers can
//! enqueue out of order. Trace/span/parent IDs survive explicit context transfer
//! to worker threads; thread-local guards deliberately cannot cross threads.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    marker::PhantomData,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const SCHEMA: u32 = 1;
const DEFAULT_MAX_BYTES: u64 = 128 * 1024 * 1024;
const DEFAULT_EVENT_BYTES: usize = 8 * 1024 * 1024;
const RESERVE_BYTES: u64 = 4096;
const QUEUE_EVENTS: usize = 1024;
const QUEUE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const LOSS_DETAILS: usize = 8;
const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

static LOGGER: OnceLock<Option<Arc<Logger>>> = OnceLock::new();
static WARNED: AtomicBool = AtomicBool::new(false);
static SESSION_NONCE: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static CURRENT: RefCell<Context> = const { RefCell::new(Context { frame: None }) };
}

/// Opaque correlation state, safe to clone and move to another thread.
#[derive(Clone, Default)]
pub struct Context {
    frame: Option<Frame>,
}

#[derive(Clone)]
struct Frame {
    trace: String,
    span: String,
    parent: Option<String>,
}

/// Restores the previous thread's correlation state when dropped.
#[must_use]
pub struct ContextGuard {
    previous: Option<Context>,
    _thread_bound: PhantomData<Rc<()>>,
}

impl Drop for ContextGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            CURRENT.with(|current| *current.borrow_mut() = previous);
        }
    }
}

/// A correlated operation. Drop records its duration and restores its parent.
/// Its end event only records lifecycle; callers must record success/error data.
#[must_use]
pub struct Span {
    logger: Option<Arc<Logger>>,
    stage: String,
    started: Instant,
    context: Context,
    _guard: ContextGuard,
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some(logger) = &self.logger {
            logger.record(&format!("{}.end", self.stage), &self.context, || {
                json!({"durationMs": self.started.elapsed().as_secs_f64() * 1000.0,
                    "panicking": std::thread::panicking()})
            });
        }
    }
}

/// Whether diagnostic capture is enabled and still accepting events.
pub fn enabled() -> bool {
    logger().is_some_and(|logger| logger.shared.accepting.load(Ordering::Relaxed))
}

/// Record an event without evaluating `payload` when capture is off or stopped.
pub fn event(stage: &str, payload: impl FnOnce() -> Value) {
    if let Some(logger) = logger() {
        logger.record(stage, &capture_context(), payload);
    }
}

/// Start a root request or a child operation in the current trace.
pub fn span(stage: &str, payload: impl FnOnce() -> Value) -> Span {
    make_span(logger().cloned(), stage, payload, false)
}

/// Start a distinct request even when the calling thread already has a span.
pub fn root_span(stage: &str, payload: impl FnOnce() -> Value) -> Span {
    make_span(logger().cloned(), stage, payload, true)
}

fn make_span(
    logger: Option<Arc<Logger>>,
    stage: &str,
    payload: impl FnOnce() -> Value,
    detached: bool,
) -> Span {
    let started = Instant::now();
    let parent = if detached {
        Context::default()
    } else {
        capture_context()
    };
    let active = logger.filter(|logger| logger.shared.accepting.load(Ordering::Relaxed));
    let context = if let Some(logger) = &active {
        let id = format!(
            "{}-{}",
            logger.session,
            logger.ids.fetch_add(1, Ordering::Relaxed)
        );
        Context {
            frame: Some(Frame {
                trace: parent
                    .frame
                    .as_ref()
                    .map_or_else(|| id.clone(), |p| p.trace.clone()),
                span: id,
                parent: parent.frame.as_ref().map(|p| p.span.clone()),
            }),
        }
    } else {
        parent.clone()
    };
    let guard = if active.is_some() {
        enter_context(context.clone())
    } else {
        ContextGuard {
            previous: None,
            _thread_bound: PhantomData,
        }
    };
    if let Some(logger) = &active {
        logger.record(&format!("{stage}.begin"), &context, payload);
    }
    Span {
        logger: active,
        stage: stage.to_owned(),
        started,
        context,
        _guard: guard,
    }
}

pub fn capture_context() -> Context {
    CURRENT.with(|current| current.borrow().clone())
}

pub fn enter_context(context: Context) -> ContextGuard {
    let previous = CURRENT.with(|current| current.replace(context));
    ContextGuard {
        previous: Some(previous),
        _thread_bound: PhantomData,
    }
}

/// Drain previously queued events and write a checkpoint, bounded to two seconds.
pub fn flush() {
    if let Some(logger) = LOGGER.get().and_then(Option::as_ref) {
        logger.flush(FLUSH_TIMEOUT);
    }
}

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn logger() -> Option<&'static Arc<Logger>> {
    LOGGER
        .get_or_init(|| {
            let config = match Config::from_env() {
                Ok(None) => return None,
                Ok(Some(config)) => config,
                Err(()) => {
                    warn("invalid configuration");
                    return None;
                }
            };
            match Logger::new(config) {
                Ok(logger) => Some(Arc::new(logger)),
                Err(_) => {
                    warn("cannot create private capture");
                    None
                }
            }
        })
        .as_ref()
}

fn warn(reason: &str) {
    if !WARNED.swap(true, Ordering::Relaxed) {
        let _ = writeln!(
            io::stderr().lock(),
            "oko: diagnostics incomplete or disabled ({reason})"
        );
    }
}

struct Config {
    directory: PathBuf,
    max_bytes: u64,
    event_max_bytes: usize,
}

impl Config {
    fn from_env() -> Result<Option<Self>, ()> {
        let Some(directory) = std::env::var_os("OKO_DIAGNOSTICS_DIR") else {
            return Ok(None);
        };
        if directory.is_empty() {
            return Ok(None);
        }
        let max_bytes = read_limit(
            "OKO_DIAGNOSTICS_MAX_BYTES",
            DEFAULT_MAX_BYTES,
            64 * 1024,
            1024 * 1024 * 1024,
        )?;
        let event_max_bytes = read_limit(
            "OKO_DIAGNOSTICS_EVENT_MAX_BYTES",
            DEFAULT_EVENT_BYTES as u64,
            1024,
            32 * 1024 * 1024,
        )?
        .min(max_bytes - RESERVE_BYTES) as usize;
        Ok(Some(Self {
            directory: directory.into(),
            max_bytes,
            event_max_bytes,
        }))
    }
}

fn read_limit(key: &str, default: u64, min: u64, max: u64) -> Result<u64, ()> {
    match std::env::var(key) {
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(_) => Err(()),
        Ok(value) => parse_limit(&value, min, max),
    }
}

fn parse_limit(value: &str, min: u64, max: u64) -> Result<u64, ()> {
    value
        .parse::<u64>()
        .ok()
        .filter(|n| (min..=max).contains(n))
        .ok_or(())
}

#[derive(Default)]
struct Shared {
    accepting: AtomicBool,
    sequence: AtomicU64,
    attempted: AtomicU64,
    queued: AtomicU64,
    queued_bytes: AtomicU64,
    queue_dropped: AtomicU64,
    queue_byte_dropped: AtomicU64,
    oversized: AtomicU64,
    payload_failed: AtomicU64,
    loss_details: Mutex<VecDeque<Value>>,
    loss_details_omitted: AtomicU64,
}

impl Shared {
    fn losses(&self) -> [u64; 3] {
        [
            self.queue_dropped.load(Ordering::Relaxed),
            self.oversized.load(Ordering::Relaxed),
            self.payload_failed.load(Ordering::Relaxed),
        ]
    }
    fn counters(&self) -> Value {
        json!({
            "attempted": self.attempted.load(Ordering::Relaxed),
            "queued": self.queued.load(Ordering::Relaxed),
            "queuedBytes": self.queued_bytes.load(Ordering::Relaxed),
            "queueDropped": self.queue_dropped.load(Ordering::Relaxed),
            "queueByteDropped": self.queue_byte_dropped.load(Ordering::Relaxed),
            "oversized": self.oversized.load(Ordering::Relaxed),
            "payloadFailed": self.payload_failed.load(Ordering::Relaxed),
            "lossDetailsOmitted": self.loss_details_omitted.load(Ordering::Relaxed),
        })
    }

    fn reserve_queue_bytes(&self, bytes: u64, limit: u64) -> bool {
        self.queued_bytes
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |queued| {
                queued.checked_add(bytes).filter(|next| *next <= limit)
            })
            .is_ok()
    }

    fn release_queue_bytes(&self, bytes: u64) {
        self.queued_bytes.fetch_sub(bytes, Ordering::AcqRel);
    }

    fn note_loss(&self, reason: &str, sequence: u64, stage: &str, context: &Context) {
        let Ok(mut details) = self.loss_details.try_lock() else {
            self.loss_details_omitted.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if details.len() >= LOSS_DETAILS {
            self.loss_details_omitted.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let frame = context.frame.as_ref();
        details.push_back(json!({"reason": reason, "sequence": sequence,
            "stage": stage.chars().take(128).collect::<String>(),
            "trace": frame.map(|f| &f.trace), "span": frame.map(|f| &f.span),
            "parentSpan": frame.and_then(|f| f.parent.as_ref())}));
    }

    fn take_loss_details(&self) -> Vec<Value> {
        self.loss_details
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect()
    }
}

enum Message {
    Event(Vec<u8>),
    Flush(SyncSender<()>),
}

struct Logger {
    sender: SyncSender<Message>,
    shared: Arc<Shared>,
    session: String,
    ids: AtomicU64,
    event_max_bytes: usize,
    queue_max_bytes: u64,
    #[cfg(test)]
    path: PathBuf,
}

impl Logger {
    fn new(config: Config) -> io::Result<Self> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let session = format!(
            "{now:x}-{}-{}",
            std::process::id(),
            SESSION_NONCE.fetch_add(1, Ordering::Relaxed)
        );
        let (file, path) = private_file(&config.directory, &session)?;
        let shared = Arc::new(Shared {
            accepting: AtomicBool::new(true),
            ..Shared::default()
        });
        let (sender, receiver) = mpsc::sync_channel(QUEUE_EVENTS);
        let mut writer = Writer {
            file,
            session: session.clone(),
            shared: shared.clone(),
            max_bytes: config.max_bytes,
            written_bytes: 0,
            written_events: 0,
            reported_losses: [0; 3],
            stopped: false,
        };
        let start = json!({
            "okoVersion": env!("CARGO_PKG_VERSION"),
            "processId": std::process::id(),
            "binarySha256": executable_digest(),
            "maxBytes": config.max_bytes,
            "eventMaxBytes": config.event_max_bytes,
            "queueEvents": QUEUE_EVENTS,
            "queueMaxBytes": QUEUE_MAX_BYTES,
            "sensitiveContent": true,
            "retention": "manual; no old captures deleted",
        });
        writer.control("capture.start", start, false)?;
        std::thread::Builder::new()
            .name("oko-diagnostics".into())
            .spawn(move || writer.run(receiver))?;
        let _ = &path;
        Ok(Self {
            sender,
            shared,
            session,
            ids: AtomicU64::new(1),
            event_max_bytes: config.event_max_bytes,
            queue_max_bytes: QUEUE_MAX_BYTES,
            #[cfg(test)]
            path,
        })
    }

    fn record(&self, stage: &str, context: &Context, payload: impl FnOnce() -> Value) {
        if !self.shared.accepting.load(Ordering::Relaxed) {
            return;
        }
        self.shared.attempted.fetch_add(1, Ordering::Relaxed);
        let sequence = self.shared.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let payload = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(payload)) {
            Ok(value) => value,
            Err(_) => {
                self.shared
                    .note_loss("payload_failed", sequence, stage, context);
                self.shared.payload_failed.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        let frame = context.frame.as_ref();
        let record = json!({
            "schema": SCHEMA,
            "session": self.session,
            "sequence": sequence,
            "time": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            "trace": frame.map(|f| &f.trace),
            "span": frame.map(|f| &f.span),
            "parentSpan": frame.and_then(|f| f.parent.as_ref()),
            "stage": stage,
            "data": payload,
        });
        let mut bytes = BoundedBytes {
            bytes: Vec::new(),
            limit: self.event_max_bytes.saturating_sub(1),
        };
        if serde_json::to_writer(&mut bytes, &record).is_err() {
            self.shared
                .note_loss("event_byte_limit", sequence, stage, context);
            self.shared.oversized.fetch_add(1, Ordering::Relaxed);
            return;
        }
        bytes.bytes.push(b'\n');
        let queued_bytes = bytes.bytes.len() as u64;
        if !self
            .shared
            .reserve_queue_bytes(queued_bytes, self.queue_max_bytes)
        {
            self.shared
                .note_loss("queue_bytes", sequence, stage, context);
            self.shared
                .queue_byte_dropped
                .fetch_add(1, Ordering::Relaxed);
            self.shared.queue_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        match self.sender.try_send(Message::Event(bytes.bytes)) {
            Ok(()) => {
                self.shared.queued.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) => {
                self.shared.release_queue_bytes(queued_bytes);
                self.shared
                    .note_loss("queue_full", sequence, stage, context);
                self.shared.queue_dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {
                self.shared.release_queue_bytes(queued_bytes);
                self.shared.queue_dropped.fetch_add(1, Ordering::Relaxed);
                self.shared.accepting.store(false, Ordering::Relaxed);
                warn("capture writer unavailable");
            }
        }
    }

    fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (reply, received) = mpsc::sync_channel(1);
        let mut message = Message::Flush(reply);
        loop {
            match self.sender.try_send(message) {
                Ok(()) => break,
                Err(TrySendError::Full(returned)) => {
                    if Instant::now() >= deadline {
                        warn("flush timed out");
                        return false;
                    }
                    message = returned;
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        let completed = received
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok();
        if !completed {
            warn("flush timed out");
        }
        completed
    }
}

struct BoundedBytes {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for BoundedBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other("diagnostic event exceeds limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Writer {
    file: File,
    session: String,
    shared: Arc<Shared>,
    max_bytes: u64,
    written_bytes: u64,
    written_events: u64,
    reported_losses: [u64; 3],
    stopped: bool,
}

impl Writer {
    fn run(mut self, receiver: Receiver<Message>) {
        loop {
            let result = match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(Message::Event(bytes)) => {
                    self.shared.release_queue_bytes(bytes.len() as u64);
                    if self.stopped {
                        continue;
                    }
                    self.report_losses().and_then(|()| self.write_event(&bytes))
                }
                Ok(Message::Flush(reply)) => {
                    let result = if self.stopped {
                        self.file.flush()
                    } else {
                        self.report_losses()
                            .and_then(|()| self.checkpoint("capture.checkpoint"))
                            .and_then(|()| self.file.flush())
                    };
                    if result.is_ok() {
                        let _ = reply.send(());
                    }
                    result
                }
                Err(mpsc::RecvTimeoutError::Timeout) => self.report_losses(),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if !self.stopped {
                        let _ = self
                            .report_losses()
                            .and_then(|()| self.checkpoint("capture.closed"));
                    }
                    let _ = self.file.flush();
                    break;
                }
            };
            if result.is_err() {
                self.shared.accepting.store(false, Ordering::Relaxed);
                warn("capture write failed");
                break;
            }
        }
    }

    fn write_event(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.stopped {
            return Ok(());
        }
        if self.written_bytes + bytes.len() as u64 > self.max_bytes.saturating_sub(RESERVE_BYTES) {
            self.shared.accepting.store(false, Ordering::Relaxed);
            self.control(
                "capture.limit_reached",
                json!({
                    "incomplete": true, "reason": "process_byte_limit", "maxBytes": self.max_bytes,
                    "writtenBytes": self.written_bytes, "writtenEvents": self.written_events,
                    "counters": self.shared.counters(),
                }),
                true,
            )?;
            self.stopped = true;
            return Ok(());
        }
        self.file.write_all(bytes)?;
        self.written_bytes += bytes.len() as u64;
        self.written_events += 1;
        Ok(())
    }

    fn control(&mut self, stage: &str, data: Value, reserved: bool) -> io::Result<()> {
        let record = json!({ "schema": SCHEMA, "session": self.session, "sequence": null,
            "time": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            "trace": null, "span": null, "parentSpan": null, "stage": stage, "data": data });
        let mut bytes = serde_json::to_vec(&record)?;
        bytes.push(b'\n');
        if reserved {
            if self.written_bytes + bytes.len() as u64 <= self.max_bytes {
                self.file.write_all(&bytes)?;
                self.written_bytes += bytes.len() as u64;
            }
            Ok(())
        } else {
            self.write_event(&bytes)
        }
    }

    fn report_losses(&mut self) -> io::Result<()> {
        if self.stopped {
            return Ok(());
        }
        let losses = self.shared.losses();
        if losses != self.reported_losses {
            self.control(
                "capture.loss",
                json!({ "incomplete": true,
                "reason": "events_not_captured", "counters": self.shared.counters(),
                "events": self.shared.take_loss_details() }),
                false,
            )?;
            self.reported_losses = losses;
        }
        Ok(())
    }

    fn checkpoint(&mut self, stage: &str) -> io::Result<()> {
        self.control(stage, json!({
            "incomplete": self.shared.losses() != [0; 3],
            "writtenEvents": self.written_events,
            "writtenBytesBeforeCheckpoint": self.written_bytes,
            "counters": self.shared.counters(),
            "scope": "events received before this checkpoint; inspect open spans and later events",
        }), false)
    }
}

fn private_file(directory: &Path, session: &str) -> io::Result<(File, PathBuf)> {
    // Do not use a caller's existing directory as the actual capture directory.
    // In particular, never chmod it, truncate a pre-existing file, or follow a
    // symlink at the destination/capture-file boundary.
    if fs::symlink_metadata(directory).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(io::Error::other("diagnostics destination is a symlink"));
    }
    let mut dirs = fs::DirBuilder::new();
    dirs.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dirs.mode(0o700);
    }
    dirs.create(directory)?;
    if fs::symlink_metadata(directory)?.file_type().is_symlink() {
        return Err(io::Error::other("diagnostics destination is a symlink"));
    }
    let process_dir = directory.join(format!("oko-{session}"));
    let mut child = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        child.mode(0o700);
    }
    child.create(&process_dir)?;
    let path = process_dir.join("events.jsonl");
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    Ok((options.open(&path)?, path))
}

fn executable_digest() -> Option<String> {
    let mut file = File::open(std::env::current_exe().ok()?).ok()?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).ok()?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Some(format!("{:x}", hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_logger(dir: &tempfile::TempDir, max_bytes: u64, event_max_bytes: usize) -> Arc<Logger> {
        Arc::new(
            Logger::new(Config {
                directory: dir.path().join("captures"),
                max_bytes,
                event_max_bytes,
            })
            .unwrap(),
        )
    }

    fn records(logger: &Logger) -> Vec<Value> {
        assert!(logger.flush(FLUSH_TIMEOUT));
        fs::read_to_string(&logger.path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn held_queue(
        directory: &Path,
        events: usize,
        queue_max_bytes: u64,
    ) -> (Logger, Writer, Receiver<Message>) {
        let session = "held-queue";
        let (file, path) = private_file(directory, session).unwrap();
        let (sender, receiver) = mpsc::sync_channel(events);
        let shared = Arc::new(Shared {
            accepting: AtomicBool::new(true),
            ..Shared::default()
        });
        let logger = Logger {
            sender,
            shared: shared.clone(),
            session: session.into(),
            ids: AtomicU64::new(1),
            event_max_bytes: 4096,
            queue_max_bytes,
            path,
        };
        let writer = Writer {
            file,
            session: session.into(),
            shared,
            max_bytes: 2 * 1024 * 1024,
            written_bytes: 0,
            written_events: 0,
            reported_losses: [0; 3],
            stopped: false,
        };
        (logger, writer, receiver)
    }

    #[test]
    fn disabled_and_stopped_capture_do_not_evaluate_payload() {
        let _span = make_span(None, "off", || panic!("must not evaluate"), false);
        let dir = tempfile::tempdir().unwrap();
        let logger = test_logger(&dir, 64 * 1024, 4096);
        logger.shared.accepting.store(false, Ordering::Relaxed);
        logger.record("off", &Context::default(), || panic!("must not evaluate"));
        let _span = make_span(Some(logger), "off", || panic!("must not evaluate"), false);
    }

    #[test]
    fn limits_reject_invalid_values() {
        assert_eq!(parse_limit("1024", 1024, 2048), Ok(1024));
        for value in [
            "",
            "-1",
            "0",
            "1023",
            "2049",
            "unlimited",
            "99999999999999999999999999",
        ] {
            assert!(parse_limit(value, 1024, 2048).is_err());
        }
    }

    #[test]
    fn nested_and_transferred_spans_keep_trace_and_restore_parent() {
        let dir = tempfile::tempdir().unwrap();
        let logger = test_logger(&dir, 64 * 1024, 4096);
        let root = make_span(
            Some(logger.clone()),
            "request",
            || json!({"question": "why"}),
            false,
        );
        let root_context = capture_context();
        let child = make_span(Some(logger.clone()), "rank", || json!({}), false);
        assert_eq!(
            capture_context().frame.as_ref().unwrap().parent,
            root_context.frame.as_ref().map(|f| f.span.clone())
        );
        drop(child);
        assert_eq!(
            capture_context().frame.unwrap().span,
            root_context.frame.as_ref().unwrap().span
        );
        let worker_logger = logger.clone();
        let transferred = root_context.clone();
        std::thread::spawn(move || {
            let _context = enter_context(transferred);
            let _child = make_span(Some(worker_logger.clone()), "worker", || json!({}), false);
            worker_logger.record(
                "worker.data",
                &capture_context(),
                || json!({"allScores": [0.1, 0.9]}),
            );
        })
        .join()
        .unwrap();
        drop(root);
        assert!(capture_context().frame.is_none());
        let records = records(&logger);
        let begun: Vec<_> = records
            .iter()
            .filter(|r| r["stage"].as_str().unwrap().ends_with(".begin"))
            .collect();
        assert_eq!(begun.len(), 3);
        assert!(begun.iter().all(|r| r["trace"] == begun[0]["trace"]));
        assert!(begun[0]["parentSpan"].is_null());
        assert_eq!(begun[1]["parentSpan"], begun[0]["span"]);
        assert_eq!(begun[2]["parentSpan"], begun[0]["span"]);
        assert!(records.iter().any(|r| r["stage"] == "worker.data" && r["data"]["allScores"] == json!([0.1, 0.9])));
    }

    #[test]
    fn oversized_events_are_lost_explicitly_without_truncating_json() {
        let dir = tempfile::tempdir().unwrap();
        let logger = test_logger(&dir, 64 * 1024, 1024);
        logger.record(
            "huge",
            &Context::default(),
            || json!({"text": "x".repeat(2048)}),
        );
        logger.record("small", &Context::default(), || json!({"text": "ok"}));
        let records = records(&logger);
        assert!(!records.iter().any(|r| r["stage"] == "huge"));
        assert!(records.iter().any(|r| r["stage"] == "small"));
        assert!(
            records
                .iter()
                .any(|r| r["stage"] == "capture.loss" && r["data"]["counters"]["oversized"] == 1)
        );
        assert_eq!(records.last().unwrap()["data"]["incomplete"], true);
    }

    #[test]
    fn detached_requests_get_distinct_traces_and_restore_outer_context() {
        let dir = tempfile::tempdir().unwrap();
        let logger = test_logger(&dir, 64 * 1024, 4096);
        let outer = make_span(Some(logger.clone()), "command", || json!({}), false);
        let outer_context = capture_context();
        let first = make_span(Some(logger.clone()), "request", || json!({}), true);
        let first_context = capture_context();
        assert!(first_context.frame.as_ref().unwrap().parent.is_none());
        assert_ne!(
            first_context.frame.as_ref().unwrap().trace,
            outer_context.frame.as_ref().unwrap().trace
        );
        drop(first);
        assert_eq!(
            capture_context().frame.as_ref().unwrap().span,
            outer_context.frame.as_ref().unwrap().span
        );
        let second = make_span(Some(logger.clone()), "request", || json!({}), true);
        assert_ne!(
            capture_context().frame.as_ref().unwrap().trace,
            first_context.frame.as_ref().unwrap().trace
        );
        drop(second);
        drop(outer);
        let records = records(&logger);
        assert_eq!(
            records
                .iter()
                .filter(|r| r["stage"] == "request.begin")
                .count(),
            2
        );
    }

    #[test]
    fn queue_overflow_is_reported_by_writer_even_without_later_events() {
        // Hold the receiver so saturation is deterministic, then start its writer.
        let dir = tempfile::tempdir().unwrap();
        let (file, path) = private_file(dir.path(), "queue-test").unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        let shared = Arc::new(Shared {
            accepting: AtomicBool::new(true),
            ..Shared::default()
        });
        let logger = Logger {
            sender,
            shared: shared.clone(),
            session: "queue-test".into(),
            ids: AtomicU64::new(1),
            event_max_bytes: 4096,
            queue_max_bytes: QUEUE_MAX_BYTES,
            path,
        };
        let context = Context {
            frame: Some(Frame {
                trace: "request-1".into(),
                span: "rank-1".into(),
                parent: Some("search-1".into()),
            }),
        };
        logger.record("one", &context, || json!({}));
        let first_bytes = logger.shared.queued_bytes.load(Ordering::Relaxed);
        logger.record("two", &context, || json!({}));
        assert_eq!(
            logger.shared.queued_bytes.load(Ordering::Relaxed),
            first_bytes
        );
        let writer = Writer {
            file,
            session: "queue-test".into(),
            shared,
            max_bytes: 64 * 1024,
            written_bytes: 0,
            written_events: 0,
            reported_losses: [0; 3],
            stopped: false,
        };
        std::thread::spawn(move || writer.run(receiver));
        let records = records(&logger);
        assert_eq!(logger.shared.queued_bytes.load(Ordering::Relaxed), 0);
        assert!(records.iter().any(|r| r["stage"] == "capture.loss" && r["data"]["counters"]["queueDropped"] == 1));
        let loss = records
            .iter()
            .find(|r| r["stage"] == "capture.loss")
            .unwrap();
        assert_eq!(loss["data"]["events"][0]["sequence"], 2);
        assert_eq!(loss["data"]["events"][0]["stage"], "two");
        assert_eq!(loss["data"]["events"][0]["trace"], "request-1");
        assert_eq!(loss["data"]["events"][0]["span"], "rank-1");
        assert_eq!(loss["data"]["events"][0]["parentSpan"], "search-1");
        assert_eq!(records.last().unwrap()["data"]["incomplete"], true);
    }

    #[test]
    fn queue_retains_a_full_burst_of_small_events() {
        // No reader runs until all 1,024 slots have been populated. This covers
        // bursts of cheap fit-step events without depending on OS scheduling.
        let dir = tempfile::tempdir().unwrap();
        let (logger, writer, receiver) = held_queue(dir.path(), QUEUE_EVENTS, QUEUE_MAX_BYTES);
        for index in 0..QUEUE_EVENTS {
            logger.record("fit.step", &Context::default(), || json!({"index": index}));
        }
        assert_eq!(
            logger.shared.queued.load(Ordering::Relaxed),
            QUEUE_EVENTS as u64
        );
        assert_eq!(logger.shared.queue_dropped.load(Ordering::Relaxed), 0);
        let reserved = logger.shared.queued_bytes.load(Ordering::Relaxed);
        assert!(reserved > 0 && reserved <= QUEUE_MAX_BYTES);
        logger.record("too_many", &Context::default(), || json!({}));
        assert_eq!(logger.shared.queued_bytes.load(Ordering::Relaxed), reserved);
        assert_eq!(logger.shared.queue_dropped.load(Ordering::Relaxed), 1);
        std::thread::spawn(move || writer.run(receiver));
        let records = records(&logger);
        assert_eq!(
            records.iter().filter(|r| r["stage"] == "fit.step").count(),
            QUEUE_EVENTS
        );
        assert_eq!(logger.shared.queued_bytes.load(Ordering::Relaxed), 0);
        assert!(
            records.iter().any(|r| r["stage"] == "capture.loss"
                && r["data"]["events"][0]["reason"] == "queue_full")
        );
    }

    #[test]
    fn queue_byte_limit_is_independent_of_slots_and_released_on_drain() {
        let dir = tempfile::tempdir().unwrap();
        let (logger, writer, receiver) = held_queue(dir.path(), QUEUE_EVENTS, 1500);
        let context = Context {
            frame: Some(Frame {
                trace: "byte-trace".into(),
                span: "byte-span".into(),
                parent: None,
            }),
        };
        logger.record("large", &context, || json!({"text": "x".repeat(1000)}));
        let reserved = logger.shared.queued_bytes.load(Ordering::Relaxed);
        assert!(reserved > 1000 && reserved <= 1500);
        logger.record("byte_limit", &context, || json!({"text": "x".repeat(1000)}));
        assert_eq!(logger.shared.queued_bytes.load(Ordering::Relaxed), reserved);
        assert_eq!(logger.shared.queued.load(Ordering::Relaxed), 1);
        assert_eq!(logger.shared.queue_dropped.load(Ordering::Relaxed), 1);
        assert_eq!(logger.shared.queue_byte_dropped.load(Ordering::Relaxed), 1);
        std::thread::spawn(move || writer.run(receiver));
        let first = records(&logger);
        let loss = first.iter().find(|r| r["stage"] == "capture.loss").unwrap();
        assert_eq!(loss["data"]["events"][0]["reason"], "queue_bytes");
        assert_eq!(loss["data"]["events"][0]["trace"], "byte-trace");
        assert_eq!(loss["data"]["events"][0]["span"], "byte-span");
        assert_eq!(logger.shared.queued_bytes.load(Ordering::Relaxed), 0);
        logger.record(
            "after_drain",
            &context,
            || json!({"text": "x".repeat(1000)}),
        );
        let after = records(&logger);
        assert!(after.iter().any(|r| r["stage"] == "after_drain"));
        assert_eq!(logger.shared.queue_dropped.load(Ordering::Relaxed), 1);
        assert_eq!(logger.shared.queued_bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn concurrent_reservations_cannot_exceed_the_queue_byte_limit() {
        let shared = Shared::default();
        let accepted = AtomicU64::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let shared = &shared;
                let accepted = &accepted;
                scope.spawn(move || {
                    for _ in 0..32 {
                        if shared.reserve_queue_bytes(16, 1024) {
                            accepted.fetch_add(1, Ordering::Relaxed);
                        }
                        assert!(shared.queued_bytes.load(Ordering::Relaxed) <= 1024);
                    }
                });
            }
        });
        assert_eq!(accepted.load(Ordering::Relaxed), 64);
        assert_eq!(shared.queued_bytes.load(Ordering::Relaxed), 1024);
        shared.release_queue_bytes(1024);
        assert_eq!(shared.queued_bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn disconnected_queue_returns_the_unsent_byte_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let (logger, _writer, receiver) = held_queue(dir.path(), QUEUE_EVENTS, QUEUE_MAX_BYTES);
        drop(receiver);
        logger.record(
            "disconnected",
            &Context::default(),
            || json!({"text": "hello"}),
        );
        assert_eq!(logger.shared.queued_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(logger.shared.queue_dropped.load(Ordering::Relaxed), 1);
        assert!(!logger.shared.accepting.load(Ordering::Relaxed));
    }

    #[test]
    fn file_cap_keeps_a_terminal_incomplete_record_and_stops_payload_work() {
        let dir = tempfile::tempdir().unwrap();
        let logger = test_logger(&dir, 8192, 4096);
        for _ in 0..4 {
            logger.record(
                "large",
                &Context::default(),
                || json!({"text": "x".repeat(2000)}),
            );
            assert!(logger.flush(FLUSH_TIMEOUT));
        }
        let records = records(&logger);
        assert!(fs::metadata(&logger.path).unwrap().len() <= 8192);
        assert_eq!(records.last().unwrap()["stage"], "capture.limit_reached");
        assert_eq!(records.last().unwrap()["data"]["incomplete"], true);
        assert!(!logger.shared.accepting.load(Ordering::Relaxed));
        logger.record("after_limit", &Context::default(), || {
            panic!("must not evaluate")
        });
    }

    #[cfg(unix)]
    #[test]
    fn capture_files_are_private_without_changing_existing_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("captures");
        fs::create_dir(&base).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();
        let logger = test_logger(&dir, 64 * 1024, 4096);
        assert_eq!(
            fs::metadata(&base).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(logger.path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&logger.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_destination_symlink_and_existing_session_directory() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        let link = dir.path().join("link");
        symlink(&target, &link).unwrap();
        assert!(private_file(&link, "test").is_err());
        let (_file, path) = private_file(&target, "test").unwrap();
        fs::write(&path, "existing").unwrap();
        assert!(private_file(&target, "test").is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "existing");
    }
}
