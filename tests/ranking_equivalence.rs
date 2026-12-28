//! The stored index must rank a real repository exactly like the reference
//! in-memory ranker: same chunks, same text, same scores, same order.
//!
//!   OKO_COMPARE_ROOT=/path/to/repo cargo test --release --test ranking_equivalence -- --ignored --nocapture
//!
//! `LexicalRanker` scores every chunk of a plain chunk list and is the
//! reference. The index is checked cold, reused in memory and reloaded from
//! disk. Questions are a fixed list plus lines taken from the repository
//! itself, so they hit its own words. `OKO_COMPARE_QUESTIONS` names a file
//! with one question per line to use in place of the fixed list.
//!
//! Ignored by default because it needs a repository to point at. Run it in a
//! release build: debug builds hide the time limits of some readers.
use oko::RankingIntent;
use oko::search::{Chunk, LexicalRanker};
use oko::search_cache::WorkspaceCache;
use std::path::Path;
use std::time::Instant;

const QUESTIONS: &[&str] = &[
    "where is the config loaded",
    "how are errors reported to the user",
    "parse command line arguments",
    "where do we write the cache file",
    "test for the retry logic",
    "database connection setup",
    "how does authentication work",
    "render the main view",
    "handle a file change event",
    "what happens on shutdown",
    "src test index",
    "README install",
    "the",
    "",
];
/// Questions taken from the repository's own lines.
const DERIVED: usize = 60;
const INTENTS: [RankingIntent; 3] = [
    RankingIntent::General,
    RankingIntent::Explanation,
    RankingIntent::Implementation,
];

fn questions(chunks: &[Chunk]) -> Vec<String> {
    let mut questions: Vec<String> = match std::env::var("OKO_COMPARE_QUESTIONS") {
        Ok(file) => std::fs::read_to_string(file)
            .expect("OKO_COMPARE_QUESTIONS is readable")
            .lines()
            .map(str::to_owned)
            .collect(),
        Err(_) => QUESTIONS
            .iter()
            .map(|&question| question.to_owned())
            .collect(),
    };
    let step = (chunks.len() / DERIVED).max(1);
    questions.extend(chunks.iter().step_by(step).filter_map(|chunk| {
        chunk
            .text
            .lines()
            .map(str::trim)
            .find(|line| line.len() >= 12)
            .map(|line| line.chars().take(120).collect())
    }));
    questions
}

#[test]
#[ignore]
fn stored_index_ranks_like_the_reference_ranker() {
    let root = std::env::var("OKO_COMPARE_ROOT").expect("OKO_COMPARE_ROOT");
    let root = Path::new(&root);
    let disk = tempfile::tempdir().unwrap();
    let mut cache = WorkspaceCache::with_directory(disk.path().to_owned()).without_watching();
    let cold = cache.load(root).unwrap();
    let memory = cache.load(root).unwrap();
    let reloaded = WorkspaceCache::with_directory(disk.path().to_owned())
        .without_watching()
        .load(root)
        .unwrap();
    let chunks = cold.snapshot.chunks();
    assert!(
        !chunks.is_empty(),
        "nothing indexed under {}",
        root.display()
    );
    assert_eq!(
        memory.snapshot.chunks(),
        chunks,
        "memory reuse changed the chunks"
    );
    assert_eq!(
        reloaded.snapshot.chunks(),
        chunks,
        "disk reload changed the chunks"
    );

    let started = Instant::now();
    let reference = LexicalRanker::new(chunks);
    let prepared_ms = started.elapsed().as_millis();
    let questions = questions(chunks);
    let mut compared = 0;
    let mut ranked = 0;
    for question in &questions {
        for intent in INTENTS {
            let expected = reference.rank_with_intent(question, intent);
            for (state, loaded) in [("cold", &cold), ("memory", &memory), ("disk", &reloaded)] {
                assert_eq!(
                    loaded.snapshot.rank_with_intent(question, intent),
                    expected,
                    "{state} index ranks differently: {question:?}, {intent:?}",
                );
                compared += 1;
            }
            ranked += expected.len();
        }
    }
    println!(
        "EQUIVALENT {}",
        serde_json::json!({
            "root": root,
            "chunks": chunks.len(),
            "questions": questions.len(),
            "rankingsCompared": compared,
            "chunksRanked": ranked,
            "coldStatus": cold.timings.status,
            "memoryStatus": memory.timings.status,
            "diskStatus": reloaded.timings.status,
            "referencePrepareMs": prepared_ms,
        })
    );
}
