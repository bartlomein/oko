//! What this session has already been sent, so a repeat can be a stub.
use super::*;

/// What this server has already sent in the session, so a repeat can be a
/// citable one-line stub instead of the same source again. The server cannot
/// tell a subagent from its parent, nor see context compaction, so a repeat is
/// only stubbed while the earlier answer is recent (within `SEEN_WINDOW_BYTES`
/// of later output), only for long excerpts, never on an explicit request
/// (`symbols`, `mode`, a callers listing): asking by name always returns the
/// full text, and never in a search that overlapped another (see `Flight`),
/// since parallel calls often come from different subagents.
#[derive(Default)]
pub(super) struct Memory {
    /// Bytes of answers sent so far.
    pub(super) bytes: usize,
    /// Answers sent so far.
    pub(super) calls: usize,
    /// When the last answer was sent.
    pub(super) last: Option<Instant>,
    /// Excerpt `(path, start, end, text hash)` → `(bytes, calls)` when sent.
    pub(super) excerpts: std::collections::HashMap<(String, usize, usize, u64), (usize, usize)>,
    /// Listing key (`listing:Upload`, `usedby:Upload`) → `(bytes, calls)`.
    pub(super) listings: std::collections::HashMap<String, (usize, usize)>,
    /// The client session the prompt-submit hook last named: a new one
    /// (after `/clear`) starts from nothing.
    pub(super) session: Option<String>,
    /// The last prompt prefetched, hashed: a resent prompt is not searched twice.
    pub(super) last_prefetch: Option<u64>,
}
/// Output after which an earlier answer may no longer be in the agent's
/// context (about 30,000 tokens; OpenCode keeps the last 40,000 tokens of tool
/// output when it prunes), so it is sent again in full.
pub(super) const SEEN_WINDOW_BYTES: usize = 120_000;
/// Answers after which a repeat is sent in full again.
pub(super) const SEEN_WINDOW_CALLS: usize = 10;
/// A pause this long often means the context was compacted or cleared.
pub(super) const SEEN_IDLE: std::time::Duration = std::time::Duration::from_secs(600);
/// Shorter excerpts are cheaper to repeat than to stub.
pub(super) const SEEN_MIN_LINES: usize = 12;

/// The session memory, recovered if a panic poisoned its lock: it only
/// decides whether to repeat text, so a stale view is never worse than
/// failing the search.
pub(super) fn lock_memory(memory: &Mutex<Memory>) -> std::sync::MutexGuard<'_, Memory> {
    memory
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Memory {
    /// Stable JSON keys and ordering, including the state ordinary metrics omit.
    /// Called only inside a lazy diagnostic event while the existing lock is held.
    pub(super) fn diagnostic_snapshot(&self) -> Value {
        let mut excerpts: Vec<_> = self.excerpts.iter().collect();
        excerpts.sort_by(|a, b| a.0.cmp(b.0));
        let mut listings: Vec<_> = self.listings.iter().collect();
        listings.sort_by(|a, b| a.0.cmp(b.0));
        json!({
            "bytes": self.bytes, "calls": self.calls, "session": self.session,
            "lastPrefetchHash": self.last_prefetch,
            "lastAnswerAgeMs": self.last.map(|last| last.elapsed().as_millis() as u64),
            "excerpts": excerpts.into_iter().map(|((path, start, end, hash), (bytes, calls))|
                json!({"path": path, "startLine": start, "endLine": end,
                    "textHash": hash, "sentAtBytes": bytes, "sentAtCall": calls}))
                .collect::<Vec<_>>(),
            "listings": listings.into_iter().map(|(key, (bytes, calls))|
                json!({"key": key, "sentAtBytes": bytes, "sentAtCall": calls}))
                .collect::<Vec<_>>(),
            "policy": {"windowBytes": SEEN_WINDOW_BYTES, "windowCalls": SEEN_WINDOW_CALLS,
                "idleMs": SEEN_IDLE.as_millis() as u64, "minimumLines": SEEN_MIN_LINES}
        })
    }

    pub(super) fn key(excerpt: &oko::context::SourceExcerpt) -> (String, usize, usize, u64) {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        excerpt.text.hash(&mut hasher);
        (
            excerpt.path.clone(),
            excerpt.start_line,
            excerpt.end_line,
            hasher.finish(),
        )
    }
    pub(super) fn recent(&self, sent: Option<&(usize, usize)>) -> bool {
        sent.is_some_and(|(bytes, calls)| {
            self.bytes.saturating_sub(*bytes) <= SEEN_WINDOW_BYTES
                && self.calls.saturating_sub(*calls) < SEEN_WINDOW_CALLS
        })
    }
    /// Forget everything after a long pause.
    pub(super) fn expire(&mut self) {
        if self.last.is_some_and(|last| last.elapsed() > SEEN_IDLE) {
            diagnostics::event("memory.expired", || self.diagnostic_snapshot());
            *self = Memory::default();
        }
    }
    pub(super) fn now(&self) -> (usize, usize) {
        (self.bytes, self.calls)
    }
    /// An automatic listing or line: the stub if it was sent recently, else
    /// the text, its key added to `pending` for when the answer is sent.
    pub(super) fn once(
        &mut self,
        key: String,
        text: String,
        stub: String,
        pending: &mut Vec<String>,
    ) -> String {
        self.expire();
        if self.recent(self.listings.get(&key)) {
            diagnostics::event("memory.listing", || {
                json!({"key": key,
                "decision": "stub", "output": stub, "memory": self.diagnostic_snapshot()})
            });
            return stub;
        }
        diagnostics::event("memory.listing", || {
            json!({"key": key,
            "decision": "full", "output": text, "memory": self.diagnostic_snapshot()})
        });
        pending.push(key);
        text
    }
    /// Record listings and lines as sent, once the answer carrying them is.
    pub(super) fn commit(&mut self, keys: Vec<String>, at: (usize, usize)) {
        for key in keys {
            self.listings.insert(key, at);
        }
    }
}
