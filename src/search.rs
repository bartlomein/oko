mod postings;
mod text;
use crate::{ranking::RankingIntent, stemmer::stemmer};
use anyhow::{Context, Result, bail};
#[cfg(test)]
pub(crate) use postings::groups;
pub(crate) use postings::{BLOCK_FILES, FileMeta, Kind, Lists, Postings, StoredIndex, edit_block};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::Path,
    process::Command,
    sync::{
        Arc, OnceLock, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering as AtomicOrdering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
pub use text::{PassingTexts, Text, passing_texts, text_failures};
pub(crate) use text::{SavedFile, SavedTexts, note_unreadable, without_kept_text};

pub const MAX_FILE_BYTES: usize = 256 * 1024;
/// A file over the lexical cap in a parsed language is indexed by its
/// definitions only. Lines longer than this on average mean a minified or
/// generated file, which has no definitions worth chunking.
pub const MINIFIED_LINE_BYTES: usize = 200;
/// The size a file may have and still be read: the lexical cap for every
/// file, the parser's cap for the languages it understands.
pub fn file_byte_limit(path: &str) -> usize {
    if DATA_EXTENSIONS.contains(&extension(path).as_str()) {
        DATA_FILE_BYTES
    } else if crate::navigation::supports(path) {
        crate::navigation::PARSED_FILE_BYTES.max(MAX_FILE_BYTES)
    } else {
        MAX_FILE_BYTES
    }
}
/// Rows and records, not code: read only while small.
pub const DATA_FILE_BYTES: usize = 64 * 1024;
const DATA_EXTENSIONS: &[&str] = &["csv", "tsv", "jsonl", "ndjson", "log"];
/// Shipped as one long line when built; `is_minified` decides from the text.
const MINIFIABLE_EXTENSIONS: &[&str] = &["js", "mjs", "cjs", "css"];
/// Below this a long line is a short file, not a bundle.
pub const MINIFIED_FILE_BYTES: usize = 8 * 1024;
fn extension(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default()
}
/// Over the lexical cap: chunk only its definitions, and only if it is not
/// minified.
pub fn is_big_source(path: &str, text: &str) -> bool {
    text.len() > MAX_FILE_BYTES && text.len() <= file_byte_limit(path)
}
/// Why a discovered file is not in the index. Decided from metadata alone, so
/// the coverage line costs no second read of the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// Larger than `file_byte_limit`.
    OverSize,
    /// Binary, not UTF-8, blank, minified or unreadable.
    Unreadable,
}
/// Lockfiles without the `lock` extension.
const LOCKFILES: &[&str] = &[
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "go.sum",
];
/// Never source, by name alone: such a file is not opened. Binary formats,
/// lockfiles, source maps and files named as minified.
pub fn not_source(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let extension = extension(path);
    BINARY_EXTENSIONS.contains(&extension.as_str())
        || extension == "map"
        || LOCKFILES.contains(&name.as_str())
        || [".min.js", ".min.mjs", ".min.cjs", ".min.css"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}
/// Extensions that are never source, whatever their size.
const BINARY_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "avif", "ico", "bmp", "svgz", "pdf", "zip", "gz", "tgz",
    "bz2", "xz", "zst", "7z", "jar", "war", "class", "wasm", "so", "dylib", "dll", "exe", "bin",
    "dat", "db", "sqlite", "woff", "woff2", "ttf", "otf", "eot", "mp3", "mp4", "mov", "webm",
    "ogg", "wav", "flac", "psd", "ai", "heic", "icns", "pyc", "o", "a", "lock",
];
pub fn skip_reason(root: &Path, file: &str) -> (SkipReason, u64) {
    let binary = file.rsplit('.').next().is_some_and(|extension| {
        BINARY_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
    });
    match fs::metadata(root.join(file)) {
        Ok(metadata) if !binary && metadata.len() > file_byte_limit(file) as u64 => {
            (SkipReason::OverSize, metadata.len())
        }
        Ok(metadata) => (SkipReason::Unreadable, metadata.len()),
        Err(_) => (SkipReason::Unreadable, 0),
    }
}
pub fn is_minified(text: &str) -> bool {
    let lines = text.bytes().filter(|b| *b == b'\n').count().max(1);
    text.len() / lines > MINIFIED_LINE_BYTES
}
pub const CHUNK_LINES: usize = 40;
pub const CHUNK_OVERLAP: usize = 5;
pub const FUNCTION_CHUNK_LINES: usize = 120;
// 60 since 2026-09-25, with `ranking::MAX_ITEMS`; see the note there.
pub const SHORTLIST_LIMIT: usize = 60;
pub const RESULT_LIMIT: usize = 5;
// Retrieve broadly in memory (twice the shortlist), then keep the bounded
// Jev request.
const RETRIEVAL_WINDOW: usize = 2 * SHORTLIST_LIMIT;
const RRF_CONSTANT: f64 = 60.0;
// Implementation searches protect half the bounded reranking request for
// source matches. The other half remains available to the broad ranking so
// prose and unsupported source formats can still supply useful evidence.
const IMPLEMENTATION_SOURCE_SLOTS: usize = SHORTLIST_LIMIT / 2;
// A helper a few lines long has too few words to rank on its own, yet it is
// often what a question about its larger neighbour also needs.
const NEIGHBOR_SOURCES: usize = 5;
const NEIGHBOR_SLOTS: usize = 4;
// A short helper shares its chunk with whatever follows it, such as the start
// of a test module. Larger neighbours rank on their own words.
const NEIGHBOR_LINES: usize = 60;
const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "by", "do", "does", "for", "how", "in", "is", "it", "its", "of", "on",
    "or", "the", "this", "that", "to", "what", "when", "where", "which", "who", "why",
];
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Chunk {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub text: Text,
    pub lexical_score: f64,
}
struct Patterns {
    acronym: Regex,
    camel: Regex,
    words: Regex,
    lines: Regex,
    extension: Regex,
    declaration: Regex,
    comment: Regex,
    symbol: Regex,
    symbol_extension: Regex,
    test_path: Regex,
    typed_symbol: Regex,
    typed_extension: Regex,
}
fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| {
        // ECMAScript whitespace, excluding Rust regex's additional U+0085.
        let ws = "[\\t\\n\\v\\f\\r \\u{00a0}\\u{1680}\\u{2000}-\\u{200a}\\u{2028}\\u{2029}\\u{202f}\\u{205f}\\u{3000}\\u{feff}]";
        Patterns {
            // Deliberately conservative declaration hints, not a language parser.
            // Unsupported syntax still receives ordinary content/path ranking.
            typed_extension: Regex::new(r"\.(?:java|cs|c|h|cc|cpp|hpp)$").unwrap(),
            typed_symbol: Regex::new(r"(?m)^[ \t]*(?:[A-Za-z_][A-Za-z0-9_.<>,?\[\]:*&]*[ \t]+)+([A-Za-z_][A-Za-z0-9_]*)[ \t]*\([^;\n]*\)[ \t]*(?:\{|throws\b)").unwrap(),
            symbol_extension: Regex::new(r"\.(?:rs|[cm]?js|jsx|ts|tsx|py|go|java|cs|c|h|cc|cpp|hpp|rb|php|swift|kt)$").unwrap(),
            // Conventional test locations and file names across ecosystems; a
            // naming hint, never a parse of the file.
            // `test_x.py` is a test; `test_helpers.go` is code (Go tests are
            // `_test.go`). The last alternative is the JVM and C# habit of
            // `FooTest.java`, `FooTests.kt` or `TestFoo.scala` beside the
            // code (case matters).
            test_path: Regex::new(r"(?i)(?:^|/)(?:tests?|__tests__|spec|specs|testdata|fixtures)/|(?:^|/)test_[^/]*\.(?:py|pyi|rb|php|js|jsx|ts|tsx|mjs|cjs|rs|ex|exs)$|[._-](?:test|tests|spec)\.[a-z0-9]+$|_test\.[a-z0-9]+$|(?-i:(?:^|/)(?:Test[A-Z][^/]*|[^/]+Tests?)\.(?:java|kt|kts|scala|cs)$)").unwrap(),
            // Functions, methods, arrow constants (with or without a type
            // annotation) and the type-level declarations of every supported
            // language: `class`, `struct`, `impl Trait for X`, `module`...
            symbol: Regex::new(r"(?m)^\s*(?:(?:pub(?:\([^)]*\))?|async|unsafe|const|export|default|public|private|protected|static|final|override|abstract|internal|open|suspend|sealed|data|declare|readonly)\s+)*(?:(?:fn|function\*?|def|fun)\s+([A-Za-z_][A-Za-z0-9_]*)|func\s+(?:\([^\n)]*\)\s*)?([A-Za-z_][A-Za-z0-9_]*)|(?:const|let|var)\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=\n]+)?=\s*(?:async\s+)?(?:\([^\n)]*\)\s*=>|[A-Za-z_][A-Za-z0-9_]*\s*=>|\([^\n)]*$)|(?:class|struct|enum|interface|trait|module|object|protocol|record|union)\s+([A-Za-z_][A-Za-z0-9_]*)|impl(?:<[^>\n]*>)?\s+(?:[A-Za-z_][A-Za-z0-9_:<>, ]*\s+for\s+)?([A-Za-z_][A-Za-z0-9_]*)|type\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?:<[^>\n]*>)?\s*=)").unwrap(),
            acronym: Regex::new("([A-Z]+)([A-Z][a-z])").unwrap(),
            camel: Regex::new("([a-z0-9])([A-Z])").unwrap(),
            words: Regex::new("[a-z0-9]+").unwrap(),
            lines: Regex::new("\\r\\n|\\n|\\r").unwrap(),
            extension: Regex::new(r"\.(?:rs|[cm]?js|jsx|ts|tsx|py)$").unwrap(),
            declaration: Regex::new(&format!(r"^{ws}*(?:(?:pub(?:\([^)]*\))?|async|unsafe|const|export|default){ws}+)*(?:fn|function\*?|def){ws}+[A-Za-z0-9_]+")).unwrap(),
            comment: Regex::new(&format!(r"^{ws}*(?://|#|/\*\*|\*)")).unwrap(),
        }
    })
}
/// A conventional test location or file name; a naming hint, not a parse.
/// A chunk's lines with their file line numbers, or `None` when its text
/// does not match its line range (a malformed or partial chunk).
pub fn chunk_lines(chunk: &Chunk) -> Option<impl Iterator<Item = (usize, &str)>> {
    chunk_lines_of(chunk, &chunk.text)
}
/// `chunk_lines` over `text`, which is the chunk's text read elsewhere (see
/// `passing_texts`).
pub fn chunk_lines_of<'t>(
    chunk: &Chunk,
    text: &'t str,
) -> Option<impl Iterator<Item = (usize, &'t str)> + use<'t>> {
    if chunk.start_line == 0
        || chunk.end_line < chunk.start_line
        || text.split('\n').count() != chunk.end_line - chunk.start_line + 1
    {
        return None;
    }
    let start = chunk.start_line;
    Some(
        text.split('\n')
            .enumerate()
            .map(move |(offset, text)| (start + offset, text)),
    )
}
/// Where each file's chunks sit in a chunk array that is sorted by path.
pub(crate) struct FileRanges {
    /// The first chunk of each file, in order, then the number of chunks.
    starts: Vec<u32>,
    /// Each file's names, in the same order, when known.
    tokens: Option<Vec<RecordedNames>>,
    /// Whose word numbers those names are.
    words: WordNumbers,
}
/// What a file's record knows of its names: each list sorted, distinct
/// word numbers.
#[derive(Clone)]
pub(crate) struct RecordedNames {
    /// Every ASCII identifier token of the file's chunks.
    pub identifiers: Arc<[u32]>,
    /// The names that link files (`connected::declared_names`).
    pub declared: Arc<[u32]>,
    /// The names a definition lookup's cheap filter finds here
    /// (`context::candidate_names`).
    pub candidates: Arc<[u32]>,
    /// The names of the declarations a reading of the file finds
    /// (`context::declaration_names`); empty when it has no candidates.
    pub definitions: Arc<[u32]>,
}
/// Which table a record's word numbers come from.
#[derive(Clone)]
pub(crate) enum WordNumbers {
    /// This process's own.
    Process,
    /// The saved index's.
    Stored(Arc<StoredIndex>),
}
impl WordNumbers {
    /// The number of each word, where it has one. `None`: not known now.
    fn numbers(&self, words: &[&str]) -> Option<Vec<Option<u32>>> {
        match self {
            Self::Process => Some(words.iter().map(|word| known_word(word)).collect()),
            Self::Stored(index) => index.numbers(words),
        }
    }
    /// The words behind numbers, in the order given; empty for an unknown
    /// number. `None`: they cannot be read now.
    pub(crate) fn names_of(&self, numbers: &[u32]) -> Option<Vec<Arc<str>>> {
        match self {
            Self::Process => {
                let words = words_table().read().unwrap_or_else(PoisonError::into_inner);
                Some(
                    numbers
                        .iter()
                        .map(|&id| {
                            words
                                .names
                                .get(id as usize)
                                .cloned()
                                .unwrap_or_else(|| Arc::from(""))
                        })
                        .collect(),
                )
            }
            Self::Stored(index) => Some(index.names(numbers)?.into_iter().map(Arc::from).collect()),
        }
    }
}
type RangeRegistry = RwLock<HashMap<usize, (usize, Arc<FileRanges>)>>;
/// File ranges of the chunk arrays of live snapshots, by the array's address.
fn range_registry() -> &'static RangeRegistry {
    static RANGES: OnceLock<RangeRegistry> = OnceLock::new();
    RANGES.get_or_init(RwLock::default)
}
/// Keeps a chunk array's file ranges findable by `file_chunks`. Dropping it
/// forgets them; do that before the array is changed or freed.
pub(crate) struct RegisteredRanges {
    address: usize,
}
impl Drop for RegisteredRanges {
    fn drop(&mut self) {
        range_registry()
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.address);
    }
}
/// Record where each file's chunks sit in `chunks`, so `file_chunks` need
/// not walk all of them. `None` (and nothing recorded) unless the array is
/// in strictly ascending path order with each file's chunks together.
///
/// `files`: the path, chunk count and names of every file with a record, in
/// order, with the table their word numbers come from.
pub(crate) fn register_file_ranges<'a>(
    chunks: &[Chunk],
    files: impl IntoIterator<Item = (&'a str, usize, RecordedNames)>,
    words: WordNumbers,
) -> Option<RegisteredRanges> {
    if chunks.is_empty() || u32::try_from(chunks.len()).is_err() {
        return None;
    }
    let mut starts = vec![0u32];
    for (index, pair) in chunks.windows(2).enumerate() {
        match compare_text(&pair[0].path, &pair[1].path) {
            Ordering::Equal => {}
            Ordering::Less => starts.push(index as u32 + 1),
            Ordering::Greater => return None,
        }
    }
    starts.push(chunks.len() as u32);
    // The records of the files that have chunks, which must be these files
    // in this order; otherwise token lookups are left to a walk.
    let mut tokens = Vec::with_capacity(starts.len() - 1);
    let mut aligned = true;
    for (path, count, names) in files.into_iter().filter(|(_, count, _)| *count > 0) {
        let at = tokens.len();
        aligned &= at + 1 < starts.len()
            && chunks[starts[at] as usize].path == path
            && (starts[at + 1] - starts[at]) as usize == count;
        tokens.push(names);
    }
    let tokens = (aligned && tokens.len() + 1 == starts.len()).then_some(tokens);
    let address = chunks.as_ptr() as usize;
    range_registry()
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            address,
            (
                chunks.len(),
                Arc::new(FileRanges {
                    starts,
                    tokens,
                    words,
                }),
            ),
        );
    Some(RegisteredRanges { address })
}
fn recorded_ranges(corpus: &[Chunk]) -> Option<Arc<FileRanges>> {
    range_registry()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&(corpus.as_ptr() as usize))
        .filter(|(length, _)| *length == corpus.len())
        .map(|(_, ranges)| Arc::clone(ranges))
}
/// Each file's chunks, for the files of `corpus` whose text holds `token` as
/// a whole ASCII identifier (bounded by anything outside `[A-Za-z0-9_]`), in
/// corpus order. `None` when that is not known without reading the text:
/// `token` is not such an identifier, or `corpus` is not a snapshot's chunk
/// array. The caller then walks every chunk.
pub fn chunks_with_token<'a>(corpus: &'a [Chunk], token: &str) -> Option<Vec<&'a [Chunk]>> {
    if token.is_empty()
        || !token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return None;
    }
    let ranges = recorded_ranges(corpus)?;
    let tokens = ranges.tokens.as_ref()?;
    // Every token of every recorded file has a number; no number, no file.
    let Some(id) = ranges.words.numbers(&[token])?[0] else {
        return Some(Vec::new());
    };
    Some(
        tokens
            .iter()
            .enumerate()
            .filter(|(_, names)| names.identifiers.binary_search(&id).is_ok())
            .map(|(file, _)| {
                &corpus[ranges.starts[file] as usize..ranges.starts[file + 1] as usize]
            })
            .collect(),
    )
}
/// What a snapshot's records know of one file without reading its text.
pub(crate) struct FileNames<'a> {
    /// The file's chunks in the corpus.
    pub chunks: std::ops::Range<usize>,
    pub path: &'a str,
    /// Names the file declares (`connected::declared_names`), as word numbers.
    pub declared: Arc<[u32]>,
    /// Every ASCII identifier token of its chunks, as sorted word numbers.
    pub identifiers: Arc<[u32]>,
}
/// Every file of a snapshot's chunk array, in corpus order, and what gives
/// the words behind their numbers. `None` when `corpus` is not such an
/// array: the caller reads the text instead.
pub(crate) fn recorded_names(corpus: &[Chunk]) -> Option<(Vec<FileNames<'_>>, WordNumbers)> {
    let ranges = recorded_ranges(corpus)?;
    let tokens = ranges.tokens.as_ref()?;
    Some((
        tokens
            .iter()
            .enumerate()
            .map(|(file, names)| {
                let chunks = ranges.starts[file] as usize..ranges.starts[file + 1] as usize;
                FileNames {
                    path: &corpus[chunks.start].path,
                    chunks,
                    declared: Arc::clone(&names.declared),
                    identifiers: Arc::clone(&names.identifiers),
                }
            })
            .collect(),
        ranges.words.clone(),
    ))
}

/// As `chunks_with_token`, for the files that hold any of `tokens`: each file
/// once, in corpus order. `None` when any one of them cannot be looked up.
pub fn chunks_with_any_token<'a, 't>(
    corpus: &'a [Chunk],
    tokens: impl IntoIterator<Item = &'t str>,
) -> Option<Vec<&'a [Chunk]>> {
    let tokens: Vec<&str> = tokens.into_iter().collect();
    // With many tokens, each file's tokens are looked up among them rather
    // than each of them among every file's.
    const MANY: usize = 32;
    if tokens.len() > MANY {
        if tokens.iter().any(|token| {
            token.is_empty()
                || !token
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        }) {
            return None;
        }
        let ranges = recorded_ranges(corpus)?;
        let files = ranges.tokens.as_ref()?;
        let wanted: HashSet<u32> = ranges
            .words
            .numbers(&tokens)?
            .into_iter()
            .flatten()
            .collect();
        return Some(
            files
                .iter()
                .enumerate()
                .filter(|(_, names)| names.identifiers.iter().any(|id| wanted.contains(id)))
                .map(|(file, _)| {
                    &corpus[ranges.starts[file] as usize..ranges.starts[file + 1] as usize]
                })
                .collect(),
        );
    }
    let mut runs: Vec<&[Chunk]> = Vec::new();
    for token in tokens {
        runs.extend(chunks_with_token(corpus, token)?);
    }
    // Runs are parts of one array, so their addresses give corpus order.
    runs.sort_unstable_by_key(|run| run.as_ptr() as usize);
    runs.dedup_by_key(|run| run.as_ptr() as usize);
    Some(runs)
}
/// Each file's chunks, for the files of `corpus` whose record lists any of
/// `names` among its candidates (`context::candidate_names`), in corpus
/// order, and whether any of them names a declaration that a reading of the
/// file finds (`context::declaration_names`). No text is read. `None` when
/// `corpus` is not a snapshot's chunk array or the names cannot be looked up
/// now: the caller reads the text instead.
pub fn chunks_defining_any<'a, 't>(
    corpus: &'a [Chunk],
    names: impl IntoIterator<Item = &'t str>,
) -> Option<Vec<(&'a [Chunk], bool)>> {
    let ranges = recorded_ranges(corpus)?;
    let files = ranges.tokens.as_ref()?;
    let names: Vec<&str> = names.into_iter().collect();
    // Every name a record lists has a number; no number, no file.
    let mut wanted: Vec<u32> = ranges
        .words
        .numbers(&names)?
        .into_iter()
        .flatten()
        .collect();
    wanted.sort_unstable();
    // The shorter list is looked up in the longer.
    let any = |held: &[u32]| {
        let (few, many) = if held.len() < wanted.len() {
            (held, &wanted[..])
        } else {
            (&wanted[..], held)
        };
        few.iter().any(|id| many.binary_search(id).is_ok())
    };
    Some(
        files
            .iter()
            .enumerate()
            .filter(|(_, held)| any(&held.candidates))
            .map(|(file, held)| {
                (
                    &corpus[ranges.starts[file] as usize..ranges.starts[file + 1] as usize],
                    any(&held.definitions),
                )
            })
            .collect(),
    )
}
/// The chunks of `path` in `corpus`, in corpus order. A snapshot's chunk
/// array is looked up by its recorded file ranges; any other slice is walked.
pub fn file_chunks<'a, 'p>(
    corpus: &'a [Chunk],
    path: &'p str,
) -> impl Iterator<Item = &'a Chunk> + use<'a, 'p> {
    let range = match recorded_ranges(corpus) {
        Some(ranges) => {
            let files = ranges.starts.len() - 1;
            let file = ranges.starts[..files].partition_point(|&start| {
                compare_text(&corpus[start as usize].path, path) == Ordering::Less
            });
            if file < files && corpus[ranges.starts[file] as usize].path == path {
                ranges.starts[file] as usize..ranges.starts[file + 1] as usize
            } else {
                0..0
            }
        }
        None => 0..corpus.len(),
    };
    corpus[range].iter().filter(move |chunk| chunk.path == path)
}
/// One file's lines by number, rebuilt from the chunks of `path`. `None`
/// when a chunk's text does not match its line range, two chunks disagree
/// about a line, the chunks hold more than `max_bytes`, or `deadline` passes.
pub fn file_lines<'a>(
    corpus: &'a [Chunk],
    path: &str,
    max_bytes: usize,
    deadline: Option<std::time::Instant>,
) -> Option<std::collections::BTreeMap<usize, &'a str>> {
    let mut lines = std::collections::BTreeMap::new();
    let mut bytes = 0usize;
    for chunk in file_chunks(corpus, path) {
        bytes += chunk.text.len();
        if bytes > max_bytes || deadline.is_some_and(|end| std::time::Instant::now() > end) {
            return None;
        }
        for (line, text) in chunk_lines(chunk)? {
            if lines.insert(line, text).is_some_and(|old| old != text) {
                return None;
            }
        }
    }
    Some(lines)
}

pub fn is_test_path(path: &str) -> bool {
    patterns().test_path.is_match(path)
}
pub fn tokenize(value: &str) -> Vec<String> {
    let p = patterns();
    let a = p.acronym.replace_all(value, "$1 $2");
    let b = p.camel.replace_all(&a, "$1 $2").to_lowercase();
    p.words
        .find_iter(&b)
        .map(|m| m.as_str().to_owned())
        .collect()
}
/// Which lines of a run of source lines import or declare dependencies:
/// `import`, `from … import`, `use`, `require`, `package`, and the lines of a
/// multi-line import. They name what a question asks about without doing any
/// of it, so they must not decide which code an answer shows.
pub fn import_lines(path: &str, lines: &[&str]) -> Vec<bool> {
    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Script,
        Python,
        Rust,
        Go,
        Jvm,
        Ruby,
        Other,
    }
    // An import still open after this many lines was not one.
    const OPEN_LINES: usize = 200;
    let kind = match path.rsplit('.').next().unwrap_or("") {
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Kind::Script,
        "py" | "pyi" => Kind::Python,
        "rs" => Kind::Rust,
        "go" => Kind::Go,
        "java" | "kt" | "kts" | "scala" => Kind::Jvm,
        "rb" => Kind::Ruby,
        _ => Kind::Other,
    };
    let mut mask = vec![false; lines.len()];
    if kind == Kind::Other {
        return mask;
    }
    // The text that closes a multi-line import, and where it opened.
    let mut open: Option<(&str, usize)> = None;
    for (index, line) in lines.iter().enumerate() {
        let line = line.trim();
        if let Some((close, since)) = open {
            if index - since > OPEN_LINES {
                open = None;
            } else {
                mask[index] = true;
                if line.contains(close) {
                    open = None;
                }
                continue;
            }
        }
        let starts = |prefix: &str| line.starts_with(prefix);
        let (import, close) = match kind {
            Kind::Script => {
                let import = starts("import ")
                    || starts("import{")
                    || (starts("export ") && (line.contains(" from ") || starts("export {")))
                    || ((starts("const ") || starts("let ") || starts("var "))
                        && line.contains("require("));
                let unclosed = line.contains('{') && !line.contains('}');
                (import, unclosed.then_some("}"))
            }
            Kind::Python => {
                let import = starts("import ") || (starts("from ") && line.contains(" import "));
                let unclosed = line.contains('(') && !line.contains(')');
                (import, unclosed.then_some(")"))
            }
            Kind::Rust => {
                let import = [
                    "use ",
                    "pub use ",
                    "pub(crate) use ",
                    "pub(super) use ",
                    "extern crate ",
                ]
                .iter()
                .any(|prefix| starts(prefix));
                (import, (!line.ends_with(';')).then_some(";"))
            }
            Kind::Go => {
                let import = starts("import ") || starts("import(") || starts("package ");
                (import, line.ends_with('(').then_some(")"))
            }
            Kind::Jvm => (starts("import ") || starts("package "), None),
            Kind::Ruby => (
                [
                    "require ",
                    "require(",
                    "require_relative ",
                    "require_relative(",
                ]
                .iter()
                .any(|prefix| starts(prefix)),
                None,
            ),
            Kind::Other => (false, None),
        };
        if import {
            mask[index] = true;
            open = close.map(|close| (close, index));
        }
    }
    mask
}
/// The order of the texts' UTF-16 code units.
pub fn compare_text(a: &str, b: &str) -> Ordering {
    // That is the order of their bytes, except where the first difference
    // sets a character from U+E000 up (first byte 0xEE or more) against one
    // past U+FFFF, which UTF-16 writes as a pair of smaller units.
    let (x, y) = (a.as_bytes(), b.as_bytes());
    match x.iter().zip(y).position(|(x, y)| x != y) {
        None => x.len().cmp(&y.len()),
        Some(at) if x[at] < 0xEE && y[at] < 0xEE => x[at].cmp(&y[at]),
        Some(_) => a.encode_utf16().cmp(b.encode_utf16()),
    }
}
pub fn compare_chunks(a: &Chunk, b: &Chunk) -> Ordering {
    b.lexical_score
        .partial_cmp(&a.lexical_score)
        .unwrap_or(Ordering::Equal)
        .then_with(|| compare_text(&a.path, &b.path))
        .then(a.start_line.cmp(&b.start_line))
        .then(a.end_line.cmp(&b.end_line))
}
pub fn chunk_text(path: &str, text: &str) -> Vec<Chunk> {
    let p = patterns();
    let mut lines: Vec<&str> = p.lines.split(text).collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let mut declarations = HashSet::new();
    let mut boundaries = vec![0];
    if p.extension.is_match(path) {
        for (i, line) in lines.iter().enumerate() {
            if !p.declaration.is_match(line) {
                continue;
            }
            let mut start = i;
            while start > 0 && p.comment.is_match(lines[start - 1]) {
                start -= 1;
            }
            declarations.insert(start);
            if !boundaries.contains(&start) {
                boundaries.push(start);
            }
        }
    }
    if !boundaries.contains(&lines.len()) {
        boundaries.push(lines.len());
    }
    let mut chunks = vec![];
    for section in boundaries.windows(2) {
        let (mut start, section_end) = (section[0], section[1]);
        let limit = if declarations.contains(&start) {
            FUNCTION_CHUNK_LINES
        } else {
            CHUNK_LINES
        };
        while start < section_end {
            let end = section_end.min(start + limit);
            chunks.push(Chunk {
                path: path.into(),
                start_line: start + 1,
                end_line: end,
                text: lines[start..end].join("\n").into(),
                lexical_score: 0.0,
            });
            if end == section_end {
                break;
            }
            start += limit - CHUNK_OVERLAP;
        }
    }
    chunks
}
/// A chunk boundary this short would leave BM25 too few words to rank on:
/// adjacent definitions are merged until a section reaches this many lines.
pub const MIN_SECTION_LINES: usize = 20;

/// Chunks that tile a parsed file along its definitions: every top-level or
/// member definition starts a section (pulled up over the comments,
/// decorators and attributes above it), sections shorter than
/// `MIN_SECTION_LINES` are merged with the next, and long sections are split
/// like `chunk_text` splits a function. Definitions nested inside a function
/// body do not start sections. The result covers the file from its first line
/// to its last, so the cache restores it like any other chunking.
pub fn chunk_by_definitions(
    path: &str,
    text: &str,
    definitions: &[crate::navigation::Definition],
) -> Vec<Chunk> {
    use crate::navigation::DefinitionKind;
    let p = patterns();
    let mut lines: Vec<&str> = p.lines.split(text).collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    if lines.is_empty() {
        return vec![];
    }
    let bodies: Vec<(usize, usize)> = definitions
        .iter()
        .filter(|d| matches!(d.kind, DefinitionKind::Function | DefinitionKind::Method))
        .map(|d| (d.start_line, d.end_line))
        .collect();
    let inside_a_body = |d: &crate::navigation::Definition| {
        bodies
            .iter()
            .any(|(start, end)| *start < d.start_line && d.end_line <= *end)
    };
    let attached = |line: &str| {
        let trimmed = line.trim_start();
        p.comment.is_match(line) || trimmed.starts_with('@') || trimmed.starts_with("#[")
    };
    let mut starts: Vec<usize> = definitions
        .iter()
        .filter(|d| d.start_line > 0 && !inside_a_body(d))
        .map(|d| {
            let mut start = d.start_line - 1;
            while start > 0 && attached(lines[start - 1]) {
                start -= 1;
            }
            start
        })
        .collect();
    starts.sort_unstable();
    starts.dedup();
    // Merge: a boundary stands only when the section before it is long enough.
    let mut boundaries = vec![0];
    for start in starts {
        let previous = *boundaries.last().unwrap();
        if start > previous && start - previous >= MIN_SECTION_LINES {
            boundaries.push(start);
        }
    }
    if *boundaries.last().unwrap() != lines.len() {
        boundaries.push(lines.len());
    }
    let mut chunks = vec![];
    for section in boundaries.windows(2) {
        let (mut start, section_end) = (section[0], section[1]);
        while start < section_end {
            let end = section_end.min(start + FUNCTION_CHUNK_LINES);
            chunks.push(Chunk {
                path: path.into(),
                start_line: start + 1,
                end_line: end,
                text: lines[start..end].join("\n").into(),
                lexical_score: 0.0,
            });
            if end == section_end {
                break;
            }
            start += FUNCTION_CHUNK_LINES - CHUNK_OVERLAP;
        }
    }
    chunks
}

/// Chunks for a big parsed file: only its functions, methods and class
/// headers, so a 300 KB source file costs the index its definitions rather
/// than the whole text. Long definitions are split like ordinary sections.
/// A file with nothing to chunk (one generated table) gets no chunks.
pub fn chunk_definitions(
    path: &str,
    text: &str,
    definitions: &[crate::navigation::Definition],
) -> Vec<Chunk> {
    use crate::navigation::DefinitionKind;
    let p = patterns();
    let mut lines: Vec<&str> = p.lines.split(text).collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let bounds = |definition: &crate::navigation::Definition| {
        let start = definition.start_line.checked_sub(1)?;
        let end = definition.end_line.min(lines.len());
        (start < end).then_some((start, end))
    };
    // Functions and methods whole; a type alias or interface too when it is
    // short (`AppPageRender` lives in a 300 KB file and is asked for by
    // name). Constants stay out: a generated table is the reason the file is
    // this big.
    let mut spans = definitions
        .iter()
        .filter(|d| {
            matches!(d.kind, DefinitionKind::Function | DefinitionKind::Method)
                || (d.kind == DefinitionKind::Type && d.end_line - d.start_line < CHUNK_LINES)
        })
        .filter_map(bounds)
        .collect::<Vec<_>>();
    // The class header names the class; its members are their own chunks, so
    // the header runs to the first member or a window, whichever is shorter.
    for class in definitions
        .iter()
        .filter(|d| d.kind == DefinitionKind::Class)
    {
        let Some((start, end)) = bounds(class) else {
            continue;
        };
        let first_member = spans
            .iter()
            .filter(|(s, _)| *s > start && *s < end)
            .map(|(s, _)| *s)
            .min()
            .unwrap_or(end);
        spans.push((start, end.min(first_member).min(start + CHUNK_LINES)));
    }
    spans.sort_unstable();
    let mut chunks = vec![];
    let mut covered = 0;
    for (start, end) in spans {
        // Members inside an already chunked span are covered by it.
        let mut start = start.max(covered);
        if start >= end {
            continue;
        }
        while start < end {
            let piece_end = end.min(start + FUNCTION_CHUNK_LINES);
            chunks.push(Chunk {
                path: path.into(),
                start_line: start + 1,
                end_line: piece_end,
                text: lines[start..piece_end].join("\n").into(),
                lexical_score: 0.0,
            });
            if piece_end == end {
                break;
            }
            start += FUNCTION_CHUNK_LINES - CHUNK_OVERLAP;
        }
        covered = end;
    }
    chunks
}
/// Long prompts from Codex and OpenCode carry constraint clauses ("must
/// remain unchanged", "do not touch") whose words crowd the shortlist. A
/// second, focused query keeps the identifiers, quoted literals and the first
/// sentence, and drops the constraint clauses; its ranking is fused with the
/// raw question's, never used instead of it, and Jev still sees the raw text.
pub fn focused_terms(question: &str) -> Option<String> {
    static P: OnceLock<(Regex, Regex, Regex)> = OnceLock::new();
    let (identifier, literal, constraint) = P.get_or_init(|| {
        (
            Regex::new(r"[A-Za-z_][A-Za-z0-9_]*(?:(?:::|\.|#)[A-Za-z_][A-Za-z0-9_]*)+|[a-z0-9]+_[a-z0-9_]+|[a-z]+[A-Z][A-Za-z0-9]*|[A-Z][a-z0-9]+[A-Z][A-Za-z0-9]*").unwrap(),
            Regex::new(r#"`([^`\n]{1,80})`|"([^"\n]{2,80})"|'([^'\n]{2,80})'"#).unwrap(),
            Regex::new(r"(?i)\b(?:must|should|do not|don't|never|leave|keep|only|without|except)\b[^.;\n]*").unwrap(),
        )
    });
    if question.split_whitespace().count() < 25 {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    let mut push = |text: &str| {
        let text = text.trim();
        if !text.is_empty() && !parts.iter().any(|p| p == text) {
            parts.push(text.to_owned());
        }
    };
    for m in identifier.find_iter(question) {
        push(m.as_str());
    }
    for c in literal.captures_iter(question) {
        if let Some(inner) = c.get(1).or_else(|| c.get(2)).or_else(|| c.get(3)) {
            push(inner.as_str());
        }
    }
    let first = question.split(['.', '\n']).next().unwrap_or(question);
    let first = constraint.replace_all(first, "");
    push(&first);
    let focused = parts.join(" ");
    let same = tokenize(&focused) == tokenize(question);
    (!same && tokenize(&focused).len() >= 2).then_some(focused)
}

/// Reciprocal-rank fusion of two rankings of the same corpus, the first
/// ranking's order breaking ties, cut to the shortlist size.
pub fn fuse_rankings(raw: Vec<Chunk>, focused: Vec<Chunk>) -> Vec<Chunk> {
    let key = |c: &Chunk| (c.path.clone(), c.start_line, c.end_line);
    let mut score: HashMap<(String, usize, usize), (f64, usize, Chunk)> = HashMap::new();
    for (list_index, list) in [raw, focused].into_iter().enumerate() {
        for (rank, chunk) in list.into_iter().enumerate() {
            let entry = score
                .entry(key(&chunk))
                .or_insert_with(|| (0.0, list_index * 1000 + rank, chunk));
            entry.0 += 1.0 / (RRF_CONSTANT + rank as f64 + 1.0);
        }
    }
    let mut fused: Vec<(f64, usize, Chunk)> = score.into_values().collect();
    fused.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    fused.truncate(SHORTLIST_LIMIT);
    fused.into_iter().map(|(_, _, chunk)| chunk).collect()
}

/// Every word and name is kept once for the whole process; fields and sets
/// hold its number. Numbers are handed out in arrival order, so they differ
/// between runs: nothing may depend on their value or order.
#[derive(Default)]
struct Words {
    ids: HashMap<Arc<str>, u32>,
    names: Vec<Arc<str>>,
}
fn words_table() -> &'static RwLock<Words> {
    static WORDS: OnceLock<RwLock<Words>> = OnceLock::new();
    WORDS.get_or_init(RwLock::default)
}
fn known_word(name: &str) -> Option<u32> {
    words_table()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .ids
        .get(name)
        .copied()
}
fn word_id(name: &str) -> u32 {
    if let Some(id) = known_word(name) {
        return id;
    }
    let mut words = words_table()
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(&id) = words.ids.get(name) {
        return id;
    }
    let id = u32::try_from(words.names.len()).expect("fewer than 2^32 distinct words");
    let name: Arc<str> = name.into();
    words.names.push(Arc::clone(&name));
    words.ids.insert(name, id);
    id
}
#[cfg(test)]
fn word_name(id: u32) -> Option<Arc<str>> {
    words_table()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .names
        .get(id as usize)
        .cloned()
}

/// The number of a token's stem. `stems` remembers tokens already seen.
fn normalize(term: String, stems: &mut HashMap<String, u32>) -> u32 {
    *stems
        .entry(term)
        .or_insert_with_key(|token| word_id(&stemmer(token)))
}

/// BM25 over a snapshot: cache tokens once and retain corpus-wide statistics
/// when filtering candidates. Body, path and declaration names are independent fields.
pub(crate) struct PreparedCorpus {
    source_chunks: Arc<[Chunk]>,
    ranker: Ranker,
}
/// Where ranking takes its counts from.
#[derive(Clone)]
pub(crate) enum Ranker {
    /// Tables in memory.
    Held(Arc<Tables>),
    /// The saved index's word lists, read as a search needs them.
    Stored(Arc<StoredIndex>),
}
/// What ranking knows of a chunk array, apart from the array: shared by
/// every array that holds the same chunks in the same order.
pub(crate) struct Tables {
    chunks: Vec<PreparedChunk>,
    content_stats: FieldStats,
    path_stats: FieldStats,
    symbol_stats: FieldStats,
}
struct PreparedChunk {
    source_index: usize,
    content: Arc<Field>,
    path: Arc<Field>,
    symbols: Vec<Symbol>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Symbol {
    /// The declared name, as a number in the word table.
    name: u32,
    field: Arc<Field>,
    #[serde(skip)]
    reference_weight: f64,
}

/// Query-independent file features. Raw source text is deliberately not persisted.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PreparedFile {
    path: String,
    path_field: Arc<Field>,
    chunks: Vec<PreparedChunkFeatures>,
    // Every ASCII identifier token of the file's chunks, including names with
    // no declaration in the current corpus: a new declaration can change
    // reference weights in otherwise unchanged files. Word-table numbers,
    // sorted and distinct. Kept for every file, so a name's uses can be found
    // without reading all text.
    identifiers: Arc<[u32]>,
    /// The names `connected::declared_names` finds in the file's chunks, as
    /// sorted, distinct word-table numbers: what links files without reading
    /// their text again.
    declared: Arc<[u32]>,
    /// The names `context::candidate_names` finds in the file's chunks, and
    /// those of the declarations `context::declaration_names` finds when
    /// there are any candidates, as sorted, distinct word-table numbers:
    /// which files a definition lookup has to read.
    candidates: Arc<[u32]>,
    definitions: Arc<[u32]>,
    /// A language whose declarations are indexed as symbols. Only such a
    /// file's identifiers count as references to a symbol.
    #[serde(default)]
    code: bool,
    /// Chunks cover only the file's definitions, not every line (a big parsed
    /// file); gaps between chunks are expected.
    #[serde(default)]
    parse_only: bool,
}
#[derive(Clone, Serialize, Deserialize)]
struct PreparedChunkFeatures {
    start_line: usize,
    end_line: usize,
    source_digest: [u8; 32],
    content: Arc<Field>,
    symbols: Vec<Symbol>,
}

impl PreparedFile {
    pub(crate) fn chunk_count(&self) -> usize {
        self.chunks.len()
    }
    #[cfg(test)]
    pub(crate) fn path(&self) -> &str {
        &self.path
    }
    pub(crate) fn names(&self) -> RecordedNames {
        RecordedNames {
            identifiers: Arc::clone(&self.identifiers),
            declared: Arc::clone(&self.declared),
            candidates: Arc::clone(&self.candidates),
            definitions: Arc::clone(&self.definitions),
        }
    }

    /// Reattach cached boundaries to freshly captured source. File hashes are
    /// checked by the caller; chunk hashes and complete range coverage defend
    /// against malformed records without repeating declaration discovery.
    pub(crate) fn restore_chunks(&self, path: &str, text: &str) -> Option<Vec<Chunk>> {
        let mut lines: Vec<&str> = patterns().lines.split(text).collect();
        if lines.last() == Some(&"") {
            lines.pop();
        }
        if lines.is_empty() {
            return (self.chunks.is_empty() && self.matches(&[])).then(Vec::new);
        }
        if self.path != path {
            return None;
        }
        if self.chunks.is_empty() {
            // A definition-chunked file with nothing to chunk is still cached.
            return (self.parse_only && self.matches(&[])).then(Vec::new);
        }
        let last = self.tiled()?;
        if last > lines.len() || !(self.parse_only || last == lines.len()) {
            return None;
        }
        let chunks: Vec<Chunk> = self
            .chunks
            .iter()
            .map(|cached| Chunk {
                path: path.to_owned(),
                start_line: cached.start_line,
                end_line: cached.end_line,
                text: lines[cached.start_line - 1..cached.end_line]
                    .join("\n")
                    .into(),
                lexical_score: 0.0,
            })
            .collect();
        self.matches(&chunks).then_some(chunks)
    }

    fn tiled(&self) -> Option<usize> {
        tiled(
            self.chunks
                .iter()
                .map(|chunk| (chunk.start_line, chunk.end_line)),
            self.parse_only,
        )
    }

    /// The file's chunks, their text left in the saved index `file` reads
    /// from. The record must be the one saved with that text: nothing here
    /// can compare them. `None` for boundaries no chunking gives.
    pub(crate) fn saved_chunks(&self, file: &Arc<SavedFile>) -> Option<Vec<Chunk>> {
        if !self.sound(None) {
            return None;
        }
        if self.chunks.is_empty() {
            return Some(Vec::new());
        }
        self.tiled()?;
        self.chunks
            .iter()
            .map(|cached| {
                Some(Chunk {
                    path: self.path.clone(),
                    start_line: cached.start_line,
                    end_line: cached.end_line,
                    text: Text::saved(file, cached.start_line, cached.end_line)?,
                    lexical_score: 0.0,
                })
            })
            .collect()
    }

    /// Reject incompatible/corrupt records without repeating tokenization or stemming.
    pub(crate) fn matches(&self, chunks: &[Chunk]) -> bool {
        self.chunks.len() == chunks.len() && self.sound(Some(chunks))
    }

    /// Whether the record could have been prepared from `chunks`, or, with
    /// none at hand, from any text at all.
    fn sound(&self, chunks: Option<&[Chunk]>) -> bool {
        let words = words_table().read().unwrap_or_else(PoisonError::into_inner);
        let name = |id: u32| words.names.get(id as usize).map(|name| &**name);
        self.path_field.valid_for(self.path.len(), &words)
            && [
                &self.identifiers,
                &self.declared,
                &self.candidates,
                &self.definitions,
            ]
            .into_iter()
            .all(|names| {
                names.windows(2).all(|pair| pair[0] < pair[1])
                    && names.iter().all(|&id| {
                        name(id).is_some_and(|name| {
                            !name.is_empty()
                                && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                        })
                    })
            })
            && self
                .declared
                .iter()
                .chain(self.candidates.iter())
                .all(|id| self.identifiers.binary_search(id).is_ok())
            && self.chunks.iter().enumerate().all(|(index, prepared)| {
                let chunk = chunks.map(|chunks| &chunks[index]);
                // Without the text, only what holds for every text is checked.
                let text = chunk.map(|chunk| chunk.text.as_str());
                let bytes = text.map_or(usize::MAX, str::len);
                chunk.is_none_or(|chunk| {
                    chunk.path == self.path
                        && prepared.start_line == chunk.start_line
                        && prepared.end_line == chunk.end_line
                        && prepared.source_digest
                            == <[u8; 32]>::from(Sha256::digest(chunk.text.as_bytes()))
                }) && prepared.content.valid_for(bytes, &words)
                    && prepared.symbols.len() <= bytes
                    && prepared.symbols.iter().all(|symbol| {
                        name(symbol.name).is_some_and(|name| {
                            !name.is_empty()
                                && text.is_none_or(|text| text.contains(name))
                                && symbol.field.valid_for(name.len(), &words)
                        })
                    })
            })
    }

    /// Every word-table number this record holds.
    fn word_ids(&self) -> impl Iterator<Item = u32> + '_ {
        let fields =
            std::iter::once(&self.path_field).chain(self.chunks.iter().flat_map(|chunk| {
                std::iter::once(&chunk.content)
                    .chain(chunk.symbols.iter().map(|symbol| &symbol.field))
            }));
        fields
            .flat_map(|field| field.entries.iter().map(|&(id, _)| id))
            .chain(self.identifiers.iter().copied())
            .chain(self.declared.iter().copied())
            .chain(self.candidates.iter().copied())
            .chain(self.definitions.iter().copied())
            .chain(
                self.chunks
                    .iter()
                    .flat_map(|chunk| chunk.symbols.iter().map(|symbol| symbol.name)),
            )
    }

    /// A copy with every word number replaced through `map`, as it is saved
    /// under another table's numbers. `None`: a number `map` does not cover.
    pub(crate) fn renumbered(&self, map: &[u32]) -> Option<Self> {
        let mut copy = self.clone();
        copy.renumber(map)?;
        Some(copy)
    }

    /// Replace every word number through `map` (old number -> new), as when
    /// a record written by another process is read. `None`: a number `map`
    /// does not cover, so the record cannot be used.
    fn renumber(&mut self, map: &[u32]) -> Option<()> {
        let to = |id: u32| map.get(id as usize).copied().filter(|&new| new != u32::MAX);
        let field = |field: &mut Arc<Field>| -> Option<()> {
            let field = Arc::make_mut(field);
            for entry in field.entries.iter_mut() {
                entry.0 = to(entry.0)?;
            }
            field.entries.sort_unstable_by_key(|&(id, _)| id);
            Some(())
        };
        field(&mut self.path_field)?;
        for chunk in &mut self.chunks {
            field(&mut chunk.content)?;
            for symbol in &mut chunk.symbols {
                symbol.name = to(symbol.name)?;
                field(&mut symbol.field)?;
            }
        }
        for names in [
            &mut self.identifiers,
            &mut self.declared,
            &mut self.candidates,
            &mut self.definitions,
        ] {
            let mut renumbered = names.to_vec();
            for id in renumbered.iter_mut() {
                *id = to(*id)?;
            }
            renumbered.sort_unstable();
            *names = renumbered.into();
        }
        Some(())
    }
}

/// The last line that chunks with these (first line, last line) cover, when
/// the boundaries are those of a chunking: ascending, each of a chunk's
/// size, and tiling the file (a definition-chunked file, `parse_only`, may
/// leave gaps). `None` otherwise, or with no chunks.
fn tiled(chunks: impl IntoIterator<Item = (usize, usize)>, parse_only: bool) -> Option<usize> {
    let mut previous_end: usize = 0;
    for (index, (start_line, end_line)) in chunks.into_iter().enumerate() {
        let start = start_line.checked_sub(1)?;
        // Definition-only chunks tile each definition, not the file: they
        // may leave gaps, but they still ascend and never move backwards
        // by more than the overlap.
        let tiled = if parse_only {
            start + CHUNK_OVERLAP >= previous_end
        } else {
            (index == 0 && start == 0)
                || (index > 0
                    && (start == previous_end
                        || previous_end.checked_sub(CHUNK_OVERLAP) == Some(start)))
        };
        if end_line <= start
            || end_line - start > FUNCTION_CHUNK_LINES
            || end_line <= previous_end
            || !tiled
        {
            return None;
        }
        previous_end = end_line;
    }
    (previous_end > 0).then_some(previous_end)
}

/// Counts and estimated megabytes of what a set of records holds, for the
/// memory diagnostic.
#[cfg(test)]
pub(crate) fn memory_of<'a>(
    files: impl IntoIterator<Item = &'a PreparedFile>,
) -> serde_json::Value {
    use std::mem::size_of;
    const BLOCK: usize = 16;
    let (mut fields, mut entries, mut symbols, mut identifiers) = (0usize, 0usize, 0usize, 0usize);
    for file in files {
        let mut field = |field: &Arc<Field>| {
            fields += 1;
            entries += field.entries.len();
        };
        field(&file.path_field);
        for chunk in &file.chunks {
            field(&chunk.content);
            symbols += chunk.symbols.len();
            for symbol in &chunk.symbols {
                field(&symbol.field);
            }
        }
        identifiers += file.identifiers.len();
    }
    let words = words_table().read().unwrap_or_else(PoisonError::into_inner);
    let table: usize = words
        .names
        .iter()
        .map(|name| 2 * (name.len() + 16 + BLOCK) + 24)
        .sum();
    let mb = |bytes: usize| (bytes as f64 / 1e6 * 10.0).round() / 10.0;
    serde_json::json!({
        "fields": fields, "entries": entries,
        "fieldsMb": mb(fields * (size_of::<Field>() + 2 * BLOCK) + entries * 8),
        "symbols": symbols, "symbolsMb": mb(symbols * size_of::<Symbol>()),
        "identifiers": identifiers, "identifiersMb": mb(identifiers * 4),
        "words": words.names.len(), "wordTableMb": mb(table),
    })
}

/// The words a set of records uses, by number: what a reader in another
/// process needs to give the same words its own numbers.
pub(crate) fn used_words<'a>(
    files: impl IntoIterator<Item = &'a PreparedFile>,
) -> Vec<(u32, String)> {
    let mut used: Vec<u32> = files.into_iter().flat_map(PreparedFile::word_ids).collect();
    used.sort_unstable();
    used.dedup();
    let words = words_table().read().unwrap_or_else(PoisonError::into_inner);
    used.into_iter()
        .filter_map(|id| Some((id, words.names.get(id as usize)?.to_string())))
        .collect()
}

fn words(text: &str, stems: &mut HashMap<String, u32>) -> Field {
    let mut ids: Vec<u32> = tokenize(text)
        .into_iter()
        .map(|token| normalize(token, stems))
        .collect();
    let length = ids.len();
    ids.sort_unstable();
    let mut entries: Vec<(u32, u32)> = Vec::new();
    for id in ids {
        match entries.last_mut() {
            Some((last, count)) if *last == id => *count += 1,
            _ => entries.push((id, 1)),
        }
    }
    Field {
        entries: entries.into(),
        length,
    }
}

/// Shares stemming work across changed files during one workspace refresh.
#[derive(Default)]
pub(crate) struct FilePreparer {
    stems: HashMap<String, u32>,
    names: HashMap<String, u32>,
}
impl FilePreparer {
    pub(crate) fn prepare_file(&mut self, chunks: &[Chunk]) -> PreparedFile {
        let path = chunks.first().map_or("", |chunk| chunk.path.as_str());
        prepare_chunks_with_stems(path, chunks, self, false)
    }
    /// For chunks that cover only a file's definitions (see `chunk_definitions`).
    pub(crate) fn prepare_definition_chunks(
        &mut self,
        path: &str,
        chunks: &[Chunk],
    ) -> PreparedFile {
        prepare_chunks_with_stems(path, chunks, self, true)
    }
    /// The number of an exact name, remembering names already seen.
    fn name(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.names.get(name) {
            return id;
        }
        let id = word_id(name);
        self.names.insert(name.to_owned(), id);
        id
    }
}

#[cfg(test)]
fn prepare_file(chunks: &[Chunk]) -> PreparedFile {
    FilePreparer::default().prepare_file(chunks)
}

/// `path` is given, not taken from the chunks: a definition-chunked file may
/// have no chunks at all, and two such files must not share an empty path.
fn prepare_chunks_with_stems(
    path: &str,
    chunks: &[Chunk],
    preparer: &mut FilePreparer,
    parse_only: bool,
) -> PreparedFile {
    debug_assert!(chunks.iter().all(|chunk| chunk.path == path));
    let supported = patterns().symbol_extension.is_match(path);
    let pattern = if patterns().typed_extension.is_match(path) {
        &patterns().typed_symbol
    } else {
        &patterns().symbol
    };
    let mut identifiers: Vec<u32> = Vec::new();
    let mut declared: Vec<u32> = Vec::new();
    let mut candidates: Vec<u32> = Vec::new();
    let prepared = chunks
        .iter()
        .map(|chunk| {
            for name in chunk
                .text
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .filter(|name| !name.is_empty())
            {
                identifiers.push(preparer.name(name));
            }
            for name in crate::connected::declared_names(&chunk.text) {
                declared.push(preparer.name(name));
            }
            for name in crate::context::candidate_names(path, &chunk.text) {
                candidates.push(preparer.name(name));
            }
            let symbols = if supported {
                pattern
                    .captures_iter(&chunk.text)
                    .flat_map(|captures| {
                        captures
                            .iter()
                            .skip(1)
                            .flatten()
                            .map(|name| name.as_str())
                            .collect::<Vec<_>>()
                    })
                    .map(|name| Symbol {
                        field: Arc::new(words(name, &mut preparer.stems)),
                        name: preparer.name(name),
                        reference_weight: 1.0,
                    })
                    .collect()
            } else {
                Vec::new()
            };
            PreparedChunkFeatures {
                start_line: chunk.start_line,
                end_line: chunk.end_line,
                source_digest: Sha256::digest(chunk.text.as_bytes()).into(),
                content: Arc::new(words(&chunk.text, &mut preparer.stems)),
                symbols,
            }
        })
        .collect();
    identifiers.sort_unstable();
    identifiers.dedup();
    declared.sort_unstable();
    declared.dedup();
    candidates.sort_unstable();
    candidates.dedup();
    // A file without candidates is never looked at for a definition.
    let mut definitions: Vec<u32> = if candidates.is_empty() {
        Vec::new()
    } else {
        crate::context::declaration_names(path, chunks)
            .iter()
            .map(|name| preparer.name(name))
            .collect()
    };
    definitions.sort_unstable();
    definitions.dedup();
    PreparedFile {
        path: path.to_owned(),
        path_field: Arc::new(words(path, &mut preparer.stems)),
        chunks: prepared,
        identifiers: identifiers.into(),
        declared: declared.into(),
        candidates: candidates.into(),
        definitions: definitions.into(),
        code: supported,
        parse_only,
    }
}
#[derive(Clone, Copy)]
struct Candidate<'a> {
    chunk: &'a Chunk,
    baseline: f64,
    symbol_aware: f64,
    fusion: f64,
}

fn compare_sources(a: &Chunk, b: &Chunk) -> Ordering {
    compare_text(&a.path, &b.path)
        .then(a.start_line.cmp(&b.start_line))
        .then(a.end_line.cmp(&b.end_line))
        .then_with(|| compare_text(&a.text, &b.text))
}

fn redundant_source(a: &Chunk, b: &Chunk) -> bool {
    if a.path != b.path || a.start_line > a.end_line || b.start_line > b.end_line {
        return false;
    }
    let start = a.start_line.max(b.start_line);
    let end = a.end_line.min(b.end_line);
    if start > end {
        return false;
    }
    let overlap = end.saturating_sub(start).saturating_add(1);
    let shorter = (a.end_line - a.start_line)
        .min(b.end_line - b.start_line)
        .saturating_add(1);
    // Suppress substantially overlapping source, not distinct functions or
    // separate portions of a long function that happen to share a file.
    overlap >= shorter.div_ceil(2)
}

/// Give the last shortlist slots to small matching chunks that directly adjoin
/// the strongest candidates in the same file. They must match the question
/// themselves; adjacency only decides between otherwise weak candidates.
fn lift_neighbors(selected: &mut Vec<Chunk>, candidates: &[Candidate<'_>]) {
    let mut neighbors: Vec<(usize, &Candidate<'_>)> = Vec::new();
    for (rank, strong) in selected.iter().take(NEIGHBOR_SOURCES).enumerate() {
        for candidate in candidates {
            let chunk = candidate.chunk;
            let adjoins = chunk.path == strong.path
                && chunk.end_line - chunk.start_line < NEIGHBOR_LINES
                && ((chunk.start_line > strong.start_line
                    && chunk.start_line <= strong.end_line + 1
                    && chunk.end_line > strong.end_line)
                    || (chunk.end_line < strong.end_line
                        && chunk.end_line + 1 >= strong.start_line
                        && chunk.start_line < strong.start_line));
            if adjoins
                && !selected.iter().any(|kept| redundant_source(chunk, kept))
                && !neighbors
                    .iter()
                    .any(|(_, kept)| redundant_source(chunk, kept.chunk))
            {
                neighbors.push((rank, candidate));
            }
        }
    }
    // Neighbours of the best candidate first, then the better match.
    neighbors.sort_by(|(a_rank, a), (b_rank, b)| {
        a_rank
            .cmp(b_rank)
            .then(b.symbol_aware.total_cmp(&a.symbol_aware))
            .then_with(|| compare_sources(a.chunk, b.chunk))
    });
    neighbors.truncate(NEIGHBOR_SLOTS);
    if neighbors.is_empty() {
        return;
    }
    selected.truncate(SHORTLIST_LIMIT - neighbors.len());
    for (_, candidate) in neighbors {
        let mut chunk = candidate.chunk.clone();
        chunk.lexical_score = candidate.symbol_aware;
        selected.push(chunk);
    }
}

fn fuse_candidates(mut candidates: Vec<Candidate<'_>>) -> Vec<Chunk> {
    // Each route gets one vote per source, regardless of score scale. Keep body
    // evidence in the symbol-aware route: names alone lose contextual matches.
    for use_symbols in [false, true] {
        let score = |candidate: &Candidate<'_>| {
            if use_symbols {
                candidate.symbol_aware
            } else {
                candidate.baseline
            }
        };
        let mut order: Vec<_> = (0..candidates.len())
            .filter(|&index| score(&candidates[index]) > 0.0)
            .collect();
        let compare = |&a: &usize, &b: &usize| {
            score(&candidates[b])
                .total_cmp(&score(&candidates[a]))
                .then_with(|| compare_sources(candidates[a].chunk, candidates[b].chunk))
        };
        if order.len() > RETRIEVAL_WINDOW {
            order.select_nth_unstable_by(RETRIEVAL_WINDOW, compare);
            order.truncate(RETRIEVAL_WINDOW);
        }
        order.sort_unstable_by(compare);
        for (rank, index) in order.into_iter().enumerate() {
            candidates[index].fusion += 1.0 / (RRF_CONSTANT + (rank + 1) as f64);
        }
    }
    candidates.retain(|candidate| candidate.fusion > 0.0);
    candidates.sort_unstable_by(|a, b| {
        b.fusion
            .total_cmp(&a.fusion)
            .then_with(|| compare_sources(a.chunk, b.chunk))
    });
    let mut ranked = Vec::with_capacity(SHORTLIST_LIMIT);
    for candidate in candidates {
        if ranked
            .iter()
            .any(|previous| redundant_source(candidate.chunk, previous))
        {
            continue;
        }
        let mut selected = candidate.chunk.clone();
        // Preserve the raw BM25 score used by CLI output and deep search.
        // Fusion chooses shortlist order; its rank-dependent score is not a
        // replacement for relevance values compared across filtered searches.
        selected.lexical_score = candidate.symbol_aware;
        ranked.push(selected);
        if ranked.len() == SHORTLIST_LIMIT {
            break;
        }
    }
    ranked
}
/// One field of one document: how often each word occurs in it.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Field {
    /// (word number, count), sorted by number, each number once.
    entries: Box<[(u32, u32)]>,
    length: usize,
}
impl Field {
    fn count(&self, word: u32) -> u32 {
        self.entries
            .binary_search_by_key(&word, |&(id, _)| id)
            .map_or(0, |at| self.entries[at].1)
    }
    fn valid_for(&self, source_bytes: usize, words: &Words) -> bool {
        self.length <= source_bytes
            && self.entries.windows(2).all(|pair| pair[0].0 < pair[1].0)
            && self
                .entries
                .iter()
                .all(|&(_, count)| count > 0 && count as usize <= self.length)
            && self
                .entries
                .iter()
                .try_fold(0usize, |sum, &(_, count)| sum.checked_add(count as usize))
                == Some(self.length)
            && self.entries.iter().all(|&(id, _)| {
                words.names.get(id as usize).is_some_and(|term| {
                    !term.is_empty()
                        && term.len() <= source_bytes
                        && term
                            .bytes()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                })
            })
    }
}
/// Corpus-wide counts for one field. `frequencies[word]` is the number of
/// documents whose field holds that word.
#[derive(Clone, Default)]
struct FieldStats {
    documents: usize,
    total_length: usize,
    frequencies: Vec<u32>,
}

impl FieldStats {
    fn add(&mut self, field: &Field) {
        self.documents += 1;
        self.total_length += field.length;
        for &(word, _) in field.entries.iter() {
            let word = word as usize;
            if self.frequencies.len() <= word {
                self.frequencies.resize(word + 1, 0);
            }
            self.frequencies[word] += 1;
        }
    }
    /// `terms`: the question's words in the order their scores are added;
    /// `None` is a word no document holds.
    fn score(&self, field: &Field, terms: &[Option<u32>]) -> f64 {
        if self.total_length == 0 || field.length == 0 {
            return 0.0;
        }
        // Positive IDF and standard defaults; use exact token lengths.
        // https://lucene.apache.org/core/9_6_0/core/org/apache/lucene/search/similarities/BM25Similarity.html
        const K1: f64 = 1.2;
        const B: f64 = 0.75;
        let average = self.total_length as f64 / self.documents as f64;
        let norm = K1 * (1.0 - B + B * field.length as f64 / average);
        terms
            .iter()
            .map(|term| {
                let Some(term) = *term else {
                    return 0.0;
                };
                let tf = f64::from(field.count(term));
                if tf == 0.0 {
                    return 0.0;
                }
                let df = f64::from(self.frequencies[term as usize]);
                let idf = (1.0 + (self.documents as f64 - df + 0.5) / (df + 0.5)).ln();
                idf * (tf * (K1 + 1.0) / (tf + norm))
            })
            .sum()
    }
}
impl PreparedCorpus {
    pub(crate) fn new(chunks: &[Chunk]) -> Self {
        let mut by_path: HashMap<&str, Vec<Chunk>> = HashMap::new();
        let mut paths = Vec::new();
        for chunk in chunks {
            if !by_path.contains_key(chunk.path.as_str()) {
                paths.push(chunk.path.as_str());
            }
            by_path.entry(&chunk.path).or_default().push(chunk.clone());
        }
        let mut preparer = FilePreparer::default();
        let files: Vec<_> = paths
            .iter()
            .map(|path| preparer.prepare_file(&by_path[path]))
            .collect();
        Self::from_files(chunks, &files).expect("freshly prepared files match their source")
    }

    pub(crate) fn from_files<'a>(
        chunks: &[Chunk],
        files: impl IntoIterator<Item = &'a PreparedFile>,
    ) -> Result<Self> {
        Self::from_shared_files(Arc::from(chunks), files)
    }

    /// Share captured source with context/preview consumers without duplicating
    /// every source string. Prepared chunks refer only to stable array indexes.
    pub(crate) fn from_shared_files<'a>(
        chunks: Arc<[Chunk]>,
        files: impl IntoIterator<Item = &'a PreparedFile>,
    ) -> Result<Self> {
        let tables = Arc::new(Tables::from_files(&chunks, files)?);
        Ok(Self::assembled(chunks, Ranker::Held(tables)))
    }

    /// `ranker` must have been built from chunks with the paths and lines of
    /// `chunks`, in this order.
    pub(crate) fn assembled(chunks: Arc<[Chunk]>, ranker: Ranker) -> Self {
        Self {
            source_chunks: chunks,
            ranker,
        }
    }

    pub(crate) fn ranker(&self) -> &Ranker {
        &self.ranker
    }

    /// The tables in memory, for tests that look into them.
    #[cfg(test)]
    fn tables(&self) -> &Tables {
        match &self.ranker {
            Ranker::Held(tables) => tables,
            Ranker::Stored(_) => panic!("ranking reads the saved index"),
        }
    }
}
impl Tables {
    pub(crate) fn from_files<'a>(
        chunks: &[Chunk],
        files: impl IntoIterator<Item = &'a PreparedFile>,
    ) -> Result<Self> {
        let mut prepared_files = HashMap::new();
        for file in files {
            if prepared_files.insert(file.path.as_str(), file).is_some() {
                bail!("Duplicate prepared file");
            }
        }
        let mut offsets: HashMap<&str, usize> = HashMap::new();
        // Chunks already taken for a (path, lines) key. Their text is compared
        // only when a key repeats: a rebuild neither hashes the whole corpus
        // nor reads text that is kept in the saved index.
        let mut seen: HashMap<(&str, usize, usize), Vec<&Chunk>> = HashMap::new();
        let mut content_stats = FieldStats::default();
        let mut path_stats = FieldStats::default();
        let mut symbol_stats = FieldStats::default();
        let mut prepared_chunks = Vec::new();
        for (source_index, chunk) in chunks.iter().enumerate() {
            let file = prepared_files
                .get(chunk.path.as_str())
                .context("Missing prepared file")?;
            let offset = offsets.entry(&chunk.path).or_default();
            let features = file.chunks.get(*offset).context("Missing prepared chunk")?;
            *offset += 1;
            if features.start_line != chunk.start_line || features.end_line != chunk.end_line {
                bail!("Prepared chunk boundaries do not match source");
            }
            // Preserve input order and identical-source deduplication from the
            // uncached corpus, including callers that provide interleaved files.
            let taken = seen
                .entry((chunk.path.as_str(), chunk.start_line, chunk.end_line))
                .or_default();
            if taken.iter().any(|other| other.text == chunk.text) {
                continue;
            }
            taken.push(chunk);
            content_stats.add(&features.content);
            path_stats.add(&file.path_field);
            for symbol in &features.symbols {
                symbol_stats.add(&symbol.field);
            }
            prepared_chunks.push(PreparedChunk {
                source_index,
                content: features.content.clone(),
                path: file.path_field.clone(),
                symbols: features.symbols.clone(),
            });
        }
        if prepared_files
            .iter()
            .any(|(path, file)| offsets.get(path).copied().unwrap_or(0) != file.chunks.len())
        {
            bail!("Prepared file chunk count does not match source");
        }
        // Rebuild corpus-wide statistics when any file changes. Each file gets
        // at most one reference vote, regardless of overlapping/repeated chunks:
        // identifiers is distinct within a file, and prepared_files has exactly
        // one record per source path. `references[name]` counts the files that
        // mention the name.
        let mut references: Vec<u32> = Vec::new();
        for file in prepared_files.values().filter(|file| file.code) {
            for &identifier in file.identifiers.iter() {
                let identifier = identifier as usize;
                if references.len() <= identifier {
                    references.resize(identifier + 1, 0);
                }
                references[identifier] += 1;
            }
        }
        for prepared in &mut prepared_chunks {
            for symbol in &mut prepared.symbols {
                let own_file = prepared_files[chunks[prepared.source_index].path.as_str()];
                let own_reference = usize::from(
                    own_file.code && own_file.identifiers.binary_search(&symbol.name).is_ok(),
                );
                let mentioned = references.get(symbol.name as usize).copied().unwrap_or(0);
                let other_files = mentioned as usize - own_reference;
                symbol.reference_weight = 1.0 + (other_files as f64).ln_1p().min(2.0);
            }
        }
        Ok(Self {
            chunks: prepared_chunks,
            content_stats,
            path_stats,
            symbol_stats,
        })
    }
}
impl Tables {
    /// Every chunk that scores above zero for `terms`, in chunk order.
    /// `terms` are the question's stems in the order their scores are added.
    fn candidates<'a>(
        &self,
        chunks: &'a [Chunk],
        terms: &[String],
        include: impl Fn(&Chunk) -> bool,
    ) -> Vec<Candidate<'a>> {
        let terms: Vec<Option<u32>> = terms.iter().map(|term| known_word(term)).collect();
        let mut candidates = Vec::new();
        for prepared in &self.chunks {
            let chunk = &chunks[prepared.source_index];
            if !include(chunk) {
                continue;
            }
            let baseline = self.content_stats.score(&prepared.content, &terms)
                + 0.3 * self.path_stats.score(&prepared.path, &terms);
            let score = baseline
                + prepared
                    .symbols
                    .iter()
                    .map(|symbol| {
                        symbol.reference_weight * self.symbol_stats.score(&symbol.field, &terms)
                    })
                    .fold(0.0, f64::max);
            if score > 0.0 {
                candidates.push(Candidate {
                    chunk,
                    baseline,
                    symbol_aware: score,
                    fusion: 0.0,
                });
            }
        }
        candidates
    }
}
impl PreparedCorpus {
    pub(crate) fn rank(&self, question: &str, include: impl Fn(&Chunk) -> bool) -> Vec<Chunk> {
        self.rank_with_intent(question, include, RankingIntent::General)
    }

    pub(crate) fn rank_with_intent(
        &self,
        question: &str,
        include: impl Fn(&Chunk) -> bool,
        intent: RankingIntent,
    ) -> Vec<Chunk> {
        let mut terms: Vec<String> = tokenize(question)
            .into_iter()
            .filter(|s| !STOP_WORDS.contains(&s.as_str()))
            .map(|s| stemmer(&s))
            .collect();
        // Stable floating-point accumulation regardless of HashMap random seeds.
        terms.sort();
        terms.dedup();
        if terms.is_empty() {
            return vec![];
        }
        let terms_text = terms;
        // Rank borrowed candidates first; clone only the final shortlist.
        let candidates = match &self.ranker {
            Ranker::Held(tables) => tables.candidates(&self.source_chunks, &terms_text, include),
            Ranker::Stored(index) => index.candidates(&self.source_chunks, &terms_text, include),
        };
        if !matches!(intent, RankingIntent::Implementation) {
            let mut selected = fuse_candidates(candidates.clone());
            lift_neighbors(&mut selected, &candidates);
            return selected;
        }
        // Score against the same corpus-wide statistics in both lanes. File
        // extensions are only candidate hints: tests, callers and comments
        // still need the reranker's implementation judgment.
        // Tests repeat the vocabulary of what they exercise and outnumber it, so
        // they crowded implementations out of the reserved slots. They still
        // compete in the broad lane, and keep their slots when asked about.
        let about_tests = terms_text
            .iter()
            .any(|term| matches!(term.as_str(), "test" | "spec" | "fixtur"));
        let source = fuse_candidates(
            candidates
                .iter()
                .filter(|candidate| {
                    patterns().symbol_extension.is_match(&candidate.chunk.path)
                        && (about_tests || !patterns().test_path.is_match(&candidate.chunk.path))
                })
                .copied()
                .collect(),
        );
        let broad = fuse_candidates(candidates.clone());
        let mut selected: Vec<_> = source
            .into_iter()
            .take(IMPLEMENTATION_SOURCE_SLOTS)
            .collect();
        for candidate in broad {
            if !selected
                .iter()
                .any(|previous| redundant_source(&candidate, previous))
            {
                selected.push(candidate);
            }
            if selected.len() == SHORTLIST_LIMIT {
                break;
            }
        }
        lift_neighbors(&mut selected, &candidates);
        selected
    }
}

/// The reference ranker: plain chunks, prepared once, every chunk scored.
/// Whatever stores the index must return what this returns, to the last bit.
pub struct LexicalRanker(PreparedCorpus);
impl LexicalRanker {
    pub fn new(chunks: &[Chunk]) -> Self {
        Self(PreparedCorpus::new(chunks))
    }
    pub fn rank_with_intent(&self, question: &str, intent: RankingIntent) -> Vec<Chunk> {
        self.0.rank_with_intent(question, |_| true, intent)
    }
}

/// Fuse bounded body/path and symbol-aware BM25 rankings, then suppress
/// redundant source ranges. Returned scores remain raw relevance values;
/// shortlist order is determined by rank fusion, not by sorting those scores.
pub fn rank_lexically(chunks: &[Chunk], question: &str) -> Vec<Chunk> {
    PreparedCorpus::new(chunks).rank(question, |_| true)
}
/// Bound implementation retrieval without letting keyword-rich prose occupy
/// every reranking slot. General and explanation searches retain broad ranking.
pub fn rank_lexically_with_intent(
    chunks: &[Chunk],
    question: &str,
    intent: RankingIntent,
) -> Vec<Chunk> {
    PreparedCorpus::new(chunks).rank_with_intent(question, |_| true, intent)
}
fn js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{000b}' | '\u{000c}' | '\r' | ' ' | '\u{00a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}
pub fn search_workspace(cwd: &Path, question: &str) -> Result<Vec<Chunk>> {
    Ok(rank_lexically(&workspace_chunks(cwd)?, question))
}

/// Read one snapshot for a multi-step investigation; no repeated filesystem scans.
pub fn workspace_chunks(cwd: &Path) -> Result<Vec<Chunk>> {
    Ok(workspace_files(cwd)?
        .into_iter()
        .flat_map(|file| chunk_text(&file.path, &file.text))
        .collect())
}

#[derive(Clone)]
pub(crate) struct WorkspaceFile {
    pub path: String,
    pub text: Arc<str>,
    /// Digest includes the original bytes, including any leading BOM.
    pub digest: String,
    /// Digest of the captured, BOM-normalized text, reused by syntax facts.
    pub text_digest: [u8; 32],
    pub stamp: Option<SourceStamp>,
    /// The text was let go after an earlier capture and `text` is empty. The
    /// file is unchanged since, so the snapshot built from that capture still
    /// holds its content under the same `digest`.
    pub retained: bool,
}

pub(crate) fn workspace_files(cwd: &Path) -> Result<Vec<WorkspaceFile>> {
    let root = cwd
        .canonicalize()
        .context("Cannot resolve workspace root")?;
    let files = workspace_selection(&root)?.paths;
    let workers = if files.len() < 64 {
        1
    } else {
        thread::available_parallelism().map_or(1, |count| count.get().min(4))
    };
    read_workspace_paths(&root, &files, workers)
}

/// Discovery remains authoritative even when native filesystem events lag.
pub(crate) fn workspace_paths(cwd: &Path) -> Result<Vec<String>> {
    // Release archives keep rg beside oko, including when neither is on PATH.
    // An explicit override remains authoritative for embedders and MCP setup.
    let rg = std::env::var_os("OKO_RIPGREP").unwrap_or_else(|| {
        std::env::current_exe()
            .ok()
            // The installer puts a symlink on PATH; rg sits beside its target.
            .map(|exe| exe.canonicalize().unwrap_or(exe))
            .and_then(|exe| {
                exe.parent()
                    .map(|dir| dir.join(if cfg!(windows) { "rg.exe" } else { "rg" }))
            })
            .filter(|path| path.is_file())
            .map_or_else(|| "rg".into(), |path| path.into_os_string())
    });
    let output = Command::new(rg)
        .args(["--no-config", "--files", "--null"])
        .current_dir(cwd)
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!("Could not run `rg --files`; install ripgrep and try again.")
            } else {
                anyhow::Error::new(e)
            }
        })?;
    if !matches!(output.status.code(), Some(0 | 1)) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "File discovery failed: {}",
            if stderr.trim().is_empty() {
                format!(
                    "rg exited with code {}",
                    output
                        .status
                        .code()
                        .map_or_else(|| "null".into(), |c| c.to_string())
                )
            } else {
                stderr.trim().to_owned()
            }
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut files: Vec<String> = stdout
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(|s| s.replace('\\', "/"))
        .collect();
    files.sort_by(|a, b| compare_text(a, b));
    files.dedup();
    Ok(files)
}

/// Memory the index takes for a file at its most, which is while it is
/// first built: two and a half times its text, and this much whatever its
/// size (its record, its names, its chunks' places). From one measurement
/// in December 2026, with the index saved to disk and built in batches:
/// 11,554 files of 158 MB peaked at 494 MB, which these numbers put a third
/// higher. Once built, the same index holds about 230 MB.
const MEMORY_PER_FILE: u64 = 24 * 1024;
fn file_cost(text_bytes: u64) -> u64 {
    text_bytes
        .saturating_mul(5)
        .saturating_div(2)
        .saturating_add(MEMORY_PER_FILE)
}
/// The largest a folder's saved index may be. A later process does not read
/// a larger one.
pub(crate) const SAVED_INDEX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Files are left out before the saved index would pass nine tenths of that.
const DISK_BUDGET: u64 = SAVED_INDEX_BYTES / 10 * 9;
/// Disk the saved index takes for a file: its text packed, its word lists
/// and its facts come to about its size again. From the same measurement
/// (199 MB), put a tenth higher.
fn disk_cost(text_bytes: u64) -> u64 {
    text_bytes
        .saturating_mul(5)
        .saturating_div(4)
        .saturating_add(2 * 1024)
}
const BUDGET_VARIABLE: &str = "OKO_MEMORY_BUDGET_MB";
/// Roots one server holds at once; they share one budget.
static BUDGET_SHARES: AtomicU64 = AtomicU64::new(1);
pub fn set_budget_shares(roots: usize) {
    BUDGET_SHARES.store(roots.max(1) as u64, AtomicOrdering::Relaxed);
}

fn physical_memory() -> Option<u64> {
    #[cfg(unix)]
    {
        // SAFETY: sysconf takes no pointers and reports failure as -1.
        let (pages, size) = unsafe {
            (
                libc::sysconf(libc::_SC_PHYS_PAGES),
                libc::sysconf(libc::_SC_PAGESIZE),
            )
        };
        (pages > 0 && size > 0).then(|| pages as u64 * size as u64)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Memory one server's indexes may take, in bytes: `OKO_MEMORY_BUDGET_MB`
/// when set (`0` or `off` for no limit), else a quarter of the machine's
/// memory and never under 1 GiB. `None` is no limit.
pub fn memory_budget() -> Option<u64> {
    const MIB: u64 = 1024 * 1024;
    if let Ok(given) = std::env::var(BUDGET_VARIABLE) {
        let given = given.trim().to_ascii_lowercase();
        if matches!(given.as_str(), "0" | "off" | "none" | "unlimited") {
            return None;
        }
        if let Ok(megabytes) = given.parse::<u64>() {
            return Some(megabytes.saturating_mul(MIB));
        }
    }
    // An unknown machine is taken for a small one.
    let memory = physical_memory().unwrap_or(8 * 1024 * MIB);
    Some((memory / 4).max(1024 * MIB))
}

/// Memory one root's index may take: the roots share the budget evenly.
fn root_budget() -> Option<u64> {
    memory_budget().map(|memory| memory / BUDGET_SHARES.load(AtomicOrdering::Relaxed))
}

/// The discovered files the index will read, in discovery order, and how
/// many it leaves out without opening them.
#[derive(Debug, Default)]
pub(crate) struct Selection {
    pub paths: Vec<String>,
    /// Never source by name; see `not_source`.
    pub not_source: usize,
    /// Past the memory budget, or past what the saved index may hold.
    pub over_budget: usize,
    /// The budget those were past, in bytes of memory.
    pub budget: Option<u64>,
    /// It was the size of the saved index that left them out.
    pub over_disk: bool,
}

pub(crate) fn workspace_selection(root: &Path) -> Result<Selection> {
    let mut selection = select(root, workspace_paths(root)?, root_budget(), DISK_BUDGET);
    selection.budget =
        memory_budget().filter(|_| selection.over_budget > 0 && !selection.over_disk);
    Ok(selection)
}

/// Folders of installed libraries: someone else's code, searched while
/// there is room and the first left out when there is not.
const LIBRARY_FOLDERS: &[&str] = &[
    "node_modules",
    ".venv",
    "venv",
    "site-packages",
    "__pycache__",
];
/// Which files are kept when not all fit: code in a parsed language before
/// other text, then data, installed libraries last; then files nearer the
/// root; then path order. The same tree gives the same choice, so a saved
/// index stays valid.
fn budget_order(path: &str) -> (u8, usize) {
    let extension = extension(path);
    let library = path
        .split('/')
        .rev()
        .skip(1)
        .any(|folder| LIBRARY_FOLDERS.contains(&folder));
    let kind = if library {
        3
    } else if crate::navigation::supports(path) {
        0
    } else if DATA_EXTENSIONS.contains(&extension.as_str())
        || matches!(
            extension.as_str(),
            "json" | "geojson" | "xml" | "svg" | "snap"
        )
    {
        2
    } else {
        1
    };
    (kind, path.bytes().filter(|byte| *byte == b'/').count())
}

/// How many files' sizes `select` reads ahead of the file it is deciding on.
const SIZE_BATCH: usize = 4096;

/// The bytes of text each of `paths[index]` would add, for the indexes in
/// `batch` and in that order: its size, or nothing for a file that cannot be
/// read or is over its own cap (listed as over size and never read).
fn text_sizes(root: &Path, paths: &[String], batch: &[usize]) -> Vec<u64> {
    let size = |index: &usize| {
        let path = &paths[*index];
        fs::metadata(root.join(path))
            .map(|metadata| metadata.len())
            .ok()
            .filter(|bytes| *bytes <= file_byte_limit(path) as u64)
            .unwrap_or(0)
    };
    let workers = if batch.len() < 256 {
        1
    } else {
        std::thread::available_parallelism().map_or(1, |count| count.get().min(8))
    };
    if workers == 1 {
        return batch.iter().map(size).collect();
    }
    std::thread::scope(|scope| {
        let parts: Vec<_> = batch
            .chunks(batch.len().div_ceil(workers))
            .map(|part| {
                let read = move || part.iter().map(size).collect::<Vec<u64>>();
                // A thread that cannot start costs speed, not the answer.
                std::thread::Builder::new()
                    .spawn_scoped(scope, read)
                    .map_err(|_| part)
            })
            .collect();
        parts
            .into_iter()
            .flat_map(|part| match part {
                Ok(handle) => handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                Err(part) => part.iter().map(size).collect(),
            })
            .collect()
    })
}

fn select(root: &Path, files: Vec<String>, budget: Option<u64>, disk: u64) -> Selection {
    let listed = files.len();
    let mut paths: Vec<String> = files.into_iter().filter(|path| !not_source(path)).collect();
    let not_source = listed - paths.len();
    // No file is read past the parser's cap, so this many always fit and the
    // common small project costs no metadata reads here.
    let largest = crate::navigation::PARSED_FILE_BYTES.max(MAX_FILE_BYTES) as u64;
    let count = paths.len() as u64;
    if budget.is_none_or(|budget| count.saturating_mul(file_cost(largest)) <= budget)
        && count.saturating_mul(disk_cost(largest)) <= disk
    {
        return Selection {
            paths,
            not_source,
            ..Selection::default()
        };
    }
    let mut order: Vec<usize> = (0..paths.len()).collect();
    order.sort_by_cached_key(|index| budget_order(&paths[*index]));
    let mut keep = vec![false; paths.len()];
    let (mut memory, mut saved) = (0u64, 0u64);
    let mut kept = 0usize;
    let mut over_disk = false;
    // Sizes are read a batch ahead, several at a time; the files are still
    // taken one by one in order, so the choice is the same as reading each
    // size in turn.
    'files: for batch in order.chunks(SIZE_BATCH) {
        let sizes = text_sizes(root, &paths, batch);
        for (&index, text) in batch.iter().zip(sizes) {
            memory = memory.saturating_add(file_cost(text));
            saved = saved.saturating_add(disk_cost(text));
            // The first file that does not fit ends the list: files after it
            // are not opened, which is what keeps a tree of millions cheap.
            if budget.is_some_and(|budget| memory > budget) {
                break 'files;
            }
            if saved > disk {
                over_disk = true;
                break 'files;
            }
            keep[index] = true;
            kept += 1;
        }
    }
    let over_budget = paths.len() - kept;
    if over_budget > 0 {
        let mut keep = keep.into_iter();
        paths.retain(|_| keep.next().unwrap_or(false));
    }
    Selection {
        paths,
        not_source,
        over_budget,
        budget: None,
        over_disk,
    }
}

/// Metadata reuse is enabled only for Unix stamps with subsecond change time.
/// Other platforms and coarse timestamps continue reading contents.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct SourceStamp {
    device: u64,
    inode: u64,
    mode: u32,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl SourceStamp {
    pub(crate) fn device(&self) -> u64 {
        self.device
    }
    fn from_metadata(metadata: &fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                device: metadata.dev(),
                inode: metadata.ino(),
                mode: metadata.mode(),
                size: metadata.len(),
                modified: (metadata.mtime(), metadata.mtime_nsec()),
                changed: (metadata.ctime(), metadata.ctime_nsec()),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            None
        }
    }

    pub(crate) fn can_reuse(&self, now: SystemTime) -> bool {
        // Like Git's racy-index protection, recently changed timestamps need
        // a content check. A two-second window also covers coarse clocks.
        let Some(cutoff) = now.checked_sub(Duration::from_secs(2)) else {
            return false;
        };
        self.changed.1 > 0
            && [self.modified, self.changed]
                .into_iter()
                .all(|(seconds, nanos)| {
                    let Ok(seconds) = u64::try_from(seconds) else {
                        return false;
                    };
                    let Ok(nanos) = u32::try_from(nanos) else {
                        return false;
                    };
                    nanos < 1_000_000_000
                        && UNIX_EPOCH
                            .checked_add(Duration::new(seconds, nanos))
                            .is_some_and(|time| time < cutoff)
                })
    }
}

/// A file's stamp whatever its size: what a skipped file is remembered by.
pub(crate) fn any_file_stamp(root: &Path, file: &str) -> Option<SourceStamp> {
    let path = root.join(file).canonicalize().ok()?;
    if !path.starts_with(root) {
        return None;
    }
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    SourceStamp::from_metadata(&metadata)
}

/// The stamp of a file whose directory is known to resolve inside the root.
/// Only a file that is itself a symlink has its whole path resolved, which is
/// most of a rescan's cost on a large repository.
pub(crate) fn file_stamp_in_root(root: &Path, file: &str, any_size: bool) -> Option<SourceStamp> {
    let metadata = fs::symlink_metadata(root.join(file)).ok()?;
    if metadata.file_type().is_symlink() {
        return if any_size {
            any_file_stamp(root, file)
        } else {
            workspace_file_stamp(root, file).ok().flatten()
        };
    }
    if !metadata.is_file() || (!any_size && metadata.len() > file_byte_limit(file) as u64) {
        return None;
    }
    SourceStamp::from_metadata(&metadata)
}

pub(crate) fn workspace_file_stamp(root: &Path, file: &str) -> Result<Option<SourceStamp>> {
    let path = root.join(file).canonicalize()?;
    if !path.starts_with(root) {
        return Ok(None);
    }
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() || metadata.len() > file_byte_limit(file) as u64 {
        return Ok(None);
    }
    Ok(SourceStamp::from_metadata(&metadata))
}

fn read_workspace_file(
    root: &Path,
    file: &str,
    capture_stamp: bool,
) -> Result<Option<WorkspaceFile>> {
    let capture_started = SystemTime::now();
    let path = root.join(file).canonicalize()?;
    if !path.starts_with(root) {
        return Ok(None);
    }
    let handle = fs::File::open(path).context("opening search file")?;
    let metadata = handle.metadata()?;
    let limit = file_byte_limit(file);
    if !metadata.is_file() || metadata.len() > limit as u64 {
        return Ok(None);
    }
    // A file growing after the metadata check cannot cause an unbounded read.
    let mut bytes = Vec::with_capacity(metadata.len() as usize + 1);
    (&handle)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .context("reading search file")?;
    let stamp = if capture_stamp {
        let before = SourceStamp::from_metadata(&metadata);
        let after = handle
            .metadata()
            .ok()
            .as_ref()
            .and_then(SourceStamp::from_metadata);
        // Never associate old captured bytes with a newer post-write stamp.
        before.filter(|before| {
            after.as_ref() == Some(before)
                && before.can_reuse(capture_started)
                && workspace_file_stamp(root, file).ok().flatten().as_ref() == Some(before)
        })
    } else {
        None
    };
    if bytes.len() > limit || bytes.contains(&0) {
        return Ok(None);
    }
    // A big file is worth its definitions; a minified one has none to offer.
    let minifiable = bytes.len() > MAX_FILE_BYTES
        || (bytes.len() > MINIFIED_FILE_BYTES
            && MINIFIABLE_EXTENSIONS.contains(&extension(file).as_str()));
    if minifiable && is_minified(&String::from_utf8_lossy(&bytes)) {
        return Ok(None);
    }
    let raw_digest = Sha256::digest(&bytes);
    let digest = format!("{raw_digest:x}");
    // TextDecoder strips one leading UTF-8 BOM by default.
    let (bytes, text_digest) = match bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        Some(text) => (text, Sha256::digest(text).into()),
        None => (bytes.as_slice(), raw_digest.into()),
    };
    Ok(std::str::from_utf8(bytes).ok().and_then(|text| {
        (!text.trim_matches(js_whitespace).is_empty()).then(|| WorkspaceFile {
            path: file.to_owned(),
            text: Arc::from(text),
            digest,
            text_digest,
            stamp,
            retained: false,
        })
    }))
}

pub(crate) fn read_workspace_paths(
    root: &Path,
    files: &[String],
    workers: usize,
) -> Result<Vec<WorkspaceFile>> {
    read_workspace_paths_inner(root, files, workers, false)
}

pub(crate) fn read_workspace_paths_watched(
    root: &Path,
    files: &[String],
    workers: usize,
) -> Result<Vec<WorkspaceFile>> {
    read_workspace_paths_inner(root, files, workers, true)
}

fn read_workspace_paths_inner(
    root: &Path,
    files: &[String],
    workers: usize,
    capture_stamp: bool,
) -> Result<Vec<WorkspaceFile>> {
    let read_batch = |batch: &[String]| {
        batch
            .iter()
            .filter_map(|file| {
                read_workspace_file(root, file, capture_stamp)
                    .ok()
                    .flatten()
            })
            .collect::<Vec<_>>()
    };
    if workers <= 1 || files.is_empty() {
        return Ok(read_batch(files));
    }
    thread::scope(|scope| {
        let batches: Vec<_> = files
            .chunks(files.len().div_ceil(workers.min(4)))
            .map(|batch| {
                match thread::Builder::new().spawn_scoped(scope, move || read_batch(batch)) {
                    Ok(handle) => Ok(handle),
                    // Resource-constrained hosts can keep using serial reads.
                    Err(_) => Err(read_batch(batch)),
                }
            })
            .collect();
        let mut accepted = Vec::new();
        let mut failure = None;
        // Joining in batch order preserves the deterministic discovery order.
        for batch in batches {
            let result = match batch {
                Ok(handle) => handle
                    .join()
                    .map_err(|_| anyhow::anyhow!("Search file reader failed")),
                Err(files) => Ok(files),
            };
            match result {
                Ok(files) => accepted.extend(files),
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(accepted),
        }
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    /// `register_file_ranges` for records with this process's word numbers.
    fn recorded_ranges_of<'a>(
        chunks: &[Chunk],
        files: impl IntoIterator<Item = &'a PreparedFile>,
    ) -> Option<RegisteredRanges> {
        register_file_ranges(
            chunks,
            files
                .into_iter()
                .map(|file| (file.path(), file.chunk_count(), file.names())),
            WordNumbers::Process,
        )
    }
    #[test]
    fn import_lines_by_language() {
        let marked = |path: &str, text: &str| -> Vec<usize> {
            let lines: Vec<&str> = text.lines().collect();
            import_lines(path, &lines)
                .iter()
                .enumerate()
                .filter(|(_, import)| **import)
                .map(|(index, _)| index + 1)
                .collect()
        };
        assert_eq!(
            marked(
                "a.ts",
                "import type { A } from './a';\nimport {\n  isRemoteAllowed,\n  B,\n} from './b';\nexport { c } from './c';\nconst d = require('d');\nexport function f() {\n  return import('./lazy');\n}\n"
            ),
            vec![1, 2, 3, 4, 5, 6, 7]
        );
        assert_eq!(
            marked(
                "a.py",
                "from __future__ import annotations\nimport os\nfrom .x import (\n    a,\n    b,\n)\n\ndef importer():\n    return 1\n"
            ),
            vec![1, 2, 3, 4, 5, 6]
        );
        assert_eq!(
            marked(
                "a.rs",
                "use std::io;\npub(crate) use crate::{\n    a,\n    b,\n};\n\nfn used() {}\n"
            ),
            vec![1, 2, 3, 4, 5]
        );
        assert_eq!(
            marked(
                "a.go",
                "package main\n\nimport (\n\t\"fmt\"\n)\n\nfunc main() {}\n"
            ),
            vec![1, 3, 4, 5]
        );
        assert_eq!(
            marked("A.java", "package a;\nimport b.C;\nclass A {}\n"),
            vec![1, 2]
        );
        assert_eq!(
            marked(
                "a.rb",
                "require 'json'\nrequire_relative 'x'\nclass A; end\n"
            ),
            vec![1, 2]
        );
        assert!(marked("README.md", "import this\n").is_empty());
    }

    #[test]
    fn chunk_lines_rejects_chunks_whose_text_does_not_match_their_range() {
        let chunk = |start, end, text: &str| Chunk {
            path: "a.rs".into(),
            start_line: start,
            end_line: end,
            text: text.into(),
            lexical_score: 0.0,
        };
        let good = chunk(3, 4, "a\nb");
        let lines: Vec<_> = chunk_lines(&good).unwrap().collect();
        assert_eq!(lines, [(3, "a"), (4, "b")]);
        assert!(chunk_lines(&chunk(0, 1, "a\nb")).is_none());
        assert!(chunk_lines(&chunk(5, 2, "a")).is_none());
        assert!(chunk_lines(&chunk(1, 3, "a\nb")).is_none());
    }

    #[test]
    fn jvm_test_files_are_test_paths_by_stem() {
        for path in [
            "src/test/java/io/javalin/RoutingTest.java",
            "io/javalin/RoutingTest.java",
            "io/javalin/RoutingTests.kt",
            "io/javalin/TestRouting.scala",
            "Api/UsersTests.cs",
            "tests/test_app.py",
            "src/app.test.ts",
        ] {
            assert!(is_test_path(path), "{path}");
        }
        for path in [
            "io/javalin/Javalin.java",
            "io/javalin/Contest.java",
            "test_helpers.go",
            "io/javalin/testing/Latest.java",
            "src/attest.rs",
        ] {
            assert!(!is_test_path(path), "{path}");
        }
    }

    #[test]
    fn files_that_are_not_source_by_name_are_never_opened() {
        for path in [
            "logo.PNG",
            "Cargo.lock",
            "web/package-lock.json",
            "pnpm-lock.yaml",
            "go.sum",
            "dist/app.min.js",
            "dist/app.js.map",
            "model.bin",
        ] {
            assert!(not_source(path), "{path}");
        }
        for path in [
            "src/lock.rs",
            "package.json",
            "docs/map.md",
            "src/min.js",
            "Makefile",
            "locales/en.json",
        ] {
            assert!(!not_source(path), "{path}");
        }
        assert_eq!(file_byte_limit("rows/export.csv"), DATA_FILE_BYTES);
        assert_eq!(file_byte_limit("notes.txt"), MAX_FILE_BYTES);
        assert_eq!(file_byte_limit("locales/en.json"), MAX_FILE_BYTES);
    }

    #[test]
    fn a_small_bundle_on_one_line_is_not_read_but_short_code_is() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let bundle = format!("var a={};\n", "x(1);".repeat(MINIFIED_FILE_BYTES / 4));
        fs::write(root.join("bundle.js"), &bundle).unwrap();
        fs::write(root.join("short.js"), "export const a = 1;\n").unwrap();
        // Prose has long lines too; only script and style files are judged.
        fs::write(root.join("notes.md"), &bundle).unwrap();
        let files: Vec<String> = ["bundle.js", "notes.md", "short.js"]
            .map(String::from)
            .to_vec();
        let read = read_workspace_paths(&root, &files, 1).unwrap();
        assert_eq!(
            read.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            ["notes.md", "short.js"]
        );
    }

    #[test]
    fn a_budget_keeps_code_near_the_root_first_and_counts_the_rest() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("a/b/c")).unwrap();
        let body = "fn f() {}\n".repeat(100);
        let files: Vec<String> = [
            "a/b/c/deep.rs",
            "a/near.rs",
            "icon.png",
            "notes.md",
            "rows.csv",
            "top.rs",
        ]
        .map(String::from)
        .to_vec();
        for file in &files {
            fs::write(root.join(file), &body).unwrap();
        }
        let cost = file_cost(body.len() as u64);
        // No budget: only the name rule applies, and the order is discovery's.
        let all = select(&root, files.clone(), None, u64::MAX);
        assert_eq!(all.paths.len(), 5);
        assert_eq!((all.not_source, all.over_budget), (1, 0));
        // Room for three: the code, nearest the root first, before prose and data.
        let three = select(&root, files.clone(), Some(cost * 3), u64::MAX);
        assert_eq!(three.paths, ["a/b/c/deep.rs", "a/near.rs", "top.rs"]);
        assert_eq!((three.not_source, three.over_budget), (1, 2));
        let two = select(&root, files.clone(), Some(cost * 2), u64::MAX);
        assert_eq!(two.paths, ["a/near.rs", "top.rs"]);
        // Prose before data, and the same choice every time.
        let four = select(&root, files.clone(), Some(cost * 4), u64::MAX);
        assert_eq!(
            four.paths,
            ["a/b/c/deep.rs", "a/near.rs", "notes.md", "top.rs"]
        );
        assert_eq!(
            select(&root, files.clone(), Some(cost * 4), u64::MAX).paths,
            four.paths
        );
        // A budget that holds everything changes nothing.
        // The saved index has a size of its own to stay under: the same
        // order, and it is said which limit left files out.
        let on_disk = disk_cost(body.len() as u64);
        let small_index = select(&root, files.clone(), None, on_disk * 2);
        assert_eq!(small_index.paths, two.paths);
        assert_eq!((small_index.over_budget, small_index.over_disk), (3, true));
        assert!(!two.over_disk);
        let either = select(&root, files.clone(), Some(cost * 4), on_disk * 2);
        assert_eq!((either.paths.len(), either.over_disk), (2, true));
        let roomy = select(&root, files, Some(u64::MAX), u64::MAX);
        assert_eq!((roomy.paths.len(), roomy.over_budget), (5, 0));
    }

    #[test]
    fn installed_libraries_are_searched_while_there_is_room_and_left_out_first() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let files: Vec<String> = [
            "app/deep/in/the/tree/own.rs",
            "node_modules/pkg/index.js",
            "notes.md",
            "py/.venv/lib/site-packages/pkg/mod.py",
            "rows.csv",
            "src/venv.rs",
        ]
        .map(String::from)
        .to_vec();
        let body = "fn f() {}\n".repeat(100);
        for file in &files {
            fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            fs::write(root.join(file), &body).unwrap();
        }
        let cost = file_cost(body.len() as u64);
        assert_eq!(select(&root, files.clone(), None, u64::MAX).paths, files);
        // The project's own code, prose and data all come before a library.
        let own = select(&root, files.clone(), Some(cost * 4), u64::MAX);
        assert_eq!(
            own.paths,
            [
                "app/deep/in/the/tree/own.rs",
                "notes.md",
                "rows.csv",
                "src/venv.rs"
            ]
        );
        let five = select(&root, files, Some(cost * 5), u64::MAX);
        assert!(
            five.paths
                .contains(&"node_modules/pkg/index.js".to_string())
        );
        assert_eq!(five.over_budget, 1);
    }

    #[test]
    fn parallel_file_reads_preserve_order_bytes_and_eligibility() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let mut files = Vec::new();
        for index in 0..96 {
            let path = format!("{index:03}.rs");
            fs::write(
                root.join(&path),
                format!("\u{feff}fn archive_{index}() {{}}\r\n// 🦀\r\n"),
            )
            .unwrap();
            files.push(path);
        }
        for (path, bytes) in [
            ("binary", b"a\0b".to_vec()),
            ("invalid", vec![0xff]),
            ("large", vec![b'x'; MAX_FILE_BYTES + 1]),
            ("blank", b" \n\r\t".to_vec()),
        ] {
            fs::write(root.join(path), bytes).unwrap();
            files.push(path.into());
        }
        files.push("missing".into());
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("external.rs"), "fn external() {}").unwrap();
        files.push(outside.path().join("external.rs").to_str().unwrap().into());
        let serial = read_workspace_paths(&root, &files, 1).unwrap();
        assert_eq!(serial.len(), 96);
        for _ in 0..3 {
            let parallel = read_workspace_paths(&root, &files, 4).unwrap();
            assert_eq!(
                serial
                    .iter()
                    .map(|file| (&file.path, &file.text, &file.digest))
                    .collect::<Vec<_>>(),
                parallel
                    .iter()
                    .map(|file| (&file.path, &file.text, &file.digest))
                    .collect::<Vec<_>>(),
            );
        }
        assert!(serial[0].text.starts_with("fn archive_0"));
        assert!(serial[0].text.ends_with("// 🦀\r\n"));
        assert!(read_workspace_paths(&root, &[], 4).unwrap().is_empty());
    }

    #[test]
    fn persisted_features_preserve_scores_and_source_order() {
        let first = chunk_text("engine.rs", "pub fn parse_ledger() { load_accounts(); }\n");
        let second = chunk_text(
            "client.ts",
            "export function loadAccounts() { parse_ledger(); }\n",
        );
        let docs = chunk_text("guide.md", "The ledger parser loads account records.\n");
        let mut chunks = Vec::new();
        chunks.extend(second.clone());
        chunks.extend(first.clone());
        chunks.extend(docs.clone());
        // Duplicate and interleaved inputs are supported by the public ranker.
        chunks.extend(first.clone());
        let mut repeated_first = first.clone();
        repeated_first.extend(first);
        let files: Vec<PreparedFile> = [&repeated_first[..], &second, &docs]
            .into_iter()
            .map(|file| {
                let prepared = prepare_file(file);
                let encoded = serde_json::to_vec(&prepared).unwrap();
                let decoded: PreparedFile = serde_json::from_slice(&encoded).unwrap();
                assert!(decoded.matches(file));
                decoded
            })
            .collect();
        let restored = PreparedCorpus::from_files(&chunks, &files).unwrap();
        let fresh = PreparedCorpus::new(&chunks);
        for question in [
            "ledger parser",
            "loading accounts",
            "parse_ledger",
            "unmatched",
            "",
        ] {
            assert_eq!(
                restored.rank(question, |_| true),
                fresh.rank(question, |_| true)
            );
            assert_eq!(
                restored.rank(question, |c| c.path.ends_with(".rs")),
                fresh.rank(question, |c| c.path.ends_with(".rs"))
            );
        }
    }

    #[test]
    fn reused_identifiers_notice_new_declarations_and_removed_callers() {
        let callers = chunk_text("client.rs", "fn existing_client() { parse_ledger(); }\n");
        // Prepare before a declaration exists. Caching only names known to the
        // old corpus would miss this reference when the implementation appears.
        let retained = prepare_file(&callers);
        assert!(retained.identifiers.contains(&word_id("parse_ledger")));
        let implementation = chunk_text("engine.rs", "pub fn parse_ledger() {}\n");
        let new_file = prepare_file(&implementation);
        let mut combined = implementation.clone();
        combined.extend(callers);
        let refreshed = PreparedCorpus::from_files(&combined, [&new_file, &retained]).unwrap();
        assert_eq!(
            refreshed.rank("parse ledger", |_| true),
            rank_lexically(&combined, "parse ledger")
        );
        assert_eq!(
            refreshed.tables().chunks[0].symbols[0].reference_weight,
            1.0 + 2.0_f64.ln()
        );
        let removed = PreparedCorpus::from_files(&implementation, [&new_file]).unwrap();
        assert_eq!(removed.tables().chunks[0].symbols[0].reference_weight, 1.0);
        assert_eq!(
            removed.rank("parse ledger", |_| true),
            rank_lexically(&implementation, "parse ledger")
        );
    }

    #[test]
    fn file_chunks_match_a_walk_for_recorded_and_plain_arrays() {
        let mut paths = ["a.rs", "a/b.rs", "b.rs", "\u{e000}.rs", "\u{10000}.rs", "z"];
        paths.sort_by(|a, b| compare_text(a, b));
        let chunks: Vec<Chunk> = paths
            .iter()
            .enumerate()
            .flat_map(|(file, path)| {
                (0..=file % 3).map(move |part| Chunk {
                    path: (*path).to_owned(),
                    start_line: part * 40 + 1,
                    end_line: part * 40 + 40,
                    text: format!("{path} part {part}").into(),
                    lexical_score: 0.0,
                })
            })
            .collect();
        let agree = |corpus: &[Chunk]| {
            for path in paths.iter().copied().chain(["missing.rs", "", "a"]) {
                let walked: Vec<&Chunk> = corpus.iter().filter(|c| c.path == path).collect();
                assert_eq!(
                    file_chunks(corpus, path).collect::<Vec<_>>(),
                    walked,
                    "{path}"
                );
            }
        };
        agree(&chunks);
        // Tokens, as a walk over the text finds them.
        let holders = |corpus: &[Chunk], token: &str| -> Vec<String> {
            let mut paths: Vec<String> = corpus
                .iter()
                .filter(|chunk| {
                    chunk
                        .text
                        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                        .any(|word| word == token)
                })
                .map(|chunk| chunk.path.clone())
                .collect();
            paths.dedup();
            paths
        };
        assert!(chunks_with_token(&chunks, "part").is_none(), "not recorded");
        let prepared: Vec<PreparedFile> = chunks
            .chunk_by(|a, b| a.path == b.path)
            .map(prepare_file)
            .collect();
        let recorded = recorded_ranges_of(&chunks, &prepared).expect("sorted by path");
        agree(&chunks);
        for token in ["part", "2", "rs", "b", "z", "a", "missing", "par"] {
            let found: Vec<String> = chunks_with_token(&chunks, token)
                .expect("recorded")
                .iter()
                .map(|run| {
                    assert!(run.iter().all(|chunk| chunk.path == run[0].path));
                    run[0].path.clone()
                })
                .collect();
            assert_eq!(found, holders(&chunks, token), "{token}");
        }
        let any = |tokens: &[&str]| -> Option<Vec<String>> {
            Some(
                chunks_with_any_token(&chunks, tokens.iter().copied())?
                    .iter()
                    .map(|run| run[0].path.clone())
                    .collect(),
            )
        };
        let mut both = holders(&chunks, "2");
        both.extend(holders(&chunks, "b"));
        both.sort_by(|a, b| compare_text(a, b));
        both.dedup();
        assert_eq!(any(&["b", "2", "b", "missing"]), Some(both));
        assert_eq!(any(&[]), Some(Vec::new()));
        assert_eq!(any(&["part", "a.rs"]), None);
        // Not a plain identifier: the caller has to read the text.
        for token in ["", "a.rs", "part 1", "\u{e000}"] {
            assert!(chunks_with_token(&chunks, token).is_none(), "{token:?}");
        }
        // A part of the array is another slice: walked, never looked up.
        agree(&chunks[1..]);
        drop(recorded);
        agree(&chunks);
        let mut reversed = chunks.clone();
        reversed.reverse();
        assert!(recorded_ranges_of(&reversed, &prepared).is_none());
        agree(&reversed);
        assert!(recorded_ranges_of(&[], &prepared).is_none());
        // Records that are not these files: ranges only, no token lookups.
        let unaligned = recorded_ranges_of(&chunks, &prepared[1..]).expect("sorted");
        agree(&chunks);
        assert!(chunks_with_token(&chunks, "part").is_none());
        drop(unaligned);
    }

    #[test]
    fn text_order_is_that_of_utf16_code_units() {
        let texts = [
            "",
            "a",
            "ab",
            "b",
            "a/b.rs",
            "a-b.rs",
            "A",
            "\u{7f}",
            "\u{80}",
            "é",
            "éa",
            "\u{7ff}",
            "\u{800}",
            "\u{d7ff}",
            "\u{e000}",
            "\u{e001}",
            "\u{ffff}",
            "\u{10000}",
            "\u{10001}",
            "\u{10ffff}",
            "a\u{e000}",
            "a\u{10000}",
            "a\u{10000}b",
            "a\u{ffff}b",
            "\u{1f600}\u{e000}",
            "\u{1f600}\u{1f601}",
            "\u{ff5e}x",
        ];
        for a in texts {
            for b in texts {
                assert_eq!(
                    compare_text(a, b),
                    a.encode_utf16().cmp(b.encode_utf16()),
                    "{a:?} {b:?}"
                );
            }
        }
        // Not byte order: a character past U+FFFF sorts before U+E000.
        assert_eq!(compare_text("\u{10000}", "\u{e000}"), Ordering::Less);
        assert!("\u{10000}" > "\u{e000}");
    }

    #[test]
    fn files_that_may_define_a_name_are_known_without_text() {
        let source = [
            ("a.rs", "fn alpha() {}\nfn beta() { alpha(); }\n"),
            (
                "b.c",
                "static int gamma(int x) {\n    return alpha(x);\n}\nint delta(void);\n",
            ),
            ("c.ts", "export const delta = (x) => x;\nalpha();\n"),
            ("d.md", "fn alpha() {}\n"),
            ("e.go", "func (s *S) Alpha() {}\nfunc beta() {}\n"),
            ("f.py", "def alpha():\n    return gamma()\n"),
            // A candidate that a reading of the file does not bear out.
            (
                "g.c",
                "static int kernel(void)\n{\n\tif (alpha()) {\n\t\treturn 1;\n\t}\n}\n",
            ),
        ];
        let chunks: Vec<Chunk> = source
            .iter()
            .flat_map(|(path, text)| chunk_text(path, text))
            .collect();
        assert!(
            chunks_defining_any(&chunks, ["alpha"]).is_none(),
            "not recorded"
        );
        let prepared: Vec<PreparedFile> = chunks
            .chunk_by(|a, b| a.path == b.path)
            .map(prepare_file)
            .collect();
        let _recorded = recorded_ranges_of(&chunks, &prepared).expect("sorted by path");
        // As reading every file finds them: the files with a candidate, and
        // whether a declaration there has one of the names.
        let walked = |names: &[&str]| -> Vec<(String, bool)> {
            chunks
                .chunk_by(|a, b| a.path == b.path)
                .filter(|file| {
                    file.iter().any(|chunk| {
                        crate::context::candidate_names(&chunk.path, &chunk.text)
                            .any(|name| names.contains(&name))
                    })
                })
                .map(|file| {
                    let declares = crate::context::declaration_names(&file[0].path, file)
                        .iter()
                        .any(|name| names.contains(&name.as_str()));
                    (file[0].path.clone(), declares)
                })
                .collect()
        };
        let looked_up = |names: &[&str]| -> Vec<(String, bool)> {
            chunks_defining_any(&chunks, names.iter().copied())
                .expect("recorded")
                .iter()
                .map(|(run, declares)| (run[0].path.clone(), *declares))
                .collect()
        };
        for names in [
            &["alpha"][..],
            &["beta"],
            &["gamma"],
            &["delta"],
            &["Alpha", "delta", "missing"],
            &["alpha", "beta", "gamma", "delta", "Alpha", "x", "s", "S"],
            &["kernel", "alpha"],
            &["missing"],
            &["a.rs", ""],
            &[],
        ] {
            assert_eq!(looked_up(names), walked(names), "{names:?}");
        }
        // Mentions are not definitions, and a file of no known language
        // defines nothing.
        let found = |path: &str| (path.to_owned(), true);
        assert_eq!(looked_up(&["alpha"]), [found("a.rs"), found("f.py")]);
        assert_eq!(looked_up(&["delta"]), [found("c.ts")]);
        assert_eq!(looked_up(&["kernel"]), [("g.c".to_owned(), false)]);
    }

    #[test]
    fn invalid_prepared_records_are_rejected() {
        let chunks = chunk_text("engine.rs", "fn parse_ledger() {}\n");
        let prepared = prepare_file(&chunks);
        assert!(prepared.matches(&chunks));
        let changed = chunk_text("engine.rs", "fn other_ledger() {}\n");
        assert!(!prepared.matches(&changed));
        let renamed = chunk_text("renamed.rs", "fn parse_ledger() {}\n");
        assert!(!prepared.matches(&renamed));
        let mut corrupt = prepared.clone();
        Arc::make_mut(&mut corrupt.chunks[0].content).length = usize::MAX;
        assert!(!corrupt.matches(&chunks));
        let mut corrupt = prepared.clone();
        Arc::make_mut(&mut corrupt.chunks[0].content).entries[0].1 = u32::MAX;
        assert!(!corrupt.matches(&chunks));
        let mut corrupt = prepared.clone();
        corrupt.chunks[0].symbols[0].name = word_id("not_in_source");
        assert!(!corrupt.matches(&chunks));
        assert!(PreparedCorpus::from_files(&chunks, []).is_err());
        assert!(PreparedCorpus::from_files(&chunks, [&prepared, &prepared]).is_err());
        let mut corrupt = prepared;
        corrupt.chunks.clear();
        assert!(PreparedCorpus::from_files(&chunks, [&corrupt]).is_err());
    }

    #[test]
    fn code_names_and_word_variants() {
        assert_eq!(
            tokenize("HTTPServer parseRaceboxCSV save_project_v2"),
            [
                "http", "server", "parse", "racebox", "csv", "save", "project", "v2"
            ]
        );
        let chunks = chunk_text("project.rs", "fn atomic_rename() {}\n");
        assert_eq!(
            rank_lexically(&chunks, "where is renaming done atomically"),
            rank_lexically(&chunks, "rename atomic")
        );
    }
    #[test]
    fn function_boundaries_and_overlap() {
        let text = format!(
            "header\r\n// doc\r\npub(crate) async fn parse() {{\r\n{}",
            vec!["body"; 125].join("\r")
        );
        let c = chunk_text("x.rs", &text);
        assert_eq!(
            c.iter()
                .map(|c| (c.start_line, c.end_line))
                .collect::<Vec<_>>(),
            [(1, 1), (2, 121), (117, 128)]
        );
        assert!(chunk_text("x.rs", "").is_empty());
    }
    #[test]
    fn deterministic_utf16_ties_and_limit() {
        assert_eq!(compare_text("\u{10000}", "\u{e000}"), Ordering::Less);
        let chunks: Vec<_> = (0..80)
            .rev()
            .flat_map(|i| chunk_text(&format!("{i:02}.txt"), "needle"))
            .collect();
        let ranked = rank_lexically(&chunks, "needle");
        assert_eq!(ranked.len(), SHORTLIST_LIMIT);
        assert_eq!(ranked[0].path, "00.txt");
        assert_eq!(ranked[SHORTLIST_LIMIT - 1].path, "59.txt");
        assert!(rank_lexically(&chunks, "where is it").is_empty());
    }
    #[test]
    fn workspace_ignores_and_decoding_limits() {
        let temp = std::env::temp_dir().join(format!(
            "oko-rust-search-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(temp.join(".git")).unwrap();
        fs::write(temp.join(".gitignore"), "ignored.ts\n").unwrap();
        fs::write(temp.join("good.ts"), "const needle = true;\n").unwrap();
        fs::write(temp.join("bom.txt"), b"\xef\xbb\xbfneedle").unwrap();
        fs::write(temp.join("ignored.ts"), "needle").unwrap();
        fs::write(temp.join(".hidden"), "needle").unwrap();
        fs::write(temp.join("binary.dat"), b"needle\0").unwrap();
        fs::write(temp.join("invalid.dat"), b"needle\xc3\x28").unwrap();
        fs::write(temp.join("large.txt"), vec![b'n'; MAX_FILE_BYTES + 1]).unwrap();
        let result = search_workspace(&temp, "needle");
        fs::remove_dir_all(&temp).unwrap();
        let result = result.unwrap();
        assert_eq!(
            result.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
            ["bom.txt", "good.ts"]
        );
        assert_eq!(result[0].text, "needle");
    }

    #[test]
    fn big_parsed_files_are_read_and_minified_or_unparsed_ones_are_not() {
        let temp = std::env::temp_dir().join(format!("oko-big-{}", std::process::id()));
        fs::create_dir_all(&temp).unwrap();
        let temp = temp.canonicalize().unwrap();
        let body = "export function needle() {\n  return 1;\n}\n".repeat(MAX_FILE_BYTES / 40 + 1);
        assert!(body.len() > MAX_FILE_BYTES && body.len() < file_byte_limit("a.ts"));
        fs::write(temp.join("big.ts"), &body).unwrap();
        fs::write(temp.join("big.txt"), &body).unwrap();
        fs::write(
            temp.join("min.js"),
            format!("var needle={};", "x".repeat(MAX_FILE_BYTES + 1)),
        )
        .unwrap();
        fs::write(
            temp.join("huge.ts"),
            "export function needle() {}\n".repeat(file_byte_limit("a.ts") / 28 + 1),
        )
        .unwrap();
        let files: Vec<String> = ["big.ts", "big.txt", "min.js", "huge.ts"]
            .into_iter()
            .map(String::from)
            .collect();
        let read = read_workspace_paths(&temp, &files, 1).unwrap();
        fs::remove_dir_all(&temp).unwrap();
        assert_eq!(
            read.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            ["big.ts"]
        );
    }

    #[test]
    fn focused_terms_keep_identifiers_and_literals_and_drop_constraint_clauses() {
        let short = "where is the session cookie signed";
        assert!(focused_terms(short).is_none());
        let long = "Locate the code that selects the response decoder from the Content-Encoding header in `_decoders.py` and returns a MultiDecoder for several encodings. The existing DecodingError behaviour must remain unchanged and the public API should not change; only the selection logic may be touched. Do not modify tests.";
        let focused = focused_terms(long).unwrap();
        for word in [
            "_decoders.py",
            "MultiDecoder",
            "DecodingError",
            "Content-Encoding",
        ] {
            assert!(focused.contains(word), "{focused}");
        }
        assert!(
            !focused.contains("must remain unchanged") && !focused.contains("modify tests"),
            "{focused}"
        );
        let raw = chunk_text(
            "a.py",
            "def select_decoder(header):\n    return MultiDecoder([])\n",
        );
        let other = chunk_text("b.py", "class DecodingError(Exception):\n    pass\n");
        let fused = fuse_rankings(raw.clone(), other.clone());
        assert_eq!(fused.len(), 2);
        assert_eq!(fused[0].path, "a.py", "the raw ranking's order breaks ties");
    }

    #[test]
    fn definition_aligned_chunks_start_at_decorators_merge_short_ones_and_restore() {
        let mut source = String::from("import os\n\nX = 1\n\n");
        for i in 0..6 {
            source.push_str(&format!("@decorator\ndef tiny{i}():\n    return {i}\n\n"));
        }
        source.push_str("class Big:\n    \"\"\"Doc.\"\"\"\n");
        for m in 0..3 {
            source.push_str(&format!("    @property\n    def method{m}(self):\n"));
            for j in 0..30 {
                source.push_str(&format!("        step{j}()\n"));
            }
            source.push_str(&format!(
                "        def inner{m}():\n            pass\n        return {m}\n"
            ));
        }
        let facts = crate::navigation::NavigationPreparer::default().prepare("app.py", &source);
        let chunks = chunk_by_definitions("app.py", &source, &facts.definitions);
        let ranges: Vec<_> = chunks.iter().map(|c| (c.start_line, c.end_line)).collect();
        // Six 4-line functions merge into 20-line sections; every chunk starts
        // at a decorator or the file/class start, never inside a body.
        let starts: Vec<&str> = chunks
            .iter()
            .map(|c| c.text.lines().next().unwrap().trim())
            .collect();
        assert!(
            starts
                .iter()
                .all(|s| s.starts_with('@') || s.starts_with("import") || s.starts_with("class")),
            "{starts:?}"
        );
        assert!(
            chunks
                .iter()
                .all(|c| c.end_line - c.start_line < FUNCTION_CHUNK_LINES)
        );
        assert!(chunks.len() >= 4 && chunks.len() <= 8, "{ranges:?}");
        assert!(
            !starts.iter().any(|s| s.starts_with("def inner")),
            "{starts:?}"
        );
        // Full coverage, restorable from the persisted ranges.
        assert_eq!(chunks[0].start_line, 1);
        assert_eq!(
            chunks.last().unwrap().end_line,
            source.trim_end().lines().count()
        );
        let prepared = prepare_file(&chunks);
        assert_eq!(
            prepared.restore_chunks("app.py", &source).unwrap().len(),
            chunks.len()
        );
    }

    #[test]
    fn definition_chunks_cover_functions_methods_and_class_headers_only() {
        let text = "import x from 'y';\nconst TABLE = {\n  a: 1,\n  b: 2,\n};\nexport class Server {\n  private field = 1;\n  handle() {\n    return 1;\n  }\n}\nexport function run() {\n  return 2;\n}\n";
        let facts = crate::navigation::NavigationPreparer::default().prepare("server.ts", text);
        let chunks = chunk_definitions("server.ts", text, &facts.definitions);
        assert_eq!(
            chunks
                .iter()
                .map(|c| (c.start_line, c.end_line))
                .collect::<Vec<_>>(),
            [(6, 7), (8, 10), (12, 14)]
        );
        assert!(chunks[0].text.starts_with("export class Server"));
        assert!(chunks.iter().all(|c| !c.text.contains("TABLE")));
        let prepared = FilePreparer::default().prepare_definition_chunks("server.ts", &chunks);
        assert_eq!(prepared.restore_chunks("server.ts", text).unwrap().len(), 3);
        assert!(
            prepare_file(&chunks)
                .restore_chunks("server.ts", text)
                .is_none()
        );
        // A file with only a table has nothing to chunk and restores as empty.
        let table = "export const TABLE = {\n  a: 1,\n};\n";
        let facts = crate::navigation::NavigationPreparer::default().prepare("table.ts", table);
        let none = chunk_definitions("table.ts", table, &facts.definitions);
        assert!(none.is_empty());
        let empty = FilePreparer::default().prepare_definition_chunks("table.ts", &none);
        assert_eq!(empty.path, "table.ts");
        assert_eq!(empty.restore_chunks("table.ts", table), Some(vec![]));
        // Two chunkless files must coexist in one corpus.
        let other = FilePreparer::default().prepare_definition_chunks("other.ts", &none);
        assert!(PreparedCorpus::from_files(&[], [&empty, &other]).is_ok());
    }
}

#[cfg(test)]
#[path = "bm25_tests.rs"]
mod bm25_tests;
