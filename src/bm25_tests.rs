use super::*;

fn document(path: &str, text: &str) -> Chunk {
    Chunk {
        path: path.into(),
        start_line: 1,
        end_line: 1,
        text: text.into(),
        lexical_score: 0.0,
    }
}

fn score_for(results: &[Chunk], path: &str) -> f64 {
    results
        .iter()
        .find(|chunk| chunk.path == path)
        .unwrap()
        .lexical_score
}

#[test]
fn implementation_intent_protects_source_from_prose_crowding() {
    for (extension, declaration) in [
        ("rs", "pub fn choose() {"),
        ("py", "def choose():"),
        ("ts", "export function choose() {"),
        ("go", "func choose() {"),
        ("java", "public void choose() {"),
        ("cs", "public void Choose() {"),
        ("cpp", "void choose() {"),
        ("kt", "fun choose() {"),
    ] {
        let mut chunks: Vec<_> = (0..75)
            .map(|i| {
                document(
                    &format!("notes/{i:02}.md"),
                    "select destination tenant workspace",
                )
            })
            .collect();
        let path = format!("src/decision.{extension}");
        chunks.push(document(
            &path,
            &format!(
                "{declaration}\nreturn tenant.destination;\n{}",
                "unrelated ".repeat(100)
            ),
        ));
        let question = "select destination tenant workspace";
        let broad = rank_lexically(&chunks, question);
        assert!(!broad.iter().any(|chunk| chunk.path == path));
        for intent in [RankingIntent::General, RankingIntent::Explanation] {
            assert_eq!(rank_lexically_with_intent(&chunks, question, intent), broad);
        }
        let ranked = rank_lexically_with_intent(&chunks, question, RankingIntent::Implementation);
        assert_eq!(ranked.len(), SHORTLIST_LIMIT);
        assert_eq!(ranked[0].path, path);
        assert!(ranked.iter().any(|chunk| chunk.path.ends_with(".md")));
        let source = PreparedCorpus::new(&chunks).rank(question, |chunk| chunk.path == path);
        assert_eq!(ranked[0].lexical_score, source[0].lexical_score);
        chunks.reverse();
        assert_eq!(
            rank_lexically_with_intent(&chunks, question, RankingIntent::Implementation),
            ranked
        );
    }
}

#[test]
fn implementation_intent_keeps_source_only_and_fallback_corpora_unchanged() {
    for extension in ["rs", "md", "customlang"] {
        let chunks: Vec<_> = (0..50)
            .map(|i| {
                document(
                    &format!("data/{i:02}.{extension}"),
                    &format!("quartz {}", "filler ".repeat(i)),
                )
            })
            .collect();
        assert_eq!(
            rank_lexically_with_intent(&chunks, "quartz", RankingIntent::Implementation),
            rank_lexically(&chunks, "quartz")
        );
    }
    let chunks = [
        document("src/irrelevant.rs", "quartz"),
        document("notes.md", "amber"),
    ];
    assert_eq!(
        rank_lexically_with_intent(&chunks, "amber", RankingIntent::Implementation),
        rank_lexically(&chunks, "amber")
    );
}

#[test]
fn implementation_source_quota_preserves_broad_evidence_and_filters() {
    let mut chunks: Vec<_> = (0..70)
        .map(|i| document(&format!("notes/{i:02}.md"), "quartz amber"))
        .collect();
    chunks.extend((0..40).map(|i| {
        document(
            &format!("src/{i:02}.rs"),
            &format!("quartz {}", "filler ".repeat(100)),
        )
    }));
    let prepared = PreparedCorpus::new(&chunks);
    let ranked = prepared.rank_with_intent("quartz amber", |_| true, RankingIntent::Implementation);
    assert_eq!(ranked.len(), SHORTLIST_LIMIT);
    assert_eq!(
        ranked
            .iter()
            .filter(|chunk| chunk.path.ends_with(".rs"))
            .count(),
        IMPLEMENTATION_SOURCE_SLOTS
    );
    assert_eq!(
        ranked
            .iter()
            .filter(|chunk| chunk.path.ends_with(".md"))
            .count(),
        SHORTLIST_LIMIT - IMPLEMENTATION_SOURCE_SLOTS
    );
    let restricted = prepared.rank_with_intent(
        "quartz amber",
        |chunk| chunk.path.ends_with(".md"),
        RankingIntent::Implementation,
    );
    assert_eq!(
        restricted,
        prepared.rank("quartz amber", |chunk| chunk.path.ends_with(".md"))
    );
    for (index, chunk) in ranked.iter().enumerate() {
        assert!(
            ranked[..index]
                .iter()
                .all(|previous| !redundant_source(previous, chunk))
        );
    }
}

#[test]
fn bm25_matches_hand_calculated_body_and_path_fields() {
    let chunks = [
        document("quartz.rs", "quartz quartz filler"),
        document("other.rs", "filler"),
    ];
    let ranked = rank_lexically(&chunks, "quartz");
    assert_eq!(ranked.len(), 1);
    // N=2, df=1 gives ln(2), body tf=2 and length/average=3/2.
    // Both paths have two tokens; path tf=1 normalizes to one.
    let idf = 2.0_f64.ln();
    let expected = idf * (2.0 * 2.2) / (2.0 + 1.2 * (0.25 + 0.75 * 1.5)) + 0.3 * idf;
    assert!((ranked[0].lexical_score - expected).abs() < 1e-12);
}

#[test]
fn bm25_rare_words_outweigh_common_words() {
    let mut chunks = vec![document("rare.rs", "quartz filler")];
    for index in 0..9 {
        chunks.push(document(&format!("common{index}.rs"), "usual filler"));
    }
    let ranked = rank_lexically(&chunks, "quartz usual");
    assert_eq!(ranked[0].path, "rare.rs");
    assert!(ranked[0].lexical_score > ranked[1].lexical_score);
}

#[test]
fn bm25_term_frequency_saturates_and_irrelevant_length_costs_score() {
    let chunks = [
        document(
            "one.rs",
            "quartz filler filler filler filler filler filler filler",
        ),
        document(
            "two.rs",
            "quartz quartz filler filler filler filler filler filler",
        ),
        document(
            "four.rs",
            "quartz quartz quartz quartz filler filler filler filler",
        ),
        document("short.rs", "quartz"),
    ];
    let ranked = rank_lexically(&chunks, "quartz");
    let one = score_for(&ranked, "one.rs");
    let two = score_for(&ranked, "two.rs");
    let four = score_for(&ranked, "four.rs");
    assert!(one < two && two < four);
    assert!((four - two) / 2.0 < two - one);
    assert!(score_for(&ranked, "short.rs") > one);
}

#[test]
fn bm25_empty_and_path_only_documents_have_finite_scores() {
    assert!(rank_lexically(&[], "quartz").is_empty());
    let chunks = [document("quartz.rs", ""), document("other.rs", "")];
    for question in ["", "where is it", "absent"] {
        assert!(rank_lexically(&chunks, question).is_empty());
    }
    let ranked = rank_lexically(&chunks, "quartz");
    assert_eq!(ranked.len(), 1);
    assert_eq!(ranked[0].path, "quartz.rs");
    assert!(ranked[0].lexical_score.is_finite() && ranked[0].lexical_score > 0.0);
    assert!(rank_lexically(&[document("", "")], "quartz").is_empty());
}

#[test]
fn bm25_query_order_duplicates_and_filtering_preserve_scores() {
    let chunks = [
        document("src/first.rs", "quartz amber silver copper"),
        document("src/second.rs", "silver quartz quartz"),
        document("docs/guide.md", "copper copper copper amber"),
    ];
    let expected = rank_lexically(&chunks, "quartz amber silver copper");
    for query in [
        "copper silver amber quartz",
        "silver quartz amber copper quartz silver",
    ] {
        assert_eq!(rank_lexically(&chunks, query), expected);
    }
    let prepared = PreparedCorpus::new(&chunks);
    assert_eq!(
        prepared.rank("quartz amber silver copper", |_| true),
        expected
    );
    let filtered = prepared.rank("quartz amber silver copper", |chunk| {
        chunk.path.starts_with("src/")
    });
    let expected_filtered: Vec<_> = expected
        .into_iter()
        .filter(|chunk| chunk.path.starts_with("src/"))
        .collect();
    assert_eq!(filtered, expected_filtered);
}

#[test]
fn declaration_lane_recovers_long_implementations_across_languages() {
    for (extension, declaration) in [
        ("rs", "pub fn parse_ledger() {"),
        ("py", "async def parse_ledger():"),
        ("ts", "export function parseLedger() {"),
        ("js", "const parseLedger = (input) => {"),
        ("go", "func (s *Store) ParseLedger() {"),
        ("java", "public void parseLedger() {"),
        ("cs", "public void ParseLedger() {"),
        ("cpp", "void parseLedger() {"),
        ("kt", "fun parseLedger() {"),
        ("swift", "func parseLedger() {"),
    ] {
        let path = format!("arbitrary/place/handler.{extension}");
        let mut chunks: Vec<_> = (0..35)
            .map(|i| document(&format!("notes/{i}.md"), "parse ledger"))
            .collect();
        chunks.push(document(
            &path,
            &format!(
                "{declaration}
{}",
                "unrelated ".repeat(300)
            ),
        ));
        let ranked = rank_lexically(&chunks, "parse ledger");
        assert!(ranked.iter().any(|chunk| chunk.path == "notes/0.md"));
        assert!(
            ranked.iter().any(|chunk| chunk.path == path),
            "{extension}: long implementation must reach the reranker"
        );
    }
}

#[test]
fn single_file_corpora_keep_distinct_nonoverlapping_matches() {
    let mut chunks: Vec<_> = (1..=80)
        .map(|line| {
            let mut chunk = document("large.txt", "quartz");
            chunk.start_line = line;
            chunk.end_line = line;
            chunk
        })
        .collect();
    let single = rank_lexically(&chunks, "quartz");
    assert_eq!(single.len(), SHORTLIST_LIMIT);
    chunks.reverse();
    assert_eq!(rank_lexically(&chunks, "quartz"), single);
}

#[test]
fn references_are_bounded_and_count_files_not_overlapping_chunks() {
    let chunks = [
        document("engine.rs", "fn parse_ledger() {}"),
        document("caller.rs", "parse_ledger(); parse_ledger();"),
        document("caller.rs", "parse_ledger();"),
        document("notes.md", "parse_ledger()"),
    ];
    let corpus = PreparedCorpus::new(&chunks);
    assert!(
        (corpus.tables().chunks[0].symbols[0].reference_weight - (1.0 + 2.0_f64.ln())).abs()
            < 1e-12
    );
    let mut many = chunks.to_vec();
    for i in 0..100 {
        many.push(document(&format!("caller{i}.rs"), "parse_ledger();"));
    }
    assert_eq!(
        PreparedCorpus::new(&many).tables().chunks[0].symbols[0].reference_weight,
        3.0
    );
}

#[test]
fn unrelated_popular_names_do_not_boost_matching_declarations() {
    let one = document(
        "engine.rs",
        "fn parse_ledger() {}
fn common_helper() {}",
    );
    let mut many = vec![one.clone()];
    for i in 0..10 {
        many.push(document(&format!("caller{i}.rs"), "common_helper();"));
    }
    let prepared = PreparedCorpus::new(&many);
    let terms = vec![known_word(&stemmer("ledger"))];
    let scores: Vec<_> = prepared.tables().chunks[0]
        .symbols
        .iter()
        .map(|s| s.reference_weight * prepared.tables().symbol_stats.score(&s.field, &terms))
        .collect();
    assert!(scores[0] > 0.0);
    assert_eq!(scores[1], 0.0);
}

#[test]
fn prose_and_unknown_languages_keep_content_and_path_fallback() {
    let chunks = [
        document("guide.md", "fn parse_ledger() {}"),
        document("handler.unknown", "fn parse_ledger() {}"),
        document("ledger/data.json", r#"{"operation":"parse"}"#),
    ];
    let prepared = PreparedCorpus::new(&chunks);
    assert!(
        prepared
            .tables()
            .chunks
            .iter()
            .all(|c| c.symbols.is_empty())
    );
    let ranked = rank_lexically(&chunks, "parse ledger");
    assert_eq!(ranked.len(), 3);
    assert!(ranked.iter().all(|c| c.lexical_score.is_finite()));
}

#[test]
fn declaration_symbols_cover_types_and_annotated_arrows() {
    let cases = [
        (
            "app.tsx",
            "export const renderToHTMLOrFlight: AppPageRender = (\n  req,\n) => {}",
            "renderToHTMLOrFlight",
        ),
        (
            "server.ts",
            "export default class NextNodeServer extends BaseServer<Options> {",
            "NextNodeServer",
        ),
        ("upload.rb", "class Upload < ActiveRecord::Base", "Upload"),
        ("lib.rs", "pub struct Searcher<'a> {", "Searcher"),
        ("lib.rs", "impl<'a> Iterator for Lines<'a> {", "Lines"),
        ("lib.rs", "pub trait Matcher {", "Matcher"),
        ("kinds.ts", "export type Cursor<T> = { id: T };", "Cursor"),
        ("api.ts", "export interface Handler {", "Handler"),
        ("main.go", "func (c *Context) Next() {", "Next"),
        ("app.py", "class Flask(App):", "Flask"),
        ("mod.rb", "module Discourse", "Discourse"),
    ];
    for (path, line, name) in cases {
        let prepared = PreparedCorpus::new(&[document(path, line)]);
        let symbols = &prepared.tables().chunks[0].symbols;
        assert!(
            symbols
                .iter()
                .any(|s| word_name(s.name).as_deref() == Some(name)),
            "{path}: {line:?} should declare {name}, found {:?}",
            symbols
                .iter()
                .map(|s| word_name(s.name))
                .collect::<Vec<_>>()
        );
    }
    let none = PreparedCorpus::new(&[document("app.ts", "  return renderToHTMLOrFlight(req);")]);
    assert!(none.tables().chunks[0].symbols.is_empty());
}
