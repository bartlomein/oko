//! A chunk's source text, held in memory or read from the saved index.
//!
//! A snapshot of a large folder cannot keep every file's text in memory. A
//! chunk whose file is in the saved index holds only where its text is: the
//! file's content digest and its own lines. The first look at such a chunk
//! reads the file's text once and keeps it for as long as any chunk of the
//! file lives, so the borrowed `&str` stays valid and one request sees one
//! text. Whoever owns the snapshot lets kept text go by making new chunks
//! (`Chunk::without_kept_text`) once no request reads the old ones.
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt,
    ops::Deref,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

/// Counts every text that could not be read from a saved index, in this
/// process. A request compares it before and after to learn that part of
/// what it read was missing.
static FAILURES: AtomicU64 = AtomicU64::new(0);
pub fn text_failures() -> u64 {
    FAILURES.load(Ordering::Relaxed)
}
/// Count a read of the saved index that failed for something other than
/// text: its word lists.
pub(crate) fn note_unreadable() {
    FAILURES.fetch_add(1, Ordering::Relaxed);
}

/// The text saved for a content digest; an error when it is missing or
/// damaged.
type Read = Box<dyn Fn(&str) -> anyhow::Result<String> + Send + Sync>;

/// Reads file texts out of one saved index and counts what is kept of them.
pub(crate) struct SavedTexts {
    read: Read,
    /// Told the digest of content whose saved text let a reader down, so
    /// that the saved index stops offering it.
    forget: Box<dyn Fn(&str) + Send + Sync>,
    kept_bytes: AtomicUsize,
    failed: AtomicBool,
}
impl SavedTexts {
    pub(crate) fn new(
        read: impl Fn(&str) -> anyhow::Result<String> + Send + Sync + 'static,
        forget: impl Fn(&str) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            read: Box::new(read),
            forget: Box::new(forget),
            kept_bytes: AtomicUsize::new(0),
            failed: AtomicBool::new(false),
        })
    }
    /// Bytes of text read from the saved index and still kept by live chunks.
    pub(crate) fn kept_bytes(&self) -> usize {
        self.kept_bytes.load(Ordering::Relaxed)
    }
    /// A text could not be read: nothing built on this saved index can be
    /// trusted to show source until it is rebuilt from the files.
    pub(crate) fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }
    fn fail(&self, digest: &str) {
        (self.forget)(digest);
        self.failed.store(true, Ordering::Relaxed);
        FAILURES.fetch_add(1, Ordering::Relaxed);
    }
    fn load(&self, digest: &str) -> Lines {
        match (self.read)(digest) {
            Ok(text) => Lines::new(text),
            Err(_) => {
                self.fail(digest);
                Lines::default()
            }
        }
    }
}

/// One file's text with its line ends normalized to `\n` and no final line
/// end: exactly what joining its lines gives, so every chunk is a slice.
#[derive(Default)]
struct Lines {
    text: Box<str>,
    /// Where each line starts, then one past the end plus one: line `i` with
    /// its line end is `text[starts[i]..starts[i + 1]]`.
    starts: Box<[u32]>,
}
impl Lines {
    fn new(mut text: String) -> Self {
        if text.contains('\r') {
            // As chunking splits: `\r\n`, `\n` or `\r`, one final empty line dropped.
            let mut lines: Vec<&str> = super::patterns().lines.split(&text).collect();
            if lines.last() == Some(&"") {
                lines.pop();
            }
            let empty = lines.is_empty();
            text = lines.join("\n");
            if empty {
                return Self::default();
            }
        } else {
            if text.is_empty() {
                return Self::default();
            }
            if text.ends_with('\n') {
                text.pop();
            }
        }
        if u32::try_from(text.len() + 1).is_err() {
            return Self::default();
        }
        let mut starts = vec![0u32];
        starts.extend(memchr::memchr_iter(b'\n', text.as_bytes()).map(|at| at as u32 + 1));
        starts.push(text.len() as u32 + 1);
        Self {
            text: text.into_boxed_str(),
            starts: starts.into(),
        }
    }
    /// Lines `start..=end`, numbered from one, joined by `\n`.
    fn slice(&self, start: u32, end: u32) -> Option<&str> {
        let from = *self.starts.get(start.checked_sub(1)? as usize)? as usize;
        let to = *self.starts.get(end as usize)? as usize;
        (start <= end).then(|| &self.text[from..to - 1])
    }
    fn bytes(&self) -> usize {
        self.text.len() + self.starts.len() * 4
    }
}

/// One file of a saved index: where its text is, and the text once read.
pub(crate) struct SavedFile {
    texts: Arc<SavedTexts>,
    digest: Box<str>,
    kept: OnceLock<Lines>,
}
impl SavedFile {
    pub(crate) fn new(texts: &Arc<SavedTexts>, digest: &str) -> Arc<Self> {
        Arc::new(Self {
            texts: Arc::clone(texts),
            digest: digest.into(),
            kept: OnceLock::new(),
        })
    }
    fn lines(&self) -> &Lines {
        self.kept.get_or_init(|| {
            let lines = self.texts.load(&self.digest);
            self.texts
                .kept_bytes
                .fetch_add(lines.bytes(), Ordering::Relaxed);
            lines
        })
    }
    fn slice(&self, start: u32, end: u32) -> &str {
        self.lines().slice(start, end).unwrap_or_else(|| {
            // The saved text is shorter than the record it was saved with.
            // An unreadable text was counted when it was read.
            if !self.lines().starts.is_empty() {
                self.texts.fail(&self.digest);
            }
            ""
        })
    }
    /// Whether this file's text has been read and is kept.
    fn is_kept(&self) -> bool {
        self.kept.get().is_some()
    }
    /// The same file with nothing kept.
    fn forgotten(&self) -> Arc<Self> {
        Self::new(&self.texts, &self.digest)
    }
}
impl Drop for SavedFile {
    fn drop(&mut self) {
        if let Some(lines) = self.kept.get() {
            self.texts
                .kept_bytes
                .fetch_sub(lines.bytes(), Ordering::Relaxed);
        }
    }
}

/// A chunk's source text. Reads as a `str`.
#[derive(Clone)]
pub struct Text(Kind);
#[derive(Clone)]
enum Kind {
    Held(String),
    Saved {
        file: Arc<SavedFile>,
        start: u32,
        end: u32,
    },
}
impl Text {
    /// Lines `start..=end` of a file in a saved index.
    pub(crate) fn saved(file: &Arc<SavedFile>, start: usize, end: usize) -> Option<Self> {
        Some(Self(Kind::Saved {
            file: Arc::clone(file),
            start: u32::try_from(start).ok()?,
            end: u32::try_from(end).ok()?,
        }))
    }
    pub fn as_str(&self) -> &str {
        match &self.0 {
            Kind::Held(text) => text,
            Kind::Saved { file, start, end } => file.slice(*start, *end),
        }
    }
    pub fn into_string(self) -> String {
        match self.0 {
            Kind::Held(text) => text,
            saved => Text(saved).as_str().to_owned(),
        }
    }
    /// The file of a saved index this text is read from.
    pub(crate) fn saved_file(&self) -> Option<&Arc<SavedFile>> {
        match &self.0 {
            Kind::Held(_) => None,
            Kind::Saved { file, .. } => Some(file),
        }
    }
    /// Bytes this text keeps in memory: its own, or the whole file's once
    /// read from the saved index (counted for each of the file's chunks).
    pub(crate) fn kept_bytes(&self) -> usize {
        match &self.0 {
            Kind::Held(text) => text.len(),
            Kind::Saved { file, .. } => file.kept.get().map_or(0, Lines::bytes),
        }
    }
    /// The same lines read from `file` instead.
    fn moved_to(&self, file: &Arc<SavedFile>) -> Self {
        match &self.0 {
            Kind::Held(text) => Self(Kind::Held(text.clone())),
            Kind::Saved { start, end, .. } => Self(Kind::Saved {
                file: Arc::clone(file),
                start: *start,
                end: *end,
            }),
        }
    }
}

/// Copies of `chunks` that keep no text read from a saved index: the first
/// look at one reads its file again. Text held in memory is copied.
pub(crate) fn without_kept_text(chunks: &[super::Chunk]) -> Vec<super::Chunk> {
    let mut last: Option<(*const SavedFile, Arc<SavedFile>)> = None;
    chunks
        .iter()
        .map(|chunk| {
            let text = match chunk.text.saved_file() {
                Some(file) if file.is_kept() => {
                    let address = Arc::as_ptr(file);
                    if last.as_ref().is_none_or(|(known, _)| *known != address) {
                        last = Some((address, file.forgotten()));
                    }
                    chunk.text.moved_to(&last.as_ref().expect("set above").1)
                }
                _ => chunk.text.clone(),
            };
            super::Chunk {
                path: chunk.path.clone(),
                text,
                ..*chunk
            }
        })
        .collect()
}

/// The text of each chunk of `run`, usually one file's chunks. What has to
/// be read from the saved index for it is let go when the result is dropped,
/// not kept with the chunks: for passes over many files that keep no text.
pub fn passing_texts<'a>(run: impl IntoIterator<Item = &'a super::Chunk>) -> PassingTexts<'a> {
    let run: Vec<&super::Chunk> = run.into_iter().collect();
    let mut read: Vec<(*const SavedFile, Lines)> = Vec::new();
    for chunk in &run {
        if let Some(file) = chunk.text.saved_file()
            && !file.is_kept()
            && !read.iter().any(|(known, _)| *known == Arc::as_ptr(file))
        {
            read.push((Arc::as_ptr(file), file.texts.load(&file.digest)));
        }
    }
    PassingTexts { run, read }
}
pub struct PassingTexts<'a> {
    run: Vec<&'a super::Chunk>,
    read: Vec<(*const SavedFile, Lines)>,
}
impl<'a> PassingTexts<'a> {
    /// Each chunk of the run with its text.
    pub fn iter(&self) -> impl Iterator<Item = (&'a super::Chunk, &str)> {
        (0..self.run.len()).map(|index| (self.run[index], self.get(index)))
    }
    /// The text of the run's chunk at `index`.
    pub fn get(&self, index: usize) -> &str {
        let text = &self.run[index].text;
        if let Kind::Saved { file, start, end } = &text.0
            && let Some((_, lines)) = self
                .read
                .iter()
                .find(|(known, _)| *known == Arc::as_ptr(file))
        {
            return lines.slice(*start, *end).unwrap_or_else(|| {
                if !lines.starts.is_empty() {
                    file.texts.fail(&file.digest);
                }
                ""
            });
        }
        text.as_str()
    }
}

impl Default for Text {
    fn default() -> Self {
        Self(Kind::Held(String::new()))
    }
}
impl Deref for Text {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}
impl AsRef<str> for Text {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}
impl From<String> for Text {
    fn from(text: String) -> Self {
        Self(Kind::Held(text))
    }
}
impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self(Kind::Held(text.to_owned()))
    }
}
impl From<&String> for Text {
    fn from(text: &String) -> Self {
        Self(Kind::Held(text.clone()))
    }
}
impl From<Text> for String {
    fn from(text: Text) -> Self {
        text.into_string()
    }
}
impl fmt::Display for Text {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), formatter)
    }
}
impl fmt::Debug for Text {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), formatter)
    }
}
impl PartialEq for Text {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}
impl Eq for Text {}
impl PartialEq<str> for Text {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}
impl PartialEq<&str> for Text {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}
impl PartialEq<String> for Text {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other
    }
}
impl PartialEq<Text> for &str {
    fn eq(&self, other: &Text) -> bool {
        *self == other.as_str()
    }
}
impl PartialEq<Text> for String {
    fn eq(&self, other: &Text) -> bool {
        self == other.as_str()
    }
}
impl Serialize for Text {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}
impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::Chunk;
    use std::sync::Mutex;

    /// A saved index of one text, counting reads.
    fn saved(text: &'static str) -> (Arc<SavedTexts>, Arc<Mutex<usize>>) {
        let reads = Arc::new(Mutex::new(0));
        let counted = Arc::clone(&reads);
        let texts = SavedTexts::new(
            move |digest| {
                *counted.lock().unwrap() += 1;
                if digest == "missing" {
                    anyhow::bail!("no such text");
                }
                Ok(text.to_owned())
            },
            |_| {},
        );
        (texts, reads)
    }
    fn chunk(file: &Arc<SavedFile>, start: usize, end: usize) -> Chunk {
        Chunk {
            path: "a.rs".into(),
            start_line: start,
            end_line: end,
            text: Text::saved(file, start, end).unwrap(),
            lexical_score: 0.0,
        }
    }

    #[test]
    fn saved_text_is_cut_as_chunking_joins_lines() {
        for (text, lines) in [
            ("one\ntwo\nthree\n", vec!["one", "two", "three"]),
            ("one\ntwo\nthree", vec!["one", "two", "three"]),
            ("one\r\ntwo\rthree\r\n", vec!["one", "two", "three"]),
            ("one\n\n", vec!["one", ""]),
            ("\n", vec![""]),
        ] {
            let (texts, _) = saved(text);
            let file = SavedFile::new(&texts, "d");
            for start in 1..=lines.len() {
                for end in start..=lines.len() {
                    assert_eq!(
                        chunk(&file, start, end).text,
                        lines[start - 1..end].join("\n"),
                        "{text:?} {start}..={end}"
                    );
                }
            }
            assert!(!texts.failed());
        }
    }

    #[test]
    fn a_file_is_read_once_and_kept_until_its_chunks_are_remade() {
        let (texts, reads) = saved("one\ntwo\nthree\n");
        let file = SavedFile::new(&texts, "d");
        let chunks = vec![chunk(&file, 1, 2), chunk(&file, 2, 3)];
        drop(file);
        assert_eq!((texts.kept_bytes(), *reads.lock().unwrap()), (0, 0));
        assert_eq!(chunks[1].text, "two\nthree");
        assert_eq!(chunks[0].text, "one\ntwo");
        assert_eq!(*reads.lock().unwrap(), 1);
        assert!(texts.kept_bytes() > 0);
        // A copy shares what is kept.
        let copy = chunks[0].clone();
        assert_eq!(copy.text, "one\ntwo");
        assert_eq!(*reads.lock().unwrap(), 1);
        // New chunks keep nothing; the old ones still read what they kept.
        let fresh = without_kept_text(&chunks);
        assert_eq!(chunks[0].text, "one\ntwo");
        drop((chunks, copy));
        assert_eq!(texts.kept_bytes(), 0);
        assert_eq!(fresh[0].text, "one\ntwo");
        assert_eq!(fresh[1].text, "two\nthree");
        assert_eq!(*reads.lock().unwrap(), 2);
    }

    #[test]
    fn a_passing_read_keeps_nothing() {
        let (texts, reads) = saved("one\ntwo\nthree\n");
        let file = SavedFile::new(&texts, "d");
        let chunks = vec![chunk(&file, 1, 2), chunk(&file, 2, 3)];
        {
            let passing = passing_texts(&chunks);
            assert_eq!(passing.get(0), "one\ntwo");
            assert_eq!(passing.get(1), "two\nthree");
        }
        assert_eq!((texts.kept_bytes(), *reads.lock().unwrap()), (0, 1));
        // Held text and text already kept are read where they are.
        assert_eq!(chunks[0].text, "one\ntwo");
        let passing = passing_texts(&chunks);
        assert_eq!(passing.get(1), "two\nthree");
        assert_eq!(*reads.lock().unwrap(), 2);
    }

    #[test]
    fn missing_or_short_saved_text_reads_empty_and_is_counted() {
        let before = text_failures();
        let (texts, _) = saved("one\n");
        let missing = SavedFile::new(&texts, "missing");
        assert_eq!(chunk(&missing, 1, 1).text, "");
        assert!(texts.failed());
        assert!(text_failures() > before);
        let (texts, _) = saved("one\n");
        let short = SavedFile::new(&texts, "d");
        assert_eq!(chunk(&short, 1, 1).text, "one");
        assert!(!texts.failed());
        assert_eq!(chunk(&short, 1, 2).text, "");
        assert!(texts.failed());
    }
}
