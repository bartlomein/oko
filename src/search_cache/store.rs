//! The saved index of one searched folder, as one SQLite file.
//!
//! SQLite is only the container: each row holds a record its caller built.
//! It gives what one serialized blob could not. A changed file rewrites one
//! row, not the whole index. Several processes can read while one writes.
//! A reader sees one fixed version of every table until it is done.
//!
//! Records hold words as numbers. The numbers of one process mean nothing in
//! another, so the file keeps its own word table and records use its numbers.
//!
//! Word lists are kept apart too: for a word, the files and chunks it occurs
//! in, cut into blocks by file number (see `search::postings`). A changed
//! file rewrites the blocks its words are in. Every change of files makes a
//! new generation, and a block is never changed in place: the old version
//! stays, marked with the generation that replaced it. A snapshot in memory
//! made at one generation thus reads the lists as they were then, without
//! holding a transaction open, until the old versions are dropped.
//!
//! A file's text is kept apart from its row, under the digest of its
//! content. A snapshot in memory reads text when it is looked at, which may
//! be after the file changed and its row was replaced: the text of content
//! no row names any more therefore stays for a while before it is dropped.
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::path::Path;

/// How long a writer waits for another process's write to finish.
const BUSY_WAIT_MS: u32 = 5_000;
/// SQLite reads through a mapping of the file up to this size, which spares
/// a copy of every page it touches.
const MAPPED_BYTES: u64 = 1 << 30;
/// How long the text of content no row names is kept: longer than any one
/// search, which may still be reading the snapshot it started with.
const UNUSED_TEXT_SECONDS: i64 = 15 * 60;

pub(super) struct Store {
    connection: Connection,
}

/// One file's row. `record` is the caller's serialized record; `digest`
/// identifies the file content it was built from.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct StoredFile {
    pub path: String,
    pub digest: String,
    /// The caller's note of which word lists the file is in. Empty from
    /// `load`, which does not read it: it is only needed again to take the
    /// file out of those lists.
    pub record: Vec<u8>,
    /// What the caller keeps in memory of the record.
    pub kept: Vec<u8>,
    /// Two more records of the caller's. The summary is read with the row.
    /// The facts are kept apart, under the path and the content digest, and
    /// read one file at a time (`facts`); empty from `load`.
    pub summary: Vec<u8>,
    pub facts: Vec<u8>,
    /// The file's part of each word list it is in: (word, kind, where its
    /// payload lies in `posting_bytes`), each (word, kind) once. Only when
    /// saving.
    pub postings: Vec<(u32, u8, std::ops::Range<u32>)>,
    pub posting_bytes: Vec<u8>,
    /// The file's number, which its word lists name it by. From `load`.
    pub id: u32,
    /// The file's text. `None` when saving: the text is not at hand, and
    /// the row is saved only if the text of the same content already is.
    /// Always `None` from `load`, which reads no text.
    pub text: Option<StoredText>,
    /// The file's stamp when its content was captured, as the caller packed
    /// it; `None` when the stamp may not be trusted later. Saved with the
    /// row, and through `replace`'s `stamps`.
    pub stamp: Option<Vec<u8>>,
}

/// A file's text as the caller packed it, with the caller's checksum of it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct StoredText {
    pub packed: Vec<u8>,
    pub sum: [u8; 32],
}

/// What is saved for one path, without its record or text.
pub(super) struct SavedFile {
    pub digest: String,
    pub stamp: Option<Vec<u8>>,
}

/// Every file's row, read as of one moment.
pub(super) struct Saved {
    pub moment: Moment,
    pub files: Vec<StoredFile>,
    /// The largest word number in use, or zero.
    pub words: u32,
}

/// One state of one saved index: which index (a random number it was made
/// with), and its generation, which every change of its files raises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Moment {
    pub index: u64,
    pub generation: u64,
}

/// What `replace` did.
pub(super) struct Replaced {
    /// The state after it.
    pub moment: Moment,
    /// The number of each file saved, by path.
    pub ids: std::collections::HashMap<String, u32>,
    /// Files given without text whose content's text is not saved: they
    /// were not saved.
    pub unsaved: Vec<String>,
    /// The index was empty before: the whole of it was written just now,
    /// and `settle` is still to be called.
    pub first: bool,
}

/// Gives the (word, kind) lists that a caller's saved record is in.
pub(super) type ListsOf<'a> = dyn Fn(&[u8]) -> Result<Vec<(u32, u8)>> + 'a;

/// The saved index is not in the state the caller's records were read at:
/// another process changed it. The caller reads it again and starts over.
#[derive(Debug)]
pub(super) struct Moved;
impl std::fmt::Display for Moved {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("The saved index changed while it was being updated")
    }
}
impl std::error::Error for Moved {}

impl Store {
    /// The saved index at `path`, or `None` when there is none. An error
    /// when the file is there and cannot be used: another format, another
    /// folder, or damage.
    pub fn open(path: &Path, format: u32, root: &Path) -> Result<Option<Self>> {
        if !path.is_file() {
            return Ok(None);
        }
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let store = Self::configured(connection)?;
        // A file another process has only just made holds no tables yet:
        // there is no index to read, and nothing wrong with the file.
        let made: i64 = store.connection.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'meta'",
            [],
            |row| row.get(0),
        )?;
        if made == 0 {
            return Ok(None);
        }
        if !store.matches(format, root)? {
            bail!("Saved index is for another format or folder");
        }
        Ok(Some(store))
    }

    /// The saved index at `path`, made if missing. A file of another format
    /// or folder, or one that is not a database, is replaced by an empty
    /// one. Several processes may do this at once: the one that comes
    /// second waits and finds the first one's tables.
    pub fn create(path: &Path, format: u32, root: &Path) -> Result<Self> {
        let root_text = root.to_str().context("Folder path is not Unicode")?;
        let directory = path.parent().context("Saved index has no folder")?;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // Source-derived data: readable by its owner only. SQLite gives its
        // side files the main file's permissions.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            builder.mode(0o700);
            options.mode(0o600);
        }
        builder.create(directory)?;
        for _ in 0..2 {
            match options.open(path) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            match Self::with_tables(path, format, root, root_text) {
                Ok(Some(store)) => return Ok(store),
                // Another format or folder.
                Ok(None) => remove(path),
                Err(error) if not_a_database(&error) => remove(path),
                // Busy, or out of room: the file may be another process's
                // good index, so it stays.
                Err(error) => return Err(error),
            }
        }
        bail!("Saved index is for another format or folder")
    }

    /// Open the file at `path`, give it this format's tables if it has none,
    /// and say whether it is this folder's index in this format.
    fn with_tables(path: &Path, format: u32, root: &Path, root_text: &str) -> Result<Option<Self>> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let mut store = Self::configured(connection)?;
        let transaction = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS words(id INTEGER PRIMARY KEY, word TEXT NOT NULL UNIQUE);
             CREATE TABLE IF NOT EXISTS files(
                 id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, digest TEXT NOT NULL,
                 sum BLOB NOT NULL, record BLOB NOT NULL, kept BLOB NOT NULL,
                 summary BLOB NOT NULL, stamp BLOB);
             CREATE TABLE IF NOT EXISTS facts(
                 path TEXT NOT NULL, digest TEXT NOT NULL, sum BLOB NOT NULL,
                 data BLOB NOT NULL, unused INTEGER, PRIMARY KEY (path, digest)) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS facts_unused ON facts(unused) WHERE unused IS NOT NULL;
             CREATE INDEX IF NOT EXISTS files_digest ON files(digest);
             CREATE TABLE IF NOT EXISTS postings(
                 word INTEGER NOT NULL, kind INTEGER NOT NULL, block INTEGER NOT NULL,
                 born INTEGER NOT NULL, until INTEGER, dead INTEGER, data BLOB NOT NULL,
                 PRIMARY KEY (word, kind, block, born)) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS postings_dead ON postings(dead) WHERE dead IS NOT NULL;
             CREATE TABLE IF NOT EXISTS texts(
                 digest TEXT PRIMARY KEY, sum BLOB NOT NULL, text BLOB NOT NULL,
                 unused INTEGER);
             CREATE INDEX IF NOT EXISTS texts_unused ON texts(unused) WHERE unused IS NOT NULL;",
        )?;
        // Which index this is: a snapshot made from one that was since
        // deleted and built again must not read the new one's word lists.
        let index: u64 = {
            use std::hash::{BuildHasher, Hasher};
            let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
            hasher.write_u128(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| since.as_nanos()),
            );
            hasher.write_u32(std::process::id());
            hasher.finish()
        };
        transaction.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES ('format', ?1), ('root', ?2),
                 ('index', ?3), ('generation', '0'), ('oldest', '0')",
            (format.to_string(), root_text, index.to_string()),
        )?;
        transaction.commit()?;
        Ok(store.matches(format, root)?.then_some(store))
    }

    fn configured(connection: Connection) -> Result<Self> {
        connection.busy_timeout(std::time::Duration::from_millis(BUSY_WAIT_MS.into()))?;
        // Write-ahead logging lets readers go on while a writer commits. A
        // lost last commit after a power cut only costs a rebuild of a cache.
        // The mode stays with the file, and setting it needs the file to
        // itself: only the first to open a new file does it, and waits its
        // turn if others are opening it too.
        let mode = |connection: &Connection| -> rusqlite::Result<String> {
            connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))
        };
        let started = std::time::Instant::now();
        while !mode(&connection)?.eq_ignore_ascii_case("wal") {
            let set: rusqlite::Result<String> =
                connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0));
            match set {
                Ok(_) => {}
                Err(error) if started.elapsed().as_millis() < u128::from(BUSY_WAIT_MS) => {
                    let _ = error;
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(error) => return Err(error.into()),
            }
        }
        connection.execute_batch(&format!(
            "PRAGMA synchronous = NORMAL; PRAGMA mmap_size = {MAPPED_BYTES};"
        ))?;
        Ok(Self { connection })
    }

    fn matches(&self, format: u32, root: &Path) -> Result<bool> {
        let value = |key: &str| -> Result<String> {
            Ok(self.connection.query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [key],
                |row| row.get(0),
            )?)
        };
        Ok(
            value("format")? == format.to_string()
                && Some(value("root")?.as_str()) == root.to_str(),
        )
    }

    /// Every file's row without its record or text, as of one moment. An
    /// error names a row that does not match its checksum.
    pub fn load(&mut self) -> Result<Saved> {
        let transaction = self.connection.transaction()?;
        let moment = moment(&transaction)?;
        let files = {
            let mut statement =
                transaction.prepare("SELECT id, path, digest, sum, kept, summary FROM files")?;
            let mut rows = statement.query([])?;
            let mut files = Vec::new();
            while let Some(row) = rows.next()? {
                let file = StoredFile {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    digest: row.get(2)?,
                    record: Vec::new(),
                    kept: row.get(4)?,
                    summary: row.get(5)?,
                    facts: Vec::new(),
                    postings: Vec::new(),
                    posting_bytes: Vec::new(),
                    text: None,
                    stamp: None,
                };
                if row.get_ref(3)?.as_blob()? != checksum(&file).as_slice() {
                    bail!("Saved index record for {} is damaged", file.path);
                }
                files.push(file);
            }
            files
        };
        let words = transaction.query_row("SELECT coalesce(max(id), 0) FROM words", [], |row| {
            row.get(0)
        })?;
        transaction.commit()?;
        Ok(Saved {
            moment,
            files,
            words,
        })
    }

    /// The state the saved index is in now.
    pub fn moment(&self) -> Result<Moment> {
        moment(&self.connection)
    }

    /// For each (word, kind), the blocks of its list in file order, joined,
    /// as they were at `at`. An error when this is another index, or old
    /// versions of that generation's blocks have been dropped.
    pub fn lists(&mut self, at: Moment, wanted: &[(u32, u8)]) -> Result<Vec<Vec<u8>>> {
        let transaction = self.connection.transaction()?;
        let now = moment(&transaction)?;
        let oldest: u64 = number(&transaction, "oldest")?;
        if now.index != at.index || at.generation > now.generation || at.generation < oldest {
            bail!("The saved index no longer holds this generation's word lists");
        }
        let lists = {
            let mut statement = transaction.prepare(
                "SELECT data FROM postings WHERE word = ?1 AND kind = ?2 AND born <= ?3
                 AND (until IS NULL OR until > ?3) ORDER BY block",
            )?;
            wanted
                .iter()
                .map(|&(word, kind)| {
                    let mut list = Vec::new();
                    let mut rows = statement.query((word, kind, at.generation as i64))?;
                    while let Some(row) = rows.next()? {
                        list.extend_from_slice(row.get_ref(0)?.as_blob()?);
                    }
                    Ok(list)
                })
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        transaction.commit()?;
        Ok(lists)
    }

    /// The number of each word, where it has one. Numbers never change.
    pub fn known_words(&self, words: &[&str]) -> Result<Vec<Option<u32>>> {
        use rusqlite::OptionalExtension;
        let mut statement = self
            .connection
            .prepare_cached("SELECT id FROM words WHERE word = ?1")?;
        words
            .iter()
            .map(|word| Ok(statement.query_row([word], |row| row.get(0)).optional()?))
            .collect()
    }

    /// The word of each number; empty where there is none.
    pub fn words(&self, numbers: &[u32]) -> Result<Vec<String>> {
        use rusqlite::OptionalExtension;
        // Many numbers: one pass over the table costs less than a lookup each.
        if numbers.len() > 4096 {
            let wanted: std::collections::HashMap<u32, usize> =
                numbers.iter().copied().zip(0..).collect();
            let mut words = vec![String::new(); numbers.len()];
            let mut statement = self.connection.prepare("SELECT id, word FROM words")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                if let Some(&at) = wanted.get(&row.get::<_, u32>(0)?) {
                    words[at] = row.get(1)?;
                }
            }
            // The same number twice: both places get the word.
            for (at, number) in numbers.iter().enumerate() {
                if words[at].is_empty() {
                    words[at] = words[wanted[number]].clone();
                }
            }
            return Ok(words);
        }
        let mut statement = self
            .connection
            .prepare_cached("SELECT word FROM words WHERE id = ?1")?;
        numbers
            .iter()
            .map(|number| {
                Ok(statement
                    .query_row([number], |row| row.get(0))
                    .optional()?
                    .unwrap_or_default())
            })
            .collect()
    }

    /// The content digest and stamp of every saved file, by path.
    pub fn saved_files(&self) -> Result<std::collections::HashMap<String, SavedFile>> {
        let mut statement = self
            .connection
            .prepare("SELECT path, digest, stamp FROM files")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get(0)?,
                SavedFile {
                    digest: row.get(1)?,
                    stamp: row.get(2)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The file's number for each word, in order, giving new words the next
    /// free numbers. Safe when another process adds the same words.
    pub fn word_numbers(&mut self, words: &[&str]) -> Result<Vec<u32>> {
        // In the order of the words themselves, which is the order of the
        // table's index: a first build then fills it front to back.
        let mut order: Vec<usize> = (0..words.len()).collect();
        order.sort_unstable_by_key(|&at| words[at]);
        let mut numbers = vec![0u32; words.len()];
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            // The update changes nothing; it makes a known word return its row.
            let mut statement = transaction.prepare(
                "INSERT INTO words(word) VALUES (?1)
                 ON CONFLICT(word) DO UPDATE SET word = excluded.word RETURNING id",
            )?;
            for at in order {
                numbers[at] = statement.query_row([words[at]], |row| row.get(0))?;
            }
        }
        transaction.commit()?;
        Ok(numbers)
    }

    /// The facts saved for `path` with the content `digest`, checked against
    /// their checksum. An error when there are none or they are damaged.
    pub fn facts(&self, path: &str, digest: &str) -> Result<Vec<u8>> {
        use rusqlite::OptionalExtension;
        let row: Option<(Vec<u8>, Vec<u8>)> = self
            .connection
            .query_row(
                "SELECT sum, data FROM facts WHERE path = ?1 AND digest = ?2",
                [path, digest],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (sum, data) = row.context("The saved index has no facts for this file")?;
        if sum != Sha256::digest(&data).as_slice() {
            bail!("Saved facts for {path} are damaged");
        }
        Ok(data)
    }

    /// Size after a checkpoint. SQLite counts new pages in the side file
    /// and counts each page it replaces only once.
    pub fn size_bytes(&self) -> Result<u64> {
        Ok(self.connection.query_row(
            "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
            [],
            |row| row.get(0),
        )?)
    }

    /// Fold what has been written so far into the main file and empty the
    /// side file, during a first build, which otherwise leaves all of it
    /// there until the end. Left for later if another process is reading.
    pub fn fold(&self) {
        let _ = self
            .connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    /// Fold what a first build wrote into the main file, and close. Reads
    /// and writes by others go on meanwhile; if this is cut short, whoever
    /// closes the index last does it instead.
    pub fn settle(self) {
        let _ = self
            .connection
            .execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    }

    /// The text saved for the content `digest`, or `None` when there is none.
    pub fn text(&self, digest: &str) -> Result<Option<StoredText>> {
        use rusqlite::OptionalExtension;
        let row: Option<(Vec<u8>, Vec<u8>)> = self
            .connection
            .query_row(
                "SELECT sum, text FROM texts WHERE digest = ?1",
                [digest],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(sum, packed)| {
            Ok(StoredText {
                packed,
                sum: sum
                    .try_into()
                    .ok()
                    .context("Saved text has a damaged checksum")?,
            })
        })
        .transpose()
    }

    /// Drop the rows of `removed` paths and save `files`, each replacing its
    /// path's row, all at once: a reader sees every change or none. Their
    /// word lists change with them, as a new generation. `files` is asked
    /// for one row at a time, so that not all of them need be in memory.
    ///
    /// `expected` is the state the caller's view of the index was read at,
    /// or `None` for a caller that found no index: `Moved` when the index is
    /// in another state. `lists_of` gives the (word, kind) lists a saved
    /// record is in, to take it out of them.
    ///
    /// A file given without text is saved only when the text of the same
    /// content is already there. `stamps` then sets the stamp of rows by
    /// (path, digest), where a row for that content exists. Text and old
    /// versions of word lists that nothing names any more are kept for a
    /// while, then dropped.
    pub fn replace(
        &mut self,
        expected: Option<Moment>,
        removed: &[&str],
        files: &mut dyn Iterator<Item = Result<StoredFile>>,
        stamps: &[(&str, &str, Option<&[u8]>)],
        lists_of: &ListsOf<'_>,
    ) -> Result<Replaced> {
        use rusqlite::OptionalExtension;
        use std::collections::HashMap;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs() as i64);
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before = moment(&transaction)?;
        match expected {
            Some(expected) if expected != before => return Err(Moved.into()),
            None if before.generation != 0 => return Err(Moved.into()),
            _ => {}
        }
        let generation = before.generation + 1;
        let mut replaced = Replaced {
            moment: before,
            ids: HashMap::new(),
            unsaved: Vec::new(),
            first: before.generation == 0,
        };
        // What each block of each list loses and gains, by file number:
        // (word, kind, block, file, payload in `payloads`, or none to lose).
        type Edit = (u32, u8, u32, u32, Option<std::ops::Range<usize>>);
        let mut edits: Vec<Edit> = Vec::new();
        let mut payloads: Vec<u8> = Vec::new();
        let mut changed = false;
        {
            let mut row_of =
                transaction.prepare("SELECT id, digest, record FROM files WHERE path = ?1")?;
            let mut delete = transaction.prepare("DELETE FROM files WHERE path = ?1")?;
            let mut put_text = transaction.prepare(
                "INSERT INTO texts(digest, sum, text, unused) VALUES (?1, ?2, ?3, NULL)
                 ON CONFLICT(digest) DO UPDATE SET sum = excluded.sum, text = excluded.text,
                     unused = NULL",
            )?;
            let mut keep_text =
                transaction.prepare("UPDATE texts SET unused = NULL WHERE digest = ?1")?;
            let mut put = transaction.prepare(
                "INSERT INTO files(path, digest, sum, record, kept, summary, stamp)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(path) DO UPDATE SET digest = excluded.digest, sum = excluded.sum,
                     record = excluded.record, kept = excluded.kept,
                     summary = excluded.summary, stamp = excluded.stamp
                 RETURNING id",
            )?;
            let mut put_facts = transaction.prepare(
                "INSERT INTO facts(path, digest, sum, data, unused) VALUES (?1, ?2, ?3, ?4, NULL)
                 ON CONFLICT(path, digest) DO UPDATE SET sum = excluded.sum,
                     data = excluded.data, unused = NULL",
            )?;
            // Facts of a path's other contents, and of a path that is gone:
            // a search that began before may still read them for a while.
            let mut retire_facts = transaction.prepare(
                "UPDATE facts SET unused = ?3 WHERE path = ?1 AND digest != ?2 AND unused IS NULL",
            )?;
            // Contents whose row goes away or changes: their text may be unused now.
            let mut old_contents: Vec<String> = Vec::new();
            let leave = |edits: &mut Vec<Edit>, id: u32, record: &[u8]| -> Result<()> {
                for (word, kind) in lists_of(record)? {
                    edits.push((word, kind, id / crate::search::BLOCK_FILES, id, None));
                }
                Ok(())
            };
            for path in removed {
                let old: Option<(u32, String, Vec<u8>)> = row_of
                    .query_row([path], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                    .optional()?;
                if let Some((id, digest, record)) = old {
                    leave(&mut edits, id, &record)?;
                    old_contents.push(digest);
                    delete.execute([path])?;
                    retire_facts.execute((path, "", now))?;
                    changed = true;
                }
            }
            for file in files {
                let file = file?;
                let sum = checksum(&file);
                // A new index has no row to look for.
                let old: Option<(u32, String, Vec<u8>)> = if before.generation == 0 {
                    None
                } else {
                    row_of
                        .query_row([&file.path], |row| {
                            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                        })
                        .optional()?
                };
                match &file.text {
                    Some(text) => {
                        put_text.execute((&file.digest, text.sum.as_slice(), &text.packed))?;
                    }
                    // The text of this content must be saved already.
                    None if keep_text.execute([&file.digest])? == 0 => {
                        replaced.unsaved.push(file.path);
                        continue;
                    }
                    None => {}
                }
                // Without new text a row for the same content keeps its stamp.
                let stamp = match (&file.text, &old) {
                    (None, Some((_, old, _))) if *old == file.digest => transaction.query_row(
                        "SELECT stamp FROM files WHERE path = ?1",
                        [&file.path],
                        |row| row.get::<_, Option<Vec<u8>>>(0),
                    )?,
                    _ => file.stamp,
                };
                if let Some((id, _, record)) = &old {
                    leave(&mut edits, *id, record)?;
                }
                let id: u32 = put.query_row(
                    (
                        &file.path,
                        &file.digest,
                        sum.as_slice(),
                        &file.record,
                        &file.kept,
                        &file.summary,
                        stamp,
                    ),
                    |row| row.get(0),
                )?;
                put_facts.execute((
                    &file.path,
                    &file.digest,
                    Sha256::digest(&file.facts).as_slice(),
                    &file.facts,
                ))?;
                retire_facts.execute((&file.path, &file.digest, now))?;
                let base = payloads.len();
                payloads.extend_from_slice(&file.posting_bytes);
                for (word, kind, range) in &file.postings {
                    edits.push((
                        *word,
                        *kind,
                        id / crate::search::BLOCK_FILES,
                        id,
                        Some(base + range.start as usize..base + range.end as usize),
                    ));
                }
                old_contents.extend(old.map(|old| old.1).filter(|old| *old != file.digest));
                replaced.ids.insert(file.path, id);
                changed = true;
            }
            let mut put_stamp = transaction
                .prepare("UPDATE files SET stamp = ?3 WHERE path = ?1 AND digest = ?2")?;
            for stamp in stamps {
                put_stamp.execute(*stamp)?;
            }
            let mut unused = transaction.prepare(
                "UPDATE texts SET unused = ?2 WHERE digest = ?1 AND unused IS NULL
                 AND NOT EXISTS (SELECT 1 FROM files WHERE files.digest = ?1)",
            )?;
            for digest in &old_contents {
                unused.execute((digest, now))?;
            }
            // A clock set back must not keep unused text for ever.
            transaction.execute(
                "DELETE FROM texts WHERE unused IS NOT NULL AND (unused < ?1 OR unused > ?2)
                 AND NOT EXISTS (SELECT 1 FROM files WHERE files.digest = texts.digest)",
                (now - UNUSED_TEXT_SECONDS, now),
            )?;
            transaction.execute(
                "DELETE FROM facts WHERE unused IS NOT NULL AND (unused < ?1 OR unused > ?2)",
                (now - UNUSED_TEXT_SECONDS, now),
            )?;
        }
        if changed {
            let mut current = transaction.prepare(
                "SELECT born, data FROM postings WHERE word = ?1 AND kind = ?2 AND block = ?3
                 AND until IS NULL",
            )?;
            let mut retire = transaction.prepare(
                "UPDATE postings SET until = ?5, dead = ?6
                 WHERE word = ?1 AND kind = ?2 AND block = ?3 AND born = ?4",
            )?;
            let mut insert = transaction.prepare(
                "INSERT INTO postings(word, kind, block, born, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            // By block, then file; what a file loses before what it gains,
            // so that the gain is what stands.
            edits.sort_unstable_by(|a, b| {
                (a.0, a.1, a.2, a.3, a.4.is_some()).cmp(&(b.0, b.1, b.2, b.3, b.4.is_some()))
            });
            let mut block_edits: Vec<(u32, Option<&[u8]>)> = Vec::new();
            for block in edits.chunk_by(|a, b| (a.0, a.1, a.2) == (b.0, b.1, b.2)) {
                let (word, kind, number) = (block[0].0, block[0].1, block[0].2);
                block_edits.clear();
                for (index, edit) in block.iter().enumerate() {
                    if block.get(index + 1).is_some_and(|next| next.3 == edit.3) {
                        continue;
                    }
                    block_edits.push((edit.3, edit.4.clone().map(|range| &payloads[range])));
                }
                // A new index has no block to look for.
                let old: Option<(i64, Vec<u8>)> = if before.generation == 0 {
                    None
                } else {
                    current
                        .query_row((word, kind, number), |row| Ok((row.get(0)?, row.get(1)?)))
                        .optional()?
                };
                let data = crate::search::edit_block(
                    old.as_ref().map_or(&[], |(_, data)| data.as_slice()),
                    &block_edits,
                )?;
                if let Some((born, old)) = &old {
                    if *old == data {
                        continue;
                    }
                    retire.execute((word, kind, number, born, generation as i64, now))?;
                }
                if !data.is_empty() {
                    insert.execute((word, kind, number, generation as i64, &data))?;
                }
            }
            drop((current, retire, insert));
            // Old versions nothing has needed for a while go; generations
            // from before the newest of them can no longer be read.
            let gone: Option<i64> = transaction.query_row(
                "SELECT max(until) FROM postings
                 WHERE dead IS NOT NULL AND (dead < ?1 OR dead > ?2)",
                (now - UNUSED_TEXT_SECONDS, now),
                |row| row.get(0),
            )?;
            if let Some(gone) = gone {
                transaction.execute(
                    "DELETE FROM postings WHERE dead IS NOT NULL AND (dead < ?1 OR dead > ?2)",
                    (now - UNUSED_TEXT_SECONDS, now),
                )?;
                let oldest: u64 = number(&transaction, "oldest")?;
                set_number(&transaction, "oldest", oldest.max(gone as u64))?;
            }
            set_number(&transaction, "generation", generation)?;
            replaced.moment.generation = generation;
        }
        if replaced.first {
            // A first build writes the whole index. Folding that into the
            // main file is left to `settle`, which need not hold anyone up.
            transaction.execute_batch("PRAGMA wal_autocheckpoint = 0;")?;
        }
        transaction.commit()?;
        Ok(replaced)
    }
}

/// A number kept in the `meta` table.
fn number(connection: &Connection, key: &str) -> Result<u64> {
    let value: String =
        connection.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })?;
    value.parse().context("Saved index holds a damaged number")
}
fn set_number(connection: &Connection, key: &str, value: u64) -> Result<()> {
    connection.execute(
        "UPDATE meta SET value = ?2 WHERE key = ?1",
        (key, value.to_string()),
    )?;
    Ok(())
}
fn moment(connection: &Connection) -> Result<Moment> {
    Ok(Moment {
        index: number(connection, "index")?,
        generation: number(connection, "generation")?,
    })
}

/// One checksum over the two records of a row that `load` reads, each
/// with its length so that bytes cannot move from one to the next
/// unnoticed. The full record is checked by whoever reads it back.
fn checksum(file: &StoredFile) -> [u8; 32] {
    let mut sum = Sha256::new();
    for part in [&file.kept, &file.summary] {
        sum.update((part.len() as u64).to_le_bytes());
        sum.update(part);
    }
    sum.finalize().into()
}

/// Another process holds the saved index just now: nothing is wrong with it.
pub(super) fn is_busy(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(failure, _))
            if matches!(
                failure.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

/// The file is not a database at all, or SQLite found it damaged.
fn not_a_database(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(failure, _))
            if matches!(
                failure.code,
                rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt
            )
    )
}

/// Delete a saved index and SQLite's side files.
pub(super) fn remove(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-wal", "-shm"] {
        let mut side = path.as_os_str().to_owned();
        side.push(suffix);
        let _ = std::fs::remove_file(side);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row to save. Its record is its words, four bytes each; every word
    /// lists the file under kind 0, with the record's length as payload.
    fn file(path: &str, digest: &str, words: &[u32]) -> StoredFile {
        let record: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        StoredFile {
            id: 0,
            path: path.into(),
            digest: digest.into(),
            kept: format!("kept of {path} {digest}").into_bytes(),
            summary: format!("summary of {path} {digest}").into_bytes(),
            facts: format!("facts of {path} {digest}").into_bytes(),
            postings: words.iter().map(|word| (*word, 0, 0..1)).collect(),
            posting_bytes: vec![record.len() as u8],
            text: Some(StoredText {
                packed: format!("text of {digest}").into_bytes(),
                sum: [digest.len() as u8; 32],
            }),
            stamp: Some(digest.as_bytes().to_vec()),
            record,
        }
    }
    fn postings_of(record: &[u8]) -> Result<Vec<(u32, u8)>> {
        Ok(record
            .chunks(4)
            .map(|word| (u32::from_le_bytes(word.try_into().unwrap()), 0))
            .collect())
    }
    fn put(store: &mut Store, removed: &[&str], files: &[StoredFile]) -> Replaced {
        let expected = store.moment().unwrap();
        let expected = (expected.generation > 0).then_some(expected);
        store
            .replace(
                expected,
                removed,
                &mut files.iter().cloned().map(Ok),
                &[],
                &postings_of,
            )
            .unwrap()
    }
    /// Rows as `load` returns them: by path, what `load` reads of them.
    fn loaded(store: &mut Store) -> Vec<(String, String, Vec<u8>)> {
        let mut files: Vec<_> = store
            .load()
            .unwrap()
            .files
            .into_iter()
            .map(|file| {
                assert!(file.record.is_empty() && file.text.is_none() && file.id > 0);
                (file.path, file.digest, file.kept)
            })
            .collect();
        files.sort();
        files
    }
    fn expected(files: &[StoredFile]) -> Vec<(String, String, Vec<u8>)> {
        let mut files: Vec<_> = files
            .iter()
            .map(|file| (file.path.clone(), file.digest.clone(), file.kept.clone()))
            .collect();
        files.sort();
        files
    }
    /// The paths a word's list names, with each file's payload.
    fn listed(store: &mut Store, at: Moment, word: u32) -> Vec<(String, Vec<u8>)> {
        let paths: std::collections::HashMap<u32, String> = store
            .connection
            .prepare("SELECT id, path FROM files")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let list = store.lists(at, &[(word, 0)]).unwrap().remove(0);
        crate::search::groups(&list)
            .map(|group| {
                let (file, payload) = group.expect("well formed");
                (
                    paths
                        .get(&file)
                        .cloned()
                        .unwrap_or_else(|| format!("#{file}")),
                    payload.to_vec(),
                )
            })
            .collect()
    }

    #[test]
    fn rows_and_words_survive_a_reopen() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("nested").join("index.db");
        let root = Path::new("/work/project");
        assert!(Store::open(&path, 3, root).unwrap().is_none());
        let mut store = Store::create(&path, 3, root).unwrap();
        let numbers = store.word_numbers(&["alpha", "beta", "alpha"]).unwrap();
        assert_eq!(numbers[0], numbers[2]);
        assert_ne!(numbers[0], numbers[1]);
        let files = vec![
            file("src/a.rs", "d1", &[1, 2]),
            file("src/b.rs", "d2", &[2]),
        ];
        let made = store.moment().unwrap();
        assert_eq!(made.generation, 0);
        let replaced = put(&mut store, &[], &files);
        assert_eq!(replaced.moment.generation, 1);
        assert_eq!(replaced.moment.index, made.index);
        assert_eq!(replaced.ids.len(), 2);
        assert!(replaced.unsaved.is_empty());
        drop(store);

        let mut reopened = Store::open(&path, 3, root).unwrap().expect("saved");
        assert_eq!(reopened.moment().unwrap(), replaced.moment);
        assert_eq!(reopened.load().unwrap().moment, replaced.moment);
        assert_eq!(loaded(&mut reopened), expected(&files));
        assert_eq!(reopened.text("d1").unwrap(), files[0].text);
        assert_eq!(reopened.text("d2").unwrap(), files[1].text);
        assert_eq!(reopened.text("no such content").unwrap(), None);
        assert_eq!(reopened.facts("src/a.rs", "d1").unwrap(), files[0].facts);
        assert!(reopened.facts("src/a.rs", "d2").is_err());
        reopened
            .connection
            .execute("UPDATE facts SET data = x'00' WHERE path = 'src/b.rs'", [])
            .unwrap();
        let damaged = reopened.facts("src/b.rs", "d2").err().unwrap().to_string();
        assert!(damaged.contains("damaged"), "{damaged}");
        // A known word keeps its number; a new one gets another.
        let again = reopened.word_numbers(&["beta", "gamma"]).unwrap();
        assert_eq!(again[0], numbers[1]);
        assert!(!numbers.contains(&again[1]));
        assert_eq!(
            reopened
                .known_words(&["alpha", "nowhere", "gamma"])
                .unwrap(),
            [Some(numbers[0]), None, Some(again[1])]
        );
        assert_eq!(
            reopened.words(&[again[1], 9999, numbers[0]]).unwrap(),
            ["gamma", "", "alpha"]
        );
    }

    #[test]
    fn a_first_build_is_folded_into_the_main_file_on_request() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("index.db");
        let root = Path::new("/work/project");
        let mut store = Store::create(&path, 1, root).unwrap();
        let side = folder.path().join("index.db-wal");
        let size = |path: &Path| std::fs::metadata(path).map_or(0, |file| file.len());
        // Batch after batch of a first build stays in the side file.
        let mut files = Vec::new();
        let mut last = 0;
        for batch in 0..4 {
            let added: Vec<StoredFile> = (0..8)
                .map(|index| {
                    file(
                        &format!("src/{batch}/{index}.rs"),
                        &format!("d{batch}{index}"),
                        &[1, batch + 2],
                    )
                })
                .collect();
            assert_eq!(put(&mut store, &[], &added).first, batch == 0);
            files.extend(added);
            assert!(size(&side) > last);
            last = size(&side);
        }
        let main = size(&path);
        // Folded in, the side file is empty and the main file holds it all.
        store.fold();
        assert_eq!(size(&side), 0);
        assert!(size(&path) > main);
        assert_eq!(loaded(&mut store), expected(&files));
        // The build goes on from there.
        put(&mut store, &[], &[file("src/later.rs", "later", &[1])]);
        assert!(size(&side) > 0);
        files.push(file("src/later.rs", "later", &[1]));
        assert_eq!(loaded(&mut store), expected(&files));
        let reopened = Store::open(&path, 1, root).unwrap().unwrap();
        drop(store);
        assert_eq!(reopened.saved_files().unwrap().len(), files.len());
    }

    #[test]
    fn replace_rewrites_one_row_and_drops_another() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("index.db");
        let root = Path::new("/work/project");
        let mut store = Store::create(&path, 1, root).unwrap();
        put(
            &mut store,
            &[],
            &[
                file("a", "1", &[1]),
                file("b", "b1", &[1, 2]),
                file("c", "c1", &[3]),
            ],
        );
        let edited = file("a", "2", &[1, 4]);
        put(
            &mut store,
            &["b", "never-there"],
            std::slice::from_ref(&edited),
        );
        assert_eq!(
            loaded(&mut store),
            expected(&[edited.clone(), file("c", "c1", &[3])])
        );
        assert_eq!(store.text("2").unwrap(), edited.text);
        // Without text: saved only when the text of that content is saved.
        let record_only = |path: &str, digest: &str, words: &[u32]| StoredFile {
            text: None,
            ..file(path, digest, words)
        };
        let now = store.moment().unwrap();
        let replaced = store
            .replace(
                Some(now),
                &[],
                &mut [
                    record_only("a", "2", &[5]),
                    record_only("c", "other content", &[6]),
                    record_only("copy", "c1", &[3]),
                    record_only("new", "unknown content", &[7]),
                ]
                .into_iter()
                .map(Ok),
                // A stamp follows its content: set for "a" as saved, not for
                // another content of "c" or a path without a row.
                &[
                    ("a", "2", Some(b"new stamp".as_slice())),
                    ("c", "other content", Some(b"wrong".as_slice())),
                    ("new", "unknown content", None),
                ],
                &postings_of,
            )
            .unwrap();
        assert_eq!(replaced.unsaved, ["c", "new"]);
        assert_eq!(replaced.moment.generation, now.generation + 1);
        let saved = store.saved_files().unwrap();
        assert_eq!(saved["a"].digest, "2");
        assert_eq!(saved["a"].stamp.as_deref(), Some(b"new stamp".as_slice()));
        assert_eq!(saved["c"].stamp.as_deref(), Some(b"c1".as_slice()));
        assert_eq!(saved["copy"].digest, "c1");
        assert!(!saved.contains_key("new"));
        // Stamps alone are no new generation.
        let stamped = store
            .replace(
                Some(replaced.moment),
                &[],
                &mut std::iter::empty(),
                &[("a", "2", None)],
                &postings_of,
            )
            .unwrap();
        assert_eq!(stamped.moment, replaced.moment);
        assert_eq!(store.saved_files().unwrap()["a"].stamp, None);
        assert_eq!(
            loaded(&mut store),
            expected(&[
                file("a", "2", &[5]),
                file("c", "c1", &[3]),
                file("copy", "c1", &[3]),
            ])
        );
        assert_eq!(store.text("2").unwrap(), edited.text);
        // The lists follow the rows: "a" moved from words 1 and 4 to 5.
        let at = store.moment().unwrap();
        assert!(listed(&mut store, at, 1).is_empty());
        assert!(listed(&mut store, at, 4).is_empty());
        assert_eq!(listed(&mut store, at, 5), [("a".to_owned(), vec![4])]);
        assert_eq!(
            listed(&mut store, at, 3),
            [("c".to_owned(), vec![4]), ("copy".to_owned(), vec![4])]
        );
        assert!(listed(&mut store, at, 6).is_empty());
    }

    #[test]
    fn word_lists_are_read_as_they_were_at_a_generation() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("index.db");
        let root = Path::new("/work/project");
        let mut store = Store::create(&path, 1, root).unwrap();
        let first = put(
            &mut store,
            &[],
            &[file("a", "a1", &[1, 2]), file("b", "b1", &[2, 3])],
        )
        .moment;
        let both = [("a".to_owned(), vec![8]), ("b".to_owned(), vec![8])];
        assert_eq!(listed(&mut store, first, 2), both);
        // "a" drops word 2, "b" goes, "c" comes with word 2.
        let second = put(
            &mut store,
            &["b"],
            &[file("a", "a2", &[1]), file("c", "c1", &[2])],
        )
        .moment;
        assert_eq!(listed(&mut store, second, 2), [("c".to_owned(), vec![4])]);
        assert_eq!(listed(&mut store, second, 1), [("a".to_owned(), vec![4])]);
        assert!(listed(&mut store, second, 3).is_empty());
        // A snapshot made before still reads what it was made from. ("b" has
        // no row now, so it shows by number.)
        let before: Vec<Vec<u8>> = listed(&mut store, first, 2)
            .into_iter()
            .map(|(_, payload)| payload)
            .collect();
        assert_eq!(before, [vec![8], vec![8]]);
        assert_eq!(listed(&mut store, first, 3).len(), 1);
        // A writer whose view is of another state is turned away.
        let stale = store.replace(
            Some(first),
            &[],
            &mut [file("d", "d1", &[9])].into_iter().map(Ok),
            &[],
            &postings_of,
        );
        assert!(stale.err().unwrap().is::<Moved>());
        let blind = store.replace(
            None,
            &[],
            &mut [file("d", "d1", &[9])].into_iter().map(Ok),
            &[],
            &postings_of,
        );
        assert!(blind.err().unwrap().is::<Moved>());
        assert_eq!(store.moment().unwrap(), second);
        // Another index, or a generation that is yet to come: refused.
        let other = Moment {
            index: second.index.wrapping_add(1),
            ..second
        };
        assert!(store.lists(other, &[(2, 0)]).is_err());
        let ahead = Moment {
            generation: second.generation + 1,
            ..second
        };
        assert!(store.lists(ahead, &[(2, 0)]).is_err());
        // Old versions go once nothing has needed them for a while; then
        // the generations before them cannot be read any more, and say so.
        store
            .connection
            .execute(
                "UPDATE postings SET dead = dead - 100000 WHERE dead IS NOT NULL",
                [],
            )
            .unwrap();
        let third = put(&mut store, &[], &[file("d", "d1", &[9])]).moment;
        assert!(store.lists(first, &[(2, 0)]).is_err());
        assert_eq!(listed(&mut store, second, 2), [("c".to_owned(), vec![4])]);
        assert_eq!(listed(&mut store, third, 9), [("d".to_owned(), vec![4])]);
        let dead: i64 = store
            .connection
            .query_row(
                "SELECT count(*) FROM postings WHERE dead IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(dead, 0);
    }

    #[test]
    fn a_list_runs_over_blocks_in_file_order() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("index.db");
        let mut store = Store::create(&path, 1, Path::new("/work/project")).unwrap();
        let count = crate::search::BLOCK_FILES as usize + 80;
        let files: Vec<StoredFile> = (0..count)
            .map(|index| file(&format!("f{index:05}"), &format!("d{index}"), &[7]))
            .collect();
        let at = put(&mut store, &[], &files).moment;
        let blocks: i64 = store
            .connection
            .query_row("SELECT count(*) FROM postings WHERE word = 7", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(blocks, 2);
        let list = store.lists(at, &[(7, 0), (8, 0)]).unwrap();
        assert!(list[1].is_empty());
        let numbers: Vec<u32> = crate::search::groups(&list[0])
            .map(|group| group.expect("well formed").0)
            .collect();
        assert_eq!(numbers.len(), count);
        assert!(numbers.windows(2).all(|pair| pair[0] < pair[1]));
        // One file out of the second block: only that block is written anew.
        let last = files.last().unwrap().path.clone();
        let after = put(&mut store, &[last.as_str()], &[]).moment;
        let list = store.lists(after, &[(7, 0)]).unwrap();
        assert_eq!(crate::search::groups(&list[0]).count(), count - 1);
        let versions: i64 = store
            .connection
            .query_row("SELECT count(*) FROM postings WHERE word = 7", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(versions, 3);
    }

    #[test]
    fn text_no_row_names_stays_for_a_while_then_goes() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("index.db");
        let mut store = Store::create(&path, 1, Path::new("/work/project")).unwrap();
        let unused = |store: &Store, digest: &str| -> Option<Option<i64>> {
            use rusqlite::OptionalExtension;
            store
                .connection
                .query_row(
                    "SELECT unused FROM texts WHERE digest = ?1",
                    [digest],
                    |row| row.get(0),
                )
                .optional()
                .unwrap()
        };
        put(
            &mut store,
            &[],
            &[
                file("a", "1", &[1]),
                file("twin", "1", &[1]),
                file("b", "b1", &[2]),
            ],
        );
        // "a" changes and "b" goes: a search that began before may still
        // read their old text. The twin still names content "1".
        put(&mut store, &["b"], &[file("a", "2", &[1])]);
        assert_eq!(unused(&store, "1"), Some(None));
        assert_eq!(unused(&store, "2"), Some(None));
        assert!(matches!(unused(&store, "b1"), Some(Some(_))));
        assert_eq!(store.text("b1").unwrap(), file("b", "b1", &[2]).text);
        // So do the facts of what "a" held before and of "b".
        assert_eq!(store.facts("a", "1").unwrap(), file("a", "1", &[1]).facts);
        assert_eq!(store.facts("a", "2").unwrap(), file("a", "2", &[1]).facts);
        assert_eq!(store.facts("b", "b1").unwrap(), file("b", "b1", &[2]).facts);
        // The content comes back: its text is in use again, without new text.
        let record_only = StoredFile {
            text: None,
            ..file("b", "b1", &[2])
        };
        assert!(put(&mut store, &[], &[record_only]).unsaved.is_empty());
        assert_eq!(unused(&store, "b1"), Some(None));
        // Gone again, and long enough ago: the next change drops the text.
        put(&mut store, &["b"], &[]);
        store
            .connection
            .execute(
                "UPDATE texts SET unused = unused - 100000 WHERE digest = 'b1'",
                [],
            )
            .unwrap();
        store
            .connection
            .execute(
                "UPDATE facts SET unused = unused - 100000 WHERE path != 'twin'",
                [],
            )
            .unwrap();
        put(&mut store, &["twin"], &[]);
        assert_eq!(unused(&store, "b1"), None);
        assert!(store.facts("b", "b1").is_err());
        assert!(store.facts("a", "1").is_err());
        assert!(store.facts("a", "2").is_ok());
        assert!(store.facts("twin", "1").is_ok());
        assert!(matches!(unused(&store, "1"), Some(Some(_))));
        assert_eq!(unused(&store, "2"), Some(None));
    }

    #[test]
    fn another_format_or_folder_is_refused_then_replaced() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("index.db");
        let root = Path::new("/work/project");
        let mut store = Store::create(&path, 1, root).unwrap();
        let first = put(&mut store, &[], &[file("a", "1", &[1])]).moment;
        drop(store);
        assert!(Store::open(&path, 2, root).is_err());
        assert!(Store::open(&path, 1, Path::new("/work/other")).is_err());
        assert!(Store::open(&path, 1, root).unwrap().is_some());
        let mut replaced = Store::create(&path, 2, root).unwrap();
        assert!(replaced.load().unwrap().files.is_empty());
        // A new index, which a snapshot of the old one must not read.
        let second = replaced.moment().unwrap();
        assert_eq!(second.generation, 0);
        assert_ne!(second.index, first.index);
        // Not a database at all.
        drop(replaced);
        remove(&path);
        std::fs::write(&path, b"not a database").unwrap();
        assert!(Store::open(&path, 2, root).is_err());
        assert!(
            Store::create(&path, 2, root)
                .unwrap()
                .load()
                .unwrap()
                .files
                .is_empty()
        );
    }

    #[test]
    fn a_damaged_row_is_reported_by_path() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("index.db");
        let mut store = Store::create(&path, 1, Path::new("/work/project")).unwrap();
        put(
            &mut store,
            &[],
            &[file("a", "1", &[1]), file("b", "2", &[2])],
        );
        store
            .connection
            .execute("UPDATE files SET kept = x'00' WHERE path = 'b'", [])
            .unwrap();
        let error = store.load().err().expect("damage is noticed").to_string();
        assert!(error.contains('b') && error.contains("damaged"), "{error}");
    }

    #[test]
    fn a_reader_keeps_its_view_while_another_handle_writes() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("index.db");
        let root = Path::new("/work/project");
        let mut writer = Store::create(&path, 1, root).unwrap();
        put(&mut writer, &[], &[file("a", "1", &[1])]);
        let mut reader = Store::open(&path, 1, root).unwrap().expect("saved");
        let count = |connection: &Connection| -> i64 {
            connection
                .query_row("SELECT count(*) FROM files", [], |row| row.get(0))
                .unwrap()
        };
        let view = reader.connection.transaction().unwrap();
        assert_eq!(count(&view), 1);
        // The other handle stands in for another process.
        put(
            &mut writer,
            &["a"],
            &[file("b", "2", &[2]), file("c", "3", &[3])],
        );
        assert_eq!(count(&view), 1, "the open read still sees its version");
        view.commit().unwrap();
        assert_eq!(loaded(&mut reader).len(), 2);
        // Both handles give one number to a word either may add first.
        let ours = writer.word_numbers(&["shared"]).unwrap();
        let theirs = reader.word_numbers(&["shared", "other"]).unwrap();
        assert_eq!(ours[0], theirs[0]);
        assert_ne!(theirs[0], theirs[1]);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("cache").join("index.db");
        let mut store = Store::create(&path, 1, Path::new("/work/project")).unwrap();
        put(&mut store, &[], &[file("a", "1", &[1])]);
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        for suffix in ["-wal", "-shm"] {
            let mut side = path.as_os_str().to_owned();
            side.push(suffix);
            let side = Path::new(&side).to_owned();
            if side.exists() {
                assert_eq!(mode(&side), 0o600, "{suffix}");
            }
        }
    }
}
