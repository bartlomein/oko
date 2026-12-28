//! Word lists as the saved index keeps them, and ranking read from them.
//!
//! A snapshot in memory holds, for every chunk, how often each word occurs
//! in it. On a large folder that is most of what the index weighs. The saved
//! index holds the same counts the other way round: for a word, the files
//! and chunks it occurs in. A search reads the lists of its own few words and
//! nothing else.
//!
//! A list is cut into blocks by file number, `BLOCK_FILES` files to a block,
//! so that a changed file rewrites one known block per word. A block is a run
//! of groups, one per file, in file order: the file's number, the length of
//! its payload, the payload. What a payload holds depends on the kind of
//! list. All numbers are LEB128.
//!
//! Scores must equal those of the tables in memory to the last bit: the same
//! formula, the same order of additions, counts that are exact.
use super::{Candidate, Chunk, PreparedFile};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Files whose entries for one word share a block.
pub(crate) const BLOCK_FILES: u32 = 1024;

/// What a list says about its word.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Kind {
    /// The chunks whose text holds the word: (chunk in file, count) pairs.
    Content = 0,
    /// The files whose path holds the word: its count.
    Path = 1,
    /// The declared names that hold the word: (chunk in file, symbol in
    /// chunk, count, words in the name, the name's number, whether the
    /// symbol's own file mentions the name).
    Symbol = 2,
}
impl Kind {
    pub(crate) fn number(self) -> u8 {
        self as u8
    }
}

fn put(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}
fn take(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}
fn take_u32(bytes: &mut &[u8]) -> Option<u32> {
    u32::try_from(take(bytes)?).ok()
}

/// The groups of a block: each file's number and payload, in file order.
/// `None` ends a block that is not well formed.
pub(crate) fn groups(mut block: &[u8]) -> impl Iterator<Item = Option<(u32, &[u8])>> {
    let mut last: Option<u32> = None;
    let mut broken = false;
    std::iter::from_fn(move || {
        if block.is_empty() || broken {
            return None;
        }
        let group = (|| {
            let file = take_u32(&mut block)?;
            let length = usize::try_from(take(&mut block)?).ok()?;
            if last.is_some_and(|last| last >= file) || length > block.len() {
                return None;
            }
            let (payload, rest) = block.split_at(length);
            block = rest;
            last = Some(file);
            Some((file, payload))
        })();
        broken = group.is_none();
        Some(group)
    })
}

/// `block` with the groups of the files in `edits` replaced (`Some`) or
/// taken out (`None`). `edits` is in file order, each file once.
pub(crate) fn edit_block(block: &[u8], edits: &[(u32, Option<&[u8]>)]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(block.len());
    let mut edits = edits.iter().peekable();
    let write = |out: &mut Vec<u8>, file: u32, payload: &[u8]| {
        put(out, file.into());
        put(out, payload.len() as u64);
        out.extend_from_slice(payload);
    };
    for group in groups(block) {
        let (file, payload) = group.context("A word list block is damaged")?;
        while let Some((edited, new)) = edits.next_if(|(edited, _)| *edited < file) {
            if let Some(new) = new {
                write(&mut out, *edited, new);
            }
        }
        match edits.next_if(|(edited, _)| *edited == file) {
            Some((_, Some(new))) => write(&mut out, file, new),
            Some((_, None)) => {}
            None => write(&mut out, file, payload),
        }
    }
    for (edited, new) in edits {
        if let Some(new) = new {
            write(&mut out, *edited, new);
        }
    }
    Ok(out)
}

/// What ranking and chunk building need of one file without its record:
/// kept in memory for every file of a snapshot that ranks from saved lists.
/// Word numbers are those of the saved index.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FileMeta {
    /// Each chunk's first line, last line and number of words.
    chunks: Vec<(u32, u32, u32)>,
    /// Words in the path.
    path_length: u32,
    /// Declared names in all chunks, and the words in them.
    symbols: u32,
    symbol_length: u64,
    pub(super) code: bool,
    parse_only: bool,
    /// As `PreparedFile::identifiers`, `declared`, `candidates` and
    /// `definitions`.
    pub(super) identifiers: Arc<[u32]>,
    pub(super) declared: Arc<[u32]>,
    pub(super) candidates: Arc<[u32]>,
    pub(super) definitions: Arc<[u32]>,
}
impl FileMeta {
    pub(crate) fn chunk_count(&self) -> usize {
        self.chunks.len()
    }
    /// The largest word number among the file's names, or zero.
    pub(crate) fn largest_word(&self) -> u32 {
        // All are sorted.
        self.identifiers
            .last()
            .copied()
            .max(self.declared.last().copied())
            .max(self.candidates.last().copied())
            .max(self.definitions.last().copied())
            .unwrap_or(0)
    }
    pub(crate) fn names(&self) -> super::RecordedNames {
        super::RecordedNames {
            identifiers: Arc::clone(&self.identifiers),
            declared: Arc::clone(&self.declared),
            candidates: Arc::clone(&self.candidates),
            definitions: Arc::clone(&self.definitions),
        }
    }
    /// As `PreparedFile::saved_chunks`.
    pub(crate) fn saved_chunks(
        &self,
        path: &str,
        file: &Arc<super::SavedFile>,
    ) -> Option<Vec<Chunk>> {
        if self.chunks.is_empty() {
            return Some(Vec::new());
        }
        super::tiled(
            self.chunks
                .iter()
                .map(|&(start, end, _)| (start as usize, end as usize)),
            self.parse_only,
        )?;
        self.chunks
            .iter()
            .map(|&(start, end, _)| {
                Some(Chunk {
                    path: path.to_owned(),
                    start_line: start as usize,
                    end_line: end as usize,
                    text: super::Text::saved(file, start as usize, end as usize)?,
                    lexical_score: 0.0,
                })
            })
            .collect()
    }
}

/// One file's part of every word list it is in: for each (word, kind), in
/// that order and each once, where its payload lies in `bytes`.
#[derive(Default)]
pub(crate) struct Postings {
    pub entries: Vec<(u32, Kind, std::ops::Range<u32>)>,
    pub bytes: Vec<u8>,
}
impl Postings {
    /// Each (word, kind) with its payload.
    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = (u32, Kind, &[u8])> {
        self.entries.iter().map(|(word, kind, range)| {
            (
                *word,
                *kind,
                &self.bytes[range.start as usize..range.end as usize],
            )
        })
    }
}

impl PreparedFile {
    /// What stays in memory of this record once its lists are saved. The
    /// record must hold the saved index's word numbers.
    pub(crate) fn meta(&self) -> Option<FileMeta> {
        let narrow = |value: usize| u32::try_from(value).ok();
        Some(FileMeta {
            chunks: self
                .chunks
                .iter()
                .map(|chunk| {
                    Some((
                        narrow(chunk.start_line)?,
                        narrow(chunk.end_line)?,
                        narrow(chunk.content.length)?,
                    ))
                })
                .collect::<Option<_>>()?,
            path_length: narrow(self.path_field.length)?,
            symbols: narrow(self.chunks.iter().map(|chunk| chunk.symbols.len()).sum())?,
            symbol_length: self
                .chunks
                .iter()
                .flat_map(|chunk| &chunk.symbols)
                .map(|symbol| symbol.field.length as u64)
                .sum(),
            code: self.code,
            parse_only: self.parse_only,
            identifiers: Arc::clone(&self.identifiers),
            declared: Arc::clone(&self.declared),
            candidates: Arc::clone(&self.candidates),
            definitions: Arc::clone(&self.definitions),
        })
    }

    /// This file's part of every word list, by word and kind. The record
    /// must hold the saved index's word numbers.
    pub(crate) fn postings(&self) -> Postings {
        // (word, kind, payload numbers), sorted so that one word's entries
        // of one kind are adjacent and in chunk order.
        let mut entries: Vec<(u32, Kind, [u32; 6])> = Vec::new();
        for &(word, count) in self.path_field.entries.iter() {
            entries.push((word, Kind::Path, [count, 0, 0, 0, 0, 0]));
        }
        for (index, chunk) in self.chunks.iter().enumerate() {
            let index = index as u32;
            for &(word, count) in chunk.content.entries.iter() {
                entries.push((word, Kind::Content, [index, count, 0, 0, 0, 0]));
            }
            for (number, symbol) in chunk.symbols.iter().enumerate() {
                let own = self.code && self.identifiers.binary_search(&symbol.name).is_ok();
                for &(word, count) in symbol.field.entries.iter() {
                    entries.push((
                        word,
                        Kind::Symbol,
                        [
                            index,
                            number as u32,
                            count,
                            symbol.field.length as u32,
                            symbol.name,
                            own.into(),
                        ],
                    ));
                }
            }
        }
        entries.sort_unstable();
        let mut postings = Postings::default();
        for (word, kind, numbers) in entries {
            let at = postings.bytes.len() as u32;
            match postings.entries.last_mut() {
                Some((last_word, last_kind, _)) if (*last_word, *last_kind) == (word, kind) => {}
                _ => postings.entries.push((word, kind, at..at)),
            }
            let used = match kind {
                Kind::Path => 1,
                Kind::Content => 2,
                Kind::Symbol => 6,
            };
            for number in &numbers[..used] {
                put(&mut postings.bytes, (*number).into());
            }
            postings.entries.last_mut().expect("pushed above").2.end = postings.bytes.len() as u32;
        }
        postings
    }
}

/// Reads word lists out of one saved index as of one moment of it.
pub(crate) trait Lists: Send + Sync {
    /// For each (word, kind), the blocks of its list in file order, joined.
    fn lists(&self, wanted: &[(u32, Kind)]) -> Result<Vec<Vec<u8>>>;
    /// The saved index's number of each word, where it has one.
    fn numbers(&self, words: &[&str]) -> Result<Vec<Option<u32>>>;
    /// The words behind numbers; empty for a number without a word.
    fn names(&self, numbers: &[u32]) -> Result<Vec<String>>;
    /// A read failed or gave lists that cannot be right: what was built on
    /// this saved index must not be used again.
    fn fail(&self);
}

/// One file of a `StoredIndex`, in corpus order.
struct IndexedFile {
    first_chunk: u32,
    meta: Arc<FileMeta>,
}

/// Ranking tables read from the saved index's word lists as a search needs
/// them. Gives what `Tables` gives for the same chunks, to the last bit.
pub(crate) struct StoredIndex {
    lists: Arc<dyn Lists>,
    files: Vec<IndexedFile>,
    /// File number -> place in `files`, or `u32::MAX`.
    places: Vec<u32>,
    chunk_count: usize,
    content_length: u64,
    path_length: u64,
    symbols: u64,
    symbol_length: u64,
    /// For each word number, the code files that mention it as an
    /// identifier.
    references: Vec<u32>,
}

/// BM25 as `FieldStats::score` computes one term of it.
fn term_score(documents: f64, average: f64, df: f64, tf: f64, length: f64) -> f64 {
    const K1: f64 = 1.2;
    const B: f64 = 0.75;
    let norm = K1 * (1.0 - B + B * length / average);
    let idf = (1.0 + (documents - df + 0.5) / (df + 0.5)).ln();
    idf * (tf * (K1 + 1.0) / (tf + norm))
}

impl StoredIndex {
    /// `files`: each file's number in the saved index and what is kept of
    /// it, in the order their chunks stand in the chunk array.
    pub(crate) fn new(
        lists: Arc<dyn Lists>,
        files: impl IntoIterator<Item = (u32, Arc<FileMeta>)>,
    ) -> Result<Self> {
        let mut index = Self {
            lists,
            files: Vec::new(),
            places: Vec::new(),
            chunk_count: 0,
            content_length: 0,
            path_length: 0,
            symbols: 0,
            symbol_length: 0,
            references: Vec::new(),
        };
        for (id, meta) in files {
            let place = u32::try_from(index.files.len()).context("Too many files")?;
            if index.places.len() <= id as usize {
                index.places.resize(id as usize + 1, u32::MAX);
            }
            if index.places[id as usize] != u32::MAX {
                bail!("Two files share a number in the saved index");
            }
            index.places[id as usize] = place;
            let chunks = meta.chunks.len() as u64;
            index.content_length += meta
                .chunks
                .iter()
                .map(|&(_, _, length)| u64::from(length))
                .sum::<u64>();
            // Every chunk counts its file's path once.
            index.path_length += chunks * u64::from(meta.path_length);
            index.symbols += u64::from(meta.symbols);
            index.symbol_length += meta.symbol_length;
            if meta.code {
                for &name in meta.identifiers.iter() {
                    let name = name as usize;
                    if index.references.len() <= name {
                        index.references.resize(name + 1, 0);
                    }
                    index.references[name] += 1;
                }
            }
            index.files.push(IndexedFile {
                first_chunk: u32::try_from(index.chunk_count).context("Too many chunks")?,
                meta,
            });
            index.chunk_count += chunks as usize;
        }
        Ok(index)
    }

    pub(crate) fn chunk_count(&self) -> usize {
        self.chunk_count
    }

    fn file(&self, id: u32) -> Option<&IndexedFile> {
        let place = *self.places.get(id as usize)?;
        self.files.get(place as usize)
    }

    /// The saved index's number of each word, where it has one.
    pub(crate) fn numbers(&self, words: &[&str]) -> Option<Vec<Option<u32>>> {
        self.lists
            .numbers(words)
            .inspect_err(|_| self.lists.fail())
            .ok()
    }
    /// The words behind numbers.
    pub(crate) fn names(&self, numbers: &[u32]) -> Option<Vec<String>> {
        self.lists
            .names(numbers)
            .inspect_err(|_| self.lists.fail())
            .ok()
    }

    /// Every chunk of `chunks` that scores above zero for `terms`, in the
    /// order of `chunks`, which must be the array this index was built for.
    /// `terms` are the question's stems in the order their scores are added.
    /// Nothing when the lists cannot be read; the failure is noted.
    pub(super) fn candidates<'a>(
        &self,
        chunks: &'a [Chunk],
        terms: &[String],
        include: impl Fn(&Chunk) -> bool,
    ) -> Vec<Candidate<'a>> {
        match self.scores(terms) {
            Ok(scores) if chunks.len() == self.chunk_count => scores
                .into_iter()
                .map(|(index, baseline, symbol_aware)| Candidate {
                    chunk: &chunks[index],
                    baseline,
                    symbol_aware,
                    fusion: 0.0,
                })
                .filter(|candidate| include(candidate.chunk))
                .collect(),
            _ => {
                self.lists.fail();
                Vec::new()
            }
        }
    }

    /// (chunk, baseline score, symbol-aware score) of every chunk whose
    /// symbol-aware score is above zero, in chunk order.
    fn scores(&self, terms: &[String]) -> Result<Vec<(usize, f64, f64)>> {
        let texts: Vec<&str> = terms.iter().map(String::as_str).collect();
        let numbers = self.lists.numbers(&texts)?;
        let known: Vec<u32> = numbers.iter().flatten().copied().collect();
        let wanted: Vec<(u32, Kind)> = [Kind::Content, Kind::Path, Kind::Symbol]
            .into_iter()
            .flat_map(|kind| known.iter().map(move |&word| (word, kind)))
            .collect();
        let lists = self.lists.lists(&wanted)?;
        let (content_lists, rest) = lists.split_at(known.len());
        let (path_lists, symbol_lists) = rest.split_at(known.len());
        let damaged = || anyhow::anyhow!("A word list does not match the files it names");

        let documents = self.chunk_count as f64;
        // Sums per chunk and per file, each term added in the order of
        // `terms`: a term a chunk lacks adds nothing, as it adds 0.0 there.
        let mut content = vec![0.0f64; self.chunk_count];
        let mut touched: Vec<u32> = Vec::new();
        let mut hit = vec![false; self.chunk_count];
        if self.content_length > 0 {
            let average = self.content_length as f64 / documents;
            for list in content_lists {
                // The word's document count is the number of chunks listed.
                // (chunk, count, words in the chunk)
                let mut entries: Vec<(u32, u32, u32)> = Vec::new();
                for group in groups(list) {
                    let (id, mut payload) = group.ok_or_else(damaged)?;
                    let file = self.file(id).ok_or_else(damaged)?;
                    while !payload.is_empty() {
                        let chunk = take_u32(&mut payload).ok_or_else(damaged)?;
                        let count = take_u32(&mut payload).ok_or_else(damaged)?;
                        let &(_, _, length) =
                            file.meta.chunks.get(chunk as usize).ok_or_else(damaged)?;
                        if count == 0 || length == 0 {
                            return Err(damaged());
                        }
                        entries.push((file.first_chunk + chunk, count, length));
                    }
                }
                let df = entries.len() as f64;
                for (chunk, count, length) in entries {
                    content[chunk as usize] +=
                        term_score(documents, average, df, f64::from(count), f64::from(length));
                    if !std::mem::replace(&mut hit[chunk as usize], true) {
                        touched.push(chunk);
                    }
                }
            }
        }
        // The path is one field shared by a file's chunks; every chunk is a
        // document of it.
        let mut path = vec![0.0f64; self.files.len()];
        let mut path_hit: Vec<u32> = Vec::new();
        if self.path_length > 0 {
            let average = self.path_length as f64 / documents;
            for list in path_lists {
                let mut entries: Vec<(u32, u32)> = Vec::new();
                let mut df = 0u64;
                for group in groups(list) {
                    let (id, mut payload) = group.ok_or_else(damaged)?;
                    let place = *self.places.get(id as usize).ok_or_else(damaged)?;
                    let file = self.files.get(place as usize).ok_or_else(damaged)?;
                    let count = take_u32(&mut payload).ok_or_else(damaged)?;
                    if !payload.is_empty() || count == 0 || file.meta.path_length == 0 {
                        return Err(damaged());
                    }
                    df += file.meta.chunks.len() as u64;
                    entries.push((place, count));
                }
                let df = df as f64;
                for (place, count) in entries {
                    let length = f64::from(self.files[place as usize].meta.path_length);
                    if path[place as usize] == 0.0 {
                        path_hit.push(place);
                    }
                    path[place as usize] +=
                        term_score(documents, average, df, f64::from(count), length);
                }
            }
        }
        // Each declared name is a document of its own; a chunk takes the
        // best of its names, weighted by how many other files mention it.
        let mut symbols: std::collections::HashMap<(u32, u32), (f64, u32, bool)> =
            std::collections::HashMap::new();
        if self.symbol_length > 0 {
            let symbol_documents = self.symbols as f64;
            let average = self.symbol_length as f64 / symbol_documents;
            for list in symbol_lists {
                let mut entries: Vec<(u32, u32, u32, u32, u32, bool)> = Vec::new();
                for group in groups(list) {
                    let (id, mut payload) = group.ok_or_else(damaged)?;
                    let file = self.file(id).ok_or_else(damaged)?;
                    while !payload.is_empty() {
                        let mut next = || take_u32(&mut payload).ok_or_else(damaged);
                        let (chunk, symbol, count, length, name, own) =
                            (next()?, next()?, next()?, next()?, next()?, next()?);
                        if chunk as usize >= file.meta.chunks.len()
                            || count == 0
                            || length == 0
                            || own > 1
                        {
                            return Err(damaged());
                        }
                        entries.push((
                            file.first_chunk + chunk,
                            symbol,
                            count,
                            length,
                            name,
                            own == 1,
                        ));
                    }
                }
                let df = entries.len() as f64;
                for (chunk, symbol, count, length, name, own) in entries {
                    let entry = symbols.entry((chunk, symbol)).or_insert((0.0, name, own));
                    entry.0 += term_score(
                        symbol_documents,
                        average,
                        df,
                        f64::from(count),
                        f64::from(length),
                    );
                }
            }
        }
        let mut best_symbol: std::collections::HashMap<u32, f64> = std::collections::HashMap::new();
        for ((chunk, _), (score, name, own)) in symbols {
            let mentioned = self.references.get(name as usize).copied().unwrap_or(0);
            let other_files = (mentioned as usize)
                .checked_sub(usize::from(own))
                .ok_or_else(damaged)?;
            let weight = 1.0 + (other_files as f64).ln_1p().min(2.0);
            let best = best_symbol.entry(chunk).or_insert(0.0);
            *best = f64::max(*best, weight * score);
        }
        for &chunk in best_symbol.keys() {
            if !std::mem::replace(&mut hit[chunk as usize], true) {
                touched.push(chunk);
            }
        }
        for place in path_hit {
            let file = &self.files[place as usize];
            for chunk in file.first_chunk..file.first_chunk + file.meta.chunks.len() as u32 {
                if !std::mem::replace(&mut hit[chunk as usize], true) {
                    touched.push(chunk);
                }
            }
        }
        touched.sort_unstable();
        let mut scores = Vec::with_capacity(touched.len());
        let mut file = 0usize;
        for chunk in touched {
            // `touched` ascends, so the file a chunk is in only moves on.
            while file + 1 < self.files.len() && self.files[file + 1].first_chunk <= chunk {
                file += 1;
            }
            let baseline = content[chunk as usize] + 0.3 * path[file];
            let score = baseline + best_symbol.get(&chunk).copied().unwrap_or(0.0);
            if score > 0.0 {
                scores.push((chunk as usize, baseline, score));
            }
        }
        Ok(scores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ranking::RankingIntent;
    use crate::search::{FilePreparer, PreparedCorpus, Ranker, chunk_text, known_word, word_name};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Word lists held in memory, cut into blocks as the saved index cuts
    /// them. The process's word numbers stand in for the saved index's.
    #[derive(Default)]
    struct MemoryLists {
        blocks: BTreeMap<(u32, u8, u32), Vec<u8>>,
        failed: AtomicBool,
    }
    impl MemoryLists {
        fn put(&mut self, file: u32, record: &PreparedFile) {
            for (word, kind, payload) in record.postings().iter() {
                let key = (word, kind.number(), file / BLOCK_FILES);
                let block = self.blocks.entry(key).or_default();
                *block = edit_block(block, &[(file, Some(payload))]).unwrap();
            }
        }
        fn take(&mut self, file: u32, record: &PreparedFile) {
            for (word, kind, _) in record.postings().iter() {
                let key = (word, kind.number(), file / BLOCK_FILES);
                let block = self.blocks.get_mut(&key).unwrap();
                *block = edit_block(block, &[(file, None)]).unwrap();
            }
        }
    }
    impl Lists for MemoryLists {
        fn lists(&self, wanted: &[(u32, Kind)]) -> Result<Vec<Vec<u8>>> {
            Ok(wanted
                .iter()
                .map(|&(word, kind)| {
                    self.blocks
                        .range((word, kind.number(), 0)..=(word, kind.number(), u32::MAX))
                        .flat_map(|(_, block)| block.iter().copied())
                        .collect()
                })
                .collect())
        }
        fn numbers(&self, words: &[&str]) -> Result<Vec<Option<u32>>> {
            Ok(words.iter().map(|word| known_word(word)).collect())
        }
        fn names(&self, numbers: &[u32]) -> Result<Vec<String>> {
            Ok(numbers
                .iter()
                .map(|&number| word_name(number).map_or(String::new(), |name| name.to_string()))
                .collect())
        }
        fn fail(&self) {
            self.failed.store(true, Ordering::Relaxed);
        }
    }

    const QUESTIONS: &[&str] = &[
        "where is the workspace cache loaded",
        "rank_with_intent",
        "PreparedCorpus from_shared_files",
        "how are chunks cut along definitions",
        "src search cache store",
        "watch for file changes and reconcile",
        "fn load",
        "navigation index definitions by name",
        "tests for the prompt hook",
        "sqlite transaction replace rows",
        "lupa reranker timeout",
        "README install",
        "connected files one hop",
        "the",
        "zzzunknownword",
        "context packet excerpt budget",
        "mcp search tool input",
        "usages unused definitions",
    ];

    /// This crate's own sources, chunked, with scattered file numbers.
    fn corpus() -> (Vec<Chunk>, Vec<(u32, PreparedFile)>) {
        let mut paths: Vec<std::path::PathBuf> = ["src", "src/context", "src/search", "docs"]
            .iter()
            .flat_map(|folder| std::fs::read_dir(folder).into_iter().flatten().flatten())
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        paths.push("README.md".into());
        let mut paths: Vec<String> = paths
            .iter()
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .collect();
        paths.sort_by(|a, b| super::super::compare_text(a, b));
        let mut preparer = FilePreparer::default();
        let (mut chunks, mut files) = (Vec::new(), Vec::new());
        for (index, path) in paths.iter().enumerate() {
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            let file = chunk_text(path, &text);
            // Numbers out of order and across several blocks.
            let number = (index as u32 * 7919) % 5000;
            files.push((number, preparer.prepare_file(&file)));
            chunks.extend(file);
        }
        assert!(chunks.len() > 500 && files.len() > 40);
        (chunks, files)
    }

    fn stored(
        chunks: &[Chunk],
        files: &[(u32, PreparedFile)],
    ) -> (PreparedCorpus, Arc<MemoryLists>) {
        let mut lists = MemoryLists::default();
        for (number, record) in files {
            lists.put(*number, record);
        }
        let lists = Arc::new(lists);
        let index = StoredIndex::new(
            Arc::clone(&lists) as Arc<dyn Lists>,
            files
                .iter()
                .map(|(number, record)| (*number, Arc::new(record.meta().unwrap()))),
        )
        .unwrap();
        (
            PreparedCorpus::assembled(chunks.into(), Ranker::Stored(Arc::new(index))),
            lists,
        )
    }

    fn assert_ranks_alike(held: &PreparedCorpus, read: &PreparedCorpus) {
        for question in QUESTIONS {
            for intent in [
                RankingIntent::General,
                RankingIntent::Explanation,
                RankingIntent::Implementation,
            ] {
                let expected = held.rank_with_intent(question, |_| true, intent);
                assert_eq!(
                    read.rank_with_intent(question, |_| true, intent),
                    expected,
                    "{question:?} {intent:?}"
                );
                // A filter leaves the counts of the whole corpus in place.
                let filter = |chunk: &Chunk| !chunk.path.ends_with("search.rs");
                assert_eq!(
                    read.rank_with_intent(question, filter, intent),
                    held.rank_with_intent(question, filter, intent),
                    "filtered {question:?} {intent:?}"
                );
            }
        }
    }

    #[test]
    fn ranking_from_word_lists_equals_ranking_from_tables_to_the_last_bit() {
        let (chunks, files) = corpus();
        let held =
            PreparedCorpus::from_files(&chunks, files.iter().map(|(_, record)| record)).unwrap();
        let (read, lists) = stored(&chunks, &files);
        assert!(
            QUESTIONS
                .iter()
                .any(|question| !held.rank(question, |_| true).is_empty())
        );
        assert_ranks_alike(&held, &read);
        assert!(!lists.failed.load(Ordering::Relaxed));
    }

    #[test]
    fn lists_edited_file_by_file_rank_like_lists_built_at_once() {
        let (chunks, files) = corpus();
        // Take every third file out again, then put half of those back.
        let mut lists = MemoryLists::default();
        for (number, record) in &files {
            lists.put(*number, record);
        }
        let mut kept = Vec::new();
        for (index, (number, record)) in files.iter().enumerate() {
            if index % 3 == 0 {
                lists.take(*number, record);
                if index % 2 == 0 {
                    lists.put(*number, record);
                    kept.push(index);
                }
            } else {
                kept.push(index);
            }
        }
        let files: Vec<(u32, PreparedFile)> =
            kept.iter().map(|&index| files[index].clone()).collect();
        let chunks: Vec<Chunk> = chunks
            .into_iter()
            .filter(|chunk| files.iter().any(|(_, record)| record.path == chunk.path))
            .collect();
        let held =
            PreparedCorpus::from_files(&chunks, files.iter().map(|(_, record)| record)).unwrap();
        let lists = Arc::new(lists);
        let index = StoredIndex::new(
            Arc::clone(&lists) as Arc<dyn Lists>,
            files
                .iter()
                .map(|(number, record)| (*number, Arc::new(record.meta().unwrap()))),
        )
        .unwrap();
        let read = PreparedCorpus::assembled(chunks.into(), Ranker::Stored(Arc::new(index)));
        assert_ranks_alike(&held, &read);
        assert!(!lists.failed.load(Ordering::Relaxed));
    }

    #[test]
    fn lists_that_do_not_fit_the_files_rank_nothing_and_are_noted() {
        let (chunks, files) = corpus();
        let (_, lists) = stored(&chunks, &files);
        // The index knows one file fewer than the lists name.
        let missing = "src/search_cache.rs";
        let index = StoredIndex::new(
            Arc::clone(&lists) as Arc<dyn Lists>,
            files
                .iter()
                .filter(|(_, record)| record.path != missing)
                .map(|(number, record)| (*number, Arc::new(record.meta().unwrap()))),
        )
        .unwrap();
        let fewer: Vec<Chunk> = chunks
            .iter()
            .filter(|chunk| chunk.path != missing)
            .cloned()
            .collect();
        assert!(fewer.len() < chunks.len());
        let read = PreparedCorpus::assembled(fewer.into(), Ranker::Stored(Arc::new(index)));
        assert!(read.rank("the workspace cache", |_| true).is_empty());
        assert!(lists.failed.load(Ordering::Relaxed));
    }

    #[test]
    fn numbers_survive_packing() {
        for value in [0u64, 1, 127, 128, 300, u32::MAX.into(), u64::MAX] {
            let mut bytes = Vec::new();
            put(&mut bytes, value);
            let mut rest = bytes.as_slice();
            assert_eq!(take(&mut rest), Some(value));
            assert!(rest.is_empty());
        }
        assert_eq!(take(&mut [0x80u8].as_slice()), None);
        assert_eq!(take(&mut [].as_slice()), None);
    }

    #[test]
    fn a_block_takes_edits_in_file_order_and_rejects_damage() {
        let read = |block: &[u8]| -> Vec<(u32, Vec<u8>)> {
            groups(block)
                .map(|group| group.map(|(file, payload)| (file, payload.to_vec())))
                .collect::<Option<_>>()
                .expect("well formed")
        };
        let first = edit_block(
            &[],
            &[(3, Some(b"three".as_slice())), (900, Some(b"".as_slice()))],
        )
        .unwrap();
        assert_eq!(read(&first), [(3, b"three".to_vec()), (900, Vec::new())]);
        let second = edit_block(
            &first,
            &[
                (1, Some(b"one".as_slice())),
                (3, None),
                (4, Some(b"four".as_slice())),
                (900, Some(b"new".as_slice())),
                (901, None),
                (5000, Some(b"last".as_slice())),
            ],
        )
        .unwrap();
        assert_eq!(
            read(&second),
            [
                (1, b"one".to_vec()),
                (4, b"four".to_vec()),
                (900, b"new".to_vec()),
                (5000, b"last".to_vec())
            ]
        );
        assert!(
            edit_block(&second, &[(1, None), (4, None), (900, None), (5000, None)])
                .unwrap()
                .is_empty()
        );
        // Cut short, or out of order: noticed, not read as something else.
        assert!(edit_block(&second[..second.len() - 1], &[]).is_err());
        let mut disordered = first.clone();
        disordered.extend_from_slice(&first);
        assert!(groups(&disordered).any(|group| group.is_none()));
    }
}
