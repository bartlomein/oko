use super::*;
use crate::search::chunk_text;

fn packet(path: &str, source: &str, question: &str) -> ContextPacket {
    let corpus = chunk_text(path, source);
    build_packet(&corpus, &[(corpus[0].clone(), 0.9)], question)
}
#[test]
fn promoting_ranked_chunk_preserves_callback_focus_window() {
    let source = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/converter/converter.js"
    ))
    .replace("\r\n", "\n");
    let lines: Vec<_> = source.lines().collect();
    let chunk = |a: usize, b: usize| Chunk {
        path: "tools/converter.js".into(),
        start_line: a,
        end_line: b,
        text: lines[a - 1..b].join("\n").into(),
        lexical_score: 0.0,
    };
    let unrelated = Chunk {
        path: "other.js".into(),
        start_line: 1,
        end_line: 1,
        text: "const other = 42;".into(),
        lexical_score: 0.0,
    };
    let corpus = vec![
        chunk(1, 52),
        chunk(53, 118),
        chunk(119, lines.len()),
        unrelated.clone(),
    ];
    let mut preparer = crate::navigation::NavigationPreparer::default();
    let facts = preparer.prepare("tools/converter.js", &source);
    let nav = NavigationIndex::new([("tools/converter.js", &facts)]);
    let question = "Looking at the mp-alipay package, the triggerEvent calls from our components have turned into guarded props.onXxx callbacks. I want to tweak how that conversion works but can't find it. Where does the build rewrite those calls?";
    for winners in [
        vec![(chunk(53, 118), 0.99), (unrelated.clone(), 0.98)],
        vec![(unrelated.clone(), 0.99), (chunk(53, 118), 0.98)],
    ] {
        let packet = build_packet_with_navigation(&corpus, &winners, question, &nav);
        let shown = &packet
            .results
            .iter()
            .find(|r| r.excerpt.path == "tools/converter.js")
            .unwrap()
            .excerpt;
        assert!(
            shown.start_line <= 117 && shown.end_line >= 121,
            "{}-{}",
            shown.start_line,
            shown.end_line
        );
        assert!(shown.text.contains("return `${method}&&${method}(`"));
        assert_eq!(
            shown.text,
            lines[shown.start_line - 1..shown.end_line].join("\n")
        );
        // Expansion is bounded; it does not swallow the remaining file.
        assert!(
            shown.end_line <= 130,
            "{}-{}",
            shown.start_line,
            shown.end_line
        );
        assert!(shown.lines() <= PRIMARY_IMPLEMENTATION_LINES);
        let mut fitted = packet.clone();
        fitted.fit_to_budget(3000);
        assert!(serde_json::to_vec(&fitted).unwrap().len() <= 3000);
        if winners[0].0.path == "tools/converter.js" {
            assert!(
                fitted
                    .results
                    .iter()
                    .any(|r| r.excerpt.shows("tools/converter.js", 117))
            );
        }
    }
}

#[test]
fn promoting_complete_function_does_not_pull_unrelated_neighbor() {
    let source = "function wanted() {\n  return 7;\n}\n\nfunction unrelated() {\n  return 99;\n}";
    let corpus = chunk_text("functions.js", source);
    let mut preparer = crate::navigation::NavigationPreparer::default();
    let facts = preparer.prepare("functions.js", source);
    let nav = NavigationIndex::new([("functions.js", &facts)]);
    let packet =
        build_packet_with_navigation(&corpus, &[(corpus[0].clone(), 0.99)], "wanted", &nav);
    let shown = &packet.results[0].excerpt;
    assert!(shown.text.contains("return 7"));
    assert!(!shown.text.contains("return 99"));
    assert!(shown.definition_complete);
}

#[test]
fn diagnostic_snapshot_retains_private_fitting_state_without_changing_response() {
    let mut packet = packet("worker.rs", "fn work() {\n    perform();\n}\n", "work");
    let result = &mut packet.results[0];
    result.excerpt.focus_line = 2;
    result.parts = vec![0, 2];
    result.compact = Some(result.excerpt.clone());
    result.file_end = Some(3);
    result.seen = true;
    let sources = result.sources.clone();
    packet.dropped = vec![(4, result.clone())];
    packet.omitted = true;
    packet.related.push(RelatedDefinition {
        excerpt: result.excerpt.clone(),
        relation: "resolved_definition",
        ambiguous: false,
        candidate_count: 1,
        referenced_from: vec![SourceLocation {
            path: "worker.rs".into(),
            line: 2,
        }],
        target: None,
        anchor_proof: vec![],
    });
    let response_before = serde_json::to_value(&packet).unwrap();
    let text_before = packet.render_text();
    let snapshot = packet.diagnostic_snapshot();
    assert_eq!(snapshot["results"][0]["focusLine"], 2);
    assert_eq!(snapshot["results"][0]["parts"], serde_json::json!([0, 2]));
    assert_eq!(snapshot["results"][0]["compact"]["focusLine"], 2);
    assert_eq!(
        snapshot["results"][0]["sources"],
        serde_json::json!(sources)
    );
    assert_eq!(snapshot["results"][0]["fileEnd"], 3);
    assert_eq!(snapshot["results"][0]["seen"], true);
    assert_eq!(snapshot["dropped"][0]["position"], 4);
    assert_eq!(snapshot["dropped"][0]["match"], snapshot["results"][0]);
    assert_eq!(snapshot["related"][0]["focusLine"], 2);
    assert_eq!(snapshot["omitted"], true);
    assert!(response_before.get("dropped").is_none());
    assert!(response_before.get("omitted").is_none());
    for key in ["focusLine", "parts", "compact", "sources", "fileEnd"] {
        assert!(response_before["results"][0].get(key).is_none());
    }
    assert_eq!(serde_json::to_value(&packet).unwrap(), response_before);
    assert_eq!(packet.render_text(), text_before);
}
#[test]
fn expands_with_exact_source_lines_and_deduplicates_overlapping_winners() {
    let source = format!(
        "fn process_video() {{\n{}\n}}\n",
        (0..160)
            .map(|n| format!("    step_{n}();"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let corpus = chunk_text("worker.rs", &source);
    let winners = vec![(corpus[1].clone(), 0.9), (corpus[1].clone(), 0.8)];
    let packet = build_packet(&corpus, &winners, "step_140");
    assert_eq!(packet.results.len(), 1);
    let result = &packet.results[0].excerpt;
    assert_eq!(result.symbol.as_ref().unwrap().name, "process_video");
    assert_eq!(result.symbol.as_ref().unwrap().line, 1);
    assert_eq!(
        result.text,
        source
            .lines()
            .skip(result.start_line - 1)
            .take(result.end_line - result.start_line + 1)
            .collect::<Vec<_>>()
            .join("\n")
    );
}
#[test]
fn fitting_keeps_each_parts_best_match_and_drops_another_first() {
    let file = |name: &str| {
        let source = format!(
            "fn {name}() {{\n{}\n}}\n",
            (0..30)
                .map(|n| format!("    step_{name}_{n}();"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        chunk_text(&format!("{name}.rs"), &source)
    };
    let corpus: Vec<Chunk> = ["alpha", "beta", "gamma"]
        .iter()
        .flat_map(|name| file(name))
        .collect();
    let winners: Vec<(Chunk, f64)> = corpus.iter().map(|chunk| (chunk.clone(), 0.9)).collect();
    let mut packet = build_packet(&corpus, &winners, "alpha beta gamma steps");
    assert_eq!(packet.results.len(), 3);
    // `gamma`, last, is a part's best match; `beta` is no part's best.
    packet.mark_parts(|excerpt| match excerpt.path.as_str() {
        "gamma.rs" => vec![2],
        "alpha.rs" => vec![1],
        _ => Vec::new(),
    });
    let two = serde_json::to_vec(&packet).unwrap().len() * 3 / 4;
    packet.fit_to_budget(two);
    let kept: Vec<&str> = packet
        .results
        .iter()
        .map(|r| r.excerpt.path.as_str())
        .collect();
    assert_eq!(kept, ["alpha.rs", "gamma.rs"]);
}
#[test]
fn fitting_never_shrinks_a_parts_best_match_to_make_room_for_another() {
    let file = |name: &str| {
        let source = format!(
            "fn {name}() {{\n{}\n}}\n",
            (0..30)
                .map(|n| format!("    step_{name}_{n}();"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        chunk_text(&format!("{name}.rs"), &source)
    };
    let corpus: Vec<Chunk> = ["alpha", "beta"]
        .iter()
        .flat_map(|name| file(name))
        .collect();
    let winners: Vec<(Chunk, f64)> = corpus.iter().map(|chunk| (chunk.clone(), 0.9)).collect();
    let mut packet = build_packet(&corpus, &winners, "alpha beta steps");
    packet.mark_parts(|excerpt| vec![usize::from(excerpt.path == "beta.rs")]);
    let lines = packet.results[0].excerpt.lines();
    let one = serde_json::to_vec(&packet).unwrap().len() * 2 / 3;
    packet.fit_to_budget(one);
    assert_eq!(packet.results.len(), 1);
    assert_eq!(packet.results[0].excerpt.lines(), lines);
}
#[test]
fn an_accepted_match_overlapping_a_shown_excerpt_widens_it() {
    let source = "class ZstdDecoder(ContentDecoder):\n    def flush(self) -> bytes:\n        if not self.seen_data:\n            return b\"\"\n        return bytes(self.decompressor.flush())\n\n\nclass MultiDecoder(ContentDecoder):\n    \"\"\"\n    Handle the case where multiple encodings have been applied.\n    \"\"\"\n\n    def __init__(self, children: typing.Sequence[ContentDecoder]) -> None:\n        # Note that we reverse the order for decoding.\n        self.children = list(reversed(children))\n\n    def decode(self, data: bytes) -> bytes:\n        for child in self.children:\n            data = child.decode(data)\n        return data\n\n    def flush(self) -> bytes:\n        data = b\"\"\n        for child in self.children:\n            data = child.decode(data) + child.flush()\n        return data\n";
    let corpus = chunk_text("decoders.py", source);
    let lines: Vec<&str> = source.lines().collect();
    // Sections as the ranker judged them: merged short definitions.
    let section = |start: usize, end: usize| Chunk {
        start_line: start,
        end_line: end,
        text: lines[start - 1..end].join("\n").into(),
        ..corpus[0].clone()
    };
    let winners = vec![(section(17, 26), 0.8), (section(1, 16), 0.77)];
    let packet = build_packet(
        &corpus,
        &winners,
        "how multiple decoders are combined and why decoding runs in reverse order",
    );
    let reversed = 15;
    assert!(
        packet
            .results
            .iter()
            .any(|r| r.excerpt.start_line <= reversed && reversed <= r.excerpt.end_line),
        "{:?}",
        packet
            .results
            .iter()
            .map(|r| (r.excerpt.start_line, r.excerpt.end_line))
            .collect::<Vec<_>>()
    );
    for result in &packet.results {
        let excerpt = &result.excerpt;
        assert_eq!(
            excerpt.text,
            lines[excerpt.start_line - 1..excerpt.end_line].join("\n")
        );
    }
}
#[test]
fn long_signatures_include_the_body_and_stop_at_its_end() {
    for (path, header, parameter, suffix) in [
        (
            "worker.rs",
            "pub fn transform<T>(",
            "    input: [u8; 4],",
            ") where T: Clone {",
        ),
        (
            "worker.ts",
            "export function transform(",
            "    input: number,",
            ") {",
        ),
        ("worker.go", "func transform(", "    input int,", ") {"),
    ] {
        let source = format!(
            "{header}\n{}\n{suffix}\n    produce_output();\n}}\nfn unrelated() {{}}",
            [parameter; 16].join("\n")
        );
        let result = packet(path, &source, "transform");
        let excerpt = &result.results[0].excerpt;
        assert_eq!(excerpt.start_line, 1, "{path}");
        assert_eq!(excerpt.end_line, 20, "{path}");
        assert!(excerpt.text.contains("produce_output();"), "{path}");
        assert!(!excerpt.text.contains("unrelated"), "{path}");
        assert_eq!(excerpt.symbol.as_ref().unwrap().name, "transform");
        assert!(!excerpt.truncated, "{path}");
    }
}
#[test]
fn incomplete_body_returns_context_without_claiming_complete_ownership() {
    let source = "fn transform() {\n    produce_output();\n    another_step();";
    for question in ["transform", "produce_output"] {
        let result = packet("worker.rs", source, question);
        let excerpt = &result.results[0].excerpt;
        assert!(excerpt.text.contains("produce_output();"));
        // The whole file is present, so nothing is missing to reread,
        // but an unclosed body is never a proven definition.
        assert!(excerpt.whole_file);
        assert!(!excerpt.truncated);
        assert!(!excerpt.definition_complete);
        if question == "produce_output" {
            assert!(excerpt.symbol.is_none());
        }
    }
}
#[test]
fn whole_file_without_a_declaration_is_not_reported_as_incomplete() {
    let source = "export const RETRY_BACKOFF = {\n  strategy: 'exponential',\n  initialDelayMilliseconds: 5_000,\n} as const;";
    let result = packet("retry.constant.ts", source, "retry backoff initial delay");
    let excerpt = &result.results[0].excerpt;
    assert_eq!((excerpt.start_line, excerpt.end_line), (1, 4));
    assert!(excerpt.whole_file);
    assert!(!excerpt.truncated);
    assert!(!excerpt.definition_complete);
    assert!(!result.truncated && !result.omitted);
    assert_eq!(
        result.render_text(),
        format!(
            "retry.constant.ts:1-4 (whole file)\n```\n{}\n```\n",
            source
                .lines()
                .enumerate()
                .map(|(index, line)| format!("{}\t{line}", index + 1))
                .collect::<Vec<_>>()
                .join("\n")
        )
    );
}
#[test]
fn rendered_text_labels_completeness_and_survives_embedded_fences() {
    let source = format!(
        "fn transform() {{\n    // ```\n{}\n}}\nfn unrelated() {{}}",
        ["    step();"; 3].join("\n")
    );
    let text = packet("worker.rs", &source, "transform").render_text();
    assert!(
        text.starts_with("worker.rs:1-6 (complete definition)\n````\n1\tfn transform() {"),
        "{text}"
    );
    assert!(text.ends_with("6\t}\n````\n"), "{text}");
    assert!(!text.contains("score"));
    let long = format!("fn transform() {{\n{}\n}}", ["    step();"; 400].join("\n"));
    let packet = packet("worker.rs", &long, "transform");
    // Too long to show whole, but complete: abridged rather than windowed.
    assert!(!packet.results[0].excerpt.truncated);
    assert_eq!(packet.results[0].excerpt.omitted, [(121, 392)]);
    assert!(
        packet
            .render_text()
            .contains("(complete definition, body abridged)\n")
    );
}
#[test]
fn lower_ranked_definitions_are_whole_and_narrow_before_any_match_is_dropped() {
    let function = |name: &str, marker: &str| {
        let mut lines = vec![format!("fn {name}() {{")];
        lines.extend((0..100).map(|line| format!("    step_{line}();")));
        lines[5] = format!("    {marker}_start();");
        lines[95] = format!("    {marker}_late_decision();");
        lines.push("}".into());
        lines.join("\n")
    };
    let first = function("probe", "probe");
    let second = function("validate", "validate");
    let mut corpus = chunk_text("probe.rs", &first);
    corpus.extend(chunk_text("validate.rs", &second));
    let winners: Vec<_> = ["probe.rs", "validate.rs"]
        .iter()
        .map(|path| {
            let chunk = corpus.iter().find(|chunk| chunk.path == *path).unwrap();
            (chunk.clone(), 0.9)
        })
        .collect();
    let packet = build_packet(&corpus, &winners, "validate start");
    let lower = &packet.results[1].excerpt;
    assert_eq!((lower.start_line, lower.end_line), (1, 102));
    assert!(lower.definition_complete && !lower.truncated);
    assert!(lower.text.contains("validate_late_decision"));
    assert!(!packet.truncated && !packet.omitted);

    // Too small for both definitions, large enough for a focused window.
    let mut fitted = packet.clone();
    fitted.fit_to_budget(serde_json::to_vec(&packet).unwrap().len() - 600);
    assert_eq!(fitted.results.len(), 2, "narrowed instead of dropped");
    assert_eq!(fitted.results[0].excerpt.text, first);
    let narrowed = &fitted.results[1].excerpt;
    assert_eq!(narrowed.end_line - narrowed.start_line + 1, EXCERPT_LINES);
    assert!(narrowed.truncated && !narrowed.definition_complete);
    assert!(narrowed.text.contains("validate_start"));
    assert!(fitted.truncated && !fitted.omitted);
    assert!(
        fitted
            .render_text()
            .contains("validate.rs:1-60 (partial excerpt)")
    );

    // The previous policy still applies once narrowing is exhausted.
    fitted.fit_to_budget(serde_json::to_vec(&fitted).unwrap().len() - 600);
    assert_eq!(fitted.results.len(), 1);
    assert_eq!(fitted.results[0].excerpt.text, first);
    assert!(fitted.omitted);
}
#[test]
fn excerpts_begin_with_the_decorators_and_comments_attached_to_a_definition() {
    // The winner is the chunk holding `needle`, wherever it is in the file.
    let packet = |path: &str, source: &str, needle: &str| {
        let corpus = chunk_text(path, source);
        let winner = corpus
            .iter()
            .find(|chunk| chunk.text.contains(needle))
            .unwrap()
            .clone();
        build_packet(&corpus, &[(winner, 0.9)], needle)
    };
    let python = "def first():\n    return 1\n\n@cache\n@validate(strict=True)\ndef get_reason_phrase(value):\n    try:\n        return codes(value).phrase\n    except ValueError:\n        return \"\"\n\n@cache\ndef other():\n    return 2";
    let result = packet("status.py", python, "get_reason_phrase");
    let excerpt = &result.results[0].excerpt;
    assert_eq!(excerpt.start_line, 4, "{}", excerpt.text);
    assert!(
        excerpt
            .text
            .starts_with("@cache\n@validate(strict=True)\ndef get_reason_phrase")
    );
    assert!(
        !excerpt.text.contains("return 1"),
        "the previous function is not attached"
    );
    assert!(
        !excerpt.text.contains("def other"),
        "nor is the next one's decorator"
    );

    let rust = "fn before() {}\n\n/// Parses the header.\n#[inline]\npub fn first_forwarded_value() -> u32 {\n    1\n}";
    let result = packet("request.rs", rust, "first_forwarded_value");
    let excerpt = &result.results[0].excerpt;
    assert_eq!(
        (excerpt.start_line, excerpt.end_line),
        (3, 7),
        "{}",
        excerpt.text
    );
    assert!(excerpt.definition_complete && !excerpt.truncated);

    // A blank line ends the attachment: that comment describes something else.
    let detached =
        "// Section heading\n\nfn first_forwarded_value() -> u32 {\n    1\n}\nfn after() {}";
    let result = packet("plain.rs", detached, "first_forwarded_value");
    assert_eq!(result.results[0].excerpt.start_line, 3);
}
#[test]
fn a_short_following_definition_comes_along_only_when_tied_to_the_match() {
    let pick = |source: &str, needle: &str, question: &str| {
        let corpus = chunk_text("src/interpolate.rs", source);
        let winner = corpus
            .iter()
            .find(|chunk| chunk.text.contains(needle))
            .unwrap()
            .clone();
        build_packet(&corpus, &[(winner, 0.9)], question)
    };
    // The shown function calls it.
    let called = "fn find_cap_ref(bytes: &[u8]) -> usize {\n    bytes.iter().take_while(|b| is_valid_cap_letter(b)).count()\n}\n\n/// Whether the byte may appear in a capture name.\n#[inline]\nfn is_valid_cap_letter(b: &u8) -> bool {\n    b.is_ascii_alphanumeric()\n}\n\nfn unrelated() {}";
    let packet = pick(called, "fn find_cap_ref", "find capture reference");
    let excerpt = &packet.results[0].excerpt;
    assert_eq!((excerpt.start_line, excerpt.end_line), (1, 9));
    assert_eq!(excerpt.definitions, 2);
    assert!(excerpt.definition_complete && !excerpt.truncated);
    assert!(
        packet
            .render_text()
            .starts_with("src/interpolate.rs:1-9 (2 complete definitions)\n")
    );
    assert!(
        !excerpt.text.contains("fn unrelated"),
        "nothing ties it to the match"
    );

    // The question asks about it by name.
    let asked = "class MultiDecoder:\n    def __init__(self, children):\n        self.children = list(reversed(children))\n\n    def decode(self, data):\n        return data\n\n    def flush(self):\n        return b\"\"";
    let corpus = chunk_text("httpx/_decoders.py", asked);
    let winner = corpus
        .iter()
        .find(|chunk| chunk.text.contains("def __init__"))
        .unwrap()
        .clone();
    let packet = build_packet(
        &corpus,
        &[(winner, 0.9)],
        "how the decoder chain is applied",
    );
    let excerpt = &packet.results[0].excerpt;
    assert!(
        excerpt.text.contains("def decode(self, data):"),
        "{}",
        excerpt.text
    );
    assert!(!excerpt.text.contains("def flush"), "{}", excerpt.text);

    // Neither: the match stays as small as it is.
    let alone = "fn find_cap_ref() -> usize {\n    1\n}\n\nfn unrelated() -> usize {\n    2\n}";
    let excerpt = &pick(alone, "fn find_cap_ref", "find capture reference").results[0].excerpt;
    assert_eq!(
        (excerpt.start_line, excerpt.end_line, excerpt.definitions),
        (1, 3, 1)
    );

    // Code between them, or a long neighbour, is left to ranking.
    let apart = "fn find_cap_ref() -> bool {\n    is_valid()\n}\nconst LIMIT: usize = 3;\nfn is_valid() -> bool {\n    true\n}";
    assert_eq!(
        pick(apart, "fn find_cap_ref", "find").results[0]
            .excerpt
            .end_line,
        3
    );
    let long = format!(
        "fn find_cap_ref() -> bool {{\n    is_valid()\n}}\n\nfn is_valid() -> bool {{\n{}    true\n}}",
        "    step();\n".repeat(SIBLING_LINES)
    );
    assert_eq!(
        pick(&long, "fn find_cap_ref", "find").results[0]
            .excerpt
            .end_line,
        3
    );
}
#[test]
fn long_definitions_are_abridged_and_long_classes_are_outlined() {
    // A 300-line function: head, marker, tail.
    let mut function = String::from("export function big(a: number) {\n");
    for i in 0..297 {
        function.push_str(&format!("  step{i}();\n"));
    }
    function.push_str("  return a;\n}\n");
    // A class whose 4 methods span 400 lines.
    let mut class = String::from(
        "/** Serves requests. */\nexport default class NextNodeServer extends BaseServer {\n  private field = 1;\n",
    );
    for m in 0..4 {
        class.push_str(&format!("  method{m}() {{\n"));
        for i in 0..97 {
            class.push_str(&format!("    line{i}();\n"));
        }
        class.push_str("  }\n");
    }
    class.push_str("}\n");
    let mut corpus = chunk_text("big.ts", &function);
    corpus.extend(chunk_text("server.ts", &class));
    let mut preparer = crate::navigation::NavigationPreparer::default();
    let navigation = NavigationIndex::new_shared([
        (
            "big.ts",
            std::sync::Arc::new(preparer.prepare("big.ts", &function)),
        ),
        (
            "server.ts",
            std::sync::Arc::new(preparer.prepare("server.ts", &class)),
        ),
    ]);
    let first = |path: &str| corpus.iter().find(|c| c.path == path).unwrap().clone();

    let packet =
        build_packet_with_navigation(&corpus, &[(first("big.ts"), 0.9)], "big step", &navigation);
    let excerpt = &packet.results[0].excerpt;
    assert_eq!((excerpt.start_line, excerpt.end_line), (1, 300));
    assert!(excerpt.definition_complete && !excerpt.outline);
    assert_eq!(excerpt.omitted, [(121, 290)]);
    let text = packet.render_text();
    assert!(
        text.starts_with("big.ts:1-300 (complete definition, body abridged)\n"),
        "{text}"
    );
    assert!(
        text.contains(
            "120\t  step118();\n… 170 lines omitted (big.ts:121-290) …\n291\t  step289();\n"
        ),
        "{text}"
    );
    assert!(text.contains("300\t}\n"), "{text}");

    let class_lines = class.trim_end().to_owned();
    let pinned = (
        Chunk {
            path: "server.ts".into(),
            start_line: 2,
            end_line: 400,
            text: class_lines
                .split('\n')
                .skip(1)
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
            lexical_score: 0.0,
        },
        0.0,
    );
    let packet =
        build_packet_with_pins(&corpus, &[], &[pinned], &[], "NextNodeServer", &navigation);
    let excerpt = &packet.results[0].excerpt;
    assert!(excerpt.outline, "{}", packet.render_text());
    assert_eq!((excerpt.start_line, excerpt.end_line), (2, 400));
    let text = packet.render_text();
    assert!(
        text.starts_with("server.ts:2-400 (complete definition, exact name match, outline)\n"),
        "{text}"
    );
    for (line, signature) in [
        (4, "  method0() {"),
        (103, "  method1() {"),
        (202, "  method2() {"),
        (301, "  method3() {"),
        (400, "}"),
    ] {
        assert!(
            text.contains(&format!("{line}\t{signature}\n")),
            "{line}: {text}"
        );
    }
    assert!(
        text.contains("… 98 lines omitted (server.ts:5-102) …\n"),
        "{text}"
    );

    // Shrinking gives up head lines but never the signature plus twenty.
    let mut abridged =
        build_packet_with_navigation(&corpus, &[(first("big.ts"), 0.9)], "big step", &navigation)
            .results
            .remove(0)
            .excerpt;
    let mut steps = 0;
    while abridged.shrink() {
        steps += 1;
    }
    assert_eq!(abridged.omitted, [(22, 290)]);
    assert_eq!(steps, 99);
    assert!(abridged.definition_complete);
}

/// Four short definitions, as one ranked section holds them.
const SECTION: &str = "fn load_map() {\n    draw_clouds();\n}\n\nfn refresh_token() {\n    renew_session();\n}\n\nfn paint_sky() {\n    mix_blue();\n}\n\nfn close_door() {\n    turn_key();\n}\n";

fn section(corpus: &[Chunk], source: &str) -> Chunk {
    Chunk {
        start_line: 1,
        end_line: source.lines().count(),
        text: source.trim_end().to_owned().into(),
        ..corpus[0].clone()
    }
}

#[test]
fn a_match_can_grow_into_the_rest_of_its_ranked_chunk() {
    let lines: Vec<&str> = SECTION.lines().collect();
    let corpus = chunk_text("lib.rs", SECTION);
    let mut packet = build_packet(
        &corpus,
        &[(section(&corpus, SECTION), 0.9)],
        "refresh token",
    );
    let excerpt = &packet.results[0].excerpt;
    assert_eq!((excerpt.start_line, excerpt.end_line), (5, 7));
    assert!(excerpt.definition_complete);
    // Outward from the excerpt, two lines below for each line above.
    let spare = packet.spare_lines(0, 0).unwrap();
    let order: Vec<usize> = spare.iter().map(|(number, _)| *number).collect();
    assert_eq!(order, [8, 9, 4, 10, 11, 3, 12, 13, 2, 14, 15, 1]);
    assert!(spare.iter().all(|(number, text)| text == lines[number - 1]));
    assert!(packet.spare_lines(0, 1).is_none() && packet.spare_lines(1, 0).is_none());

    // Part of the chunk: exact lines, no longer called one definition.
    let mut part = packet.clone();
    assert!(part.grow(0, &spare[..3]));
    let excerpt = &part.results[0].excerpt;
    assert_eq!((excerpt.start_line, excerpt.end_line), (4, 9));
    assert_eq!(excerpt.text, lines[3..9].join("\n"));
    assert!(excerpt.truncated && !excerpt.definition_complete && !excerpt.whole_file);
    assert!(excerpt.omitted.is_empty() && excerpt.definitions == 0);
    assert!(part.truncated);
    let text = part.render_text();
    assert!(
        text.starts_with("lib.rs:4-9 (partial excerpt)\n```\n4\t\n5\tfn refresh_token() {\n"),
        "{text}"
    );
    assert!(text.ends_with("9\tfn paint_sky() {\n```\n"), "{text}");
    // What is left continues from the grown excerpt.
    let rest: Vec<usize> = part
        .spare_lines(0, 0)
        .unwrap()
        .iter()
        .map(|(number, _)| *number)
        .collect();
    assert_eq!(rest, [10, 11, 3, 12, 13, 2, 14, 15, 1]);

    // All of it: here the whole file, and said so.
    assert!(packet.grow(0, &spare));
    let excerpt = &packet.results[0].excerpt;
    assert_eq!((excerpt.start_line, excerpt.end_line), (1, 15));
    assert_eq!(excerpt.text, lines.join("\n"));
    assert!(excerpt.whole_file && !excerpt.truncated && !excerpt.definition_complete);
    assert!(
        packet
            .render_text()
            .starts_with("lib.rs:1-15 (whole file)\n")
    );
    assert!(packet.spare_lines(0, 0).unwrap().is_empty());
    // Adding nothing changes nothing.
    let before = serde_json::to_string(&part).unwrap();
    assert!(part.grow(0, &[]));
    assert_eq!(serde_json::to_string(&part).unwrap(), before);
}

#[test]
fn growing_leaves_other_matches_their_lines_and_takes_in_a_related_definition_whole() {
    // A second match further down the same chunk keeps its own lines.
    let corpus = chunk_text("lib.rs", SECTION);
    let door = corpus
        .iter()
        .find(|chunk| chunk.text.contains("close_door"))
        .unwrap()
        .clone();
    let packet = build_packet(
        &corpus,
        &[(section(&corpus, SECTION), 0.9), (door, 0.8)],
        "refresh token",
    );
    let shown: Vec<(usize, usize)> = packet
        .results
        .iter()
        .map(|r| (r.excerpt.start_line, r.excerpt.end_line))
        .collect();
    assert_eq!(shown, [(5, 7), (13, 15)]);
    let order: Vec<usize> = packet
        .spare_lines(0, 0)
        .unwrap()
        .iter()
        .map(|(number, _)| *number)
        .collect();
    assert_eq!(order, [8, 9, 4, 10, 11, 3, 12, 2, 1]);

    // The definition the match calls sits above it in the same chunk.
    let source =
        "fn renew_session() {\n    stamp();\n}\n\nfn refresh_token() {\n    renew_session();\n}\n";
    let corpus = chunk_text("lib.rs", source);
    let packet = build_packet(&corpus, &[(section(&corpus, source), 0.9)], "refresh token");
    let related: Vec<(usize, usize)> = packet
        .related
        .iter()
        .map(|r| (r.excerpt.start_line, r.excerpt.end_line))
        .collect();
    assert_eq!(related, [(1, 3)]);
    let spare = packet.spare_lines(0, 0).unwrap();
    let order: Vec<usize> = spare.iter().map(|(number, _)| *number).collect();
    assert_eq!(order, [4, 3, 2, 1]);
    // Short of it: nothing repeated.
    let mut grown = packet.clone();
    assert!(grown.grow(0, &spare[..1]));
    assert_eq!(grown.related.len(), 1);
    // Part of it: its lines would be shown twice.
    let mut grown = packet.clone();
    assert!(!grown.grow(0, &spare[..2]));
    assert_eq!(grown.related.len(), 1);
    // All of it: shown once, in the excerpt.
    let mut grown = packet.clone();
    assert!(grown.grow(0, &spare));
    assert!(grown.related.is_empty());
    let text = grown.render_text();
    assert!(text.starts_with("lib.rs:1-7 (whole file)\n"), "{text}");
    assert_eq!(text.matches("fn renew_session() {").count(), 1, "{text}");

    // A chunk that holds only its last line stops short of it.
    let lines: Vec<&str> = source.lines().collect();
    let lower = Chunk {
        start_line: 3,
        end_line: 7,
        text: lines[2..].join("\n").into(),
        ..corpus[0].clone()
    };
    let packet = build_packet(&corpus, &[(lower, 0.9)], "refresh token");
    assert_eq!(packet.related.len(), 1);
    let order: Vec<usize> = packet
        .spare_lines(0, 0)
        .unwrap()
        .iter()
        .map(|(number, _)| *number)
        .collect();
    assert_eq!(order, [4]);
}

#[test]
fn an_abridged_definition_grows_by_omitting_less_of_a_ranked_chunk() {
    let mut function = String::from("export function big(a: number) {\n");
    for i in 0..297 {
        function.push_str(&format!("  step{i}();\n"));
    }
    function.push_str("  return a;\n}\n");
    let corpus = chunk_text("big.ts", &function);
    let mut preparer = crate::navigation::NavigationPreparer::default();
    let navigation = NavigationIndex::new_shared([(
        "big.ts",
        std::sync::Arc::new(preparer.prepare("big.ts", &function)),
    )]);
    // The second ranked chunk lies in the body the abridged excerpt omits.
    let mut packet = build_packet_with_navigation(
        &corpus,
        &[(corpus[0].clone(), 0.9), (corpus[1].clone(), 0.8)],
        "big step",
        &navigation,
    );
    assert_eq!(packet.results.len(), 1);
    assert_eq!(packet.results[0].excerpt.omitted, [(121, 290)]);
    assert!(packet.spare_lines(0, 0).unwrap().is_empty());
    let spare = packet.spare_lines(0, 1).unwrap();
    assert_eq!((spare[0].0, spare.len()), (121, corpus[1].end_line - 120));
    assert!(packet.grow(0, &spare[..10]));
    let excerpt = &packet.results[0].excerpt;
    assert_eq!((excerpt.start_line, excerpt.end_line), (1, 300));
    assert_eq!(excerpt.omitted, [(131, 290)]);
    assert!(excerpt.definition_complete && !excerpt.truncated);
    let text = packet.render_text();
    assert!(
        text.starts_with("big.ts:1-300 (complete definition, body abridged)\n"),
        "{text}"
    );
    assert!(
        text.contains(
            "130\t  step128();\n… 160 lines omitted (big.ts:131-290) …\n291\t  step289();\n"
        ),
        "{text}"
    );
    // The rest of that chunk, then nothing more to add from it.
    let rest = packet.spare_lines(0, 1).unwrap();
    assert!(packet.grow(0, &rest));
    assert_eq!(packet.results[0].excerpt.omitted, [(236, 290)]);
    assert!(packet.spare_lines(0, 1).unwrap().is_empty());
}

/// One file a name, each holding one function of `lines` steps.
fn one_function_files(files: &[(&str, usize)]) -> Vec<Chunk> {
    files
        .iter()
        .flat_map(|(name, lines)| {
            let steps: Vec<String> = (0..*lines)
                .map(|n| format!("    step_{name}_{n}();"))
                .collect();
            let source = format!("fn {name}() {{\n{}\n}}\n", steps.join("\n"));
            chunk_text(&format!("{name}.rs"), &source)
        })
        .collect()
}

fn shown_paths(packet: &ContextPacket) -> Vec<&str> {
    packet
        .results
        .iter()
        .map(|r| r.excerpt.path.as_str())
        .collect()
}

#[test]
fn matches_the_fit_dropped_come_back_where_they_stood() {
    let names = ["alpha", "beta", "gamma", "delta", "epsilon"];
    let corpus = one_function_files(&names.map(|name| (name, 30)));
    let winners: Vec<(Chunk, f64)> = corpus.iter().map(|chunk| (chunk.clone(), 0.9)).collect();
    let mut packet = build_packet_limited(&corpus, &winners, &[], &[], "steps", None, 5);
    assert_eq!(packet.results.len(), 5);
    assert!(packet.dropped_picks().is_empty() && !packet.put_back(1));
    let built = serde_json::to_value(&packet.results).unwrap();
    // `delta` is a part's best match, so the fit keeps it and drops
    // `epsilon`, `gamma` and `beta`, in that order.
    packet.mark_parts(|excerpt| match excerpt.path.as_str() {
        "delta.rs" => vec![1],
        _ => Vec::new(),
    });
    packet.fit_to_budget(serde_json::to_vec(&packet).unwrap().len() / 2);
    assert_eq!(shown_paths(&packet), ["alpha.rs", "delta.rs"]);
    // Offered in the order they were merged, not the order they went.
    assert_eq!(packet.dropped_picks(), [1, 2, 4]);
    // Nothing the fit measures or the metrics record holds them.
    assert!(
        !serde_json::to_string(&packet)
            .unwrap()
            .contains("step_beta")
    );

    assert!(packet.put_back(2));
    assert_eq!(shown_paths(&packet), ["alpha.rs", "gamma.rs", "delta.rs"]);
    assert_eq!(packet.dropped_picks(), [1, 4]);
    assert!(!packet.put_back(2) && !packet.put_back(3) && !packet.put_back(9));
    assert!(packet.put_back(4));
    assert_eq!(
        shown_paths(&packet),
        ["alpha.rs", "gamma.rs", "delta.rs", "epsilon.rs"]
    );
    assert!(packet.put_back(1));
    assert!(packet.dropped_picks().is_empty());
    // All back: the matches as they were built.
    assert_eq!(serde_json::to_value(&packet.results).unwrap(), built);

    // A second fit counts places from the first: `gamma` held place 2
    // before `beta`, in front of it, went.
    let mut packet = build_packet_limited(&corpus, &winners[..3], &[], &[], "steps", None, 3);
    let three = serde_json::to_vec(&packet).unwrap().len();
    packet.mark_parts(|excerpt| vec![usize::from(excerpt.path == "gamma.rs")]);
    packet.fit_to_budget(three * 3 / 4);
    assert_eq!(shown_paths(&packet), ["alpha.rs", "gamma.rs"]);
    packet.fit_to_budget(three * 2 / 5);
    assert_eq!(shown_paths(&packet), ["alpha.rs"]);
    assert_eq!(packet.dropped_picks(), [1, 2]);
    assert!(packet.put_back(2) && packet.put_back(1));
    assert_eq!(shown_paths(&packet), ["alpha.rs", "beta.rs", "gamma.rs"]);
}

#[test]
fn a_narrowed_match_comes_back_narrowed_and_only_accepted_matches_are_offered() {
    // A long lower-ranked definition is narrowed to its window before it
    // is dropped: that window is what comes back.
    let corpus = one_function_files(&[("probe", 100), ("validate", 100)]);
    let first = |path: &str| corpus.iter().find(|c| c.path == path).unwrap().clone();
    let winners = [(first("probe.rs"), 0.9), (first("validate.rs"), 0.8)];
    let mut packet = build_packet(&corpus, &winners, "validate steps");
    assert_eq!(packet.results[1].excerpt.lines(), 102);
    packet.fit_to_budget(serde_json::to_vec(&packet).unwrap().len() * 3 / 5);
    assert_eq!(shown_paths(&packet), ["probe.rs"]);
    assert_eq!(packet.results[0].excerpt.lines(), 102);
    assert!(packet.put_back(1));
    let back = &packet.results[1].excerpt;
    assert_eq!(back.lines(), EXCERPT_LINES);
    assert!(back.truncated && !back.definition_complete);

    // A pin is a name match and a runner-up was rated below the cutoff:
    // dropped, neither is the ranker's pick.
    let corpus = one_function_files(&[("alpha", 10), ("named", 10), ("maybe", 10)]);
    let chunk = |path: &str| corpus.iter().find(|c| c.path == path).unwrap().clone();
    let mut packet = build_packet_limited(
        &corpus,
        &[(chunk("alpha.rs"), 0.9)],
        &[(chunk("named.rs"), 0.0)],
        &[(chunk("maybe.rs"), 0.4)],
        "steps",
        None,
        3,
    );
    assert_eq!(shown_paths(&packet), ["alpha.rs", "named.rs", "maybe.rs"]);
    assert!(packet.results[1].exact_name && packet.results[2].lower_confidence);
    packet.fit_to_budget(serde_json::to_vec(&packet).unwrap().len() * 2 / 5);
    assert_eq!(shown_paths(&packet), ["alpha.rs"]);
    assert!(packet.dropped_picks().is_empty());
}

#[test]
fn a_dropped_match_is_a_stub_when_sent_before_and_stays_out_when_its_lines_are_shown() {
    // Sent in an earlier answer: marked like a shown match, and a stub
    // once it is back.
    let corpus = one_function_files(&[("alpha", 30), ("beta", 30)]);
    let winners: Vec<(Chunk, f64)> = corpus.iter().map(|chunk| (chunk.clone(), 0.9)).collect();
    let mut packet = build_packet(&corpus, &winners, "steps");
    packet.fit_to_budget(serde_json::to_vec(&packet).unwrap().len() * 2 / 3);
    assert_eq!(shown_paths(&packet), ["alpha.rs"]);
    assert_eq!(
        packet.mark_dropped_seen(|excerpt| excerpt.path == "alpha.rs"),
        0
    );
    assert_eq!(
        packet.mark_dropped_seen(|excerpt| excerpt.path == "beta.rs"),
        1
    );
    assert!(packet.put_back(1));
    assert!(packet.results[1].seen && !packet.results[0].seen);
    assert!(
        packet
            .render_text()
            .contains("beta.rs:1-32 (shown in an earlier answer)\n1\tfn beta() {\n"),
        "{}",
        packet.render_text()
    );

    // The first match grew over the dropped one's lines: no line twice.
    let corpus = chunk_text("lib.rs", SECTION);
    let door = corpus
        .iter()
        .find(|chunk| chunk.text.contains("close_door"))
        .unwrap()
        .clone();
    let mut packet = build_packet(
        &corpus,
        &[(section(&corpus, SECTION), 0.9), (door, 0.8)],
        "refresh token",
    );
    packet.fit_to_budget(serde_json::to_vec(&packet).unwrap().len() * 2 / 3);
    assert_eq!(packet.results.len(), 1);
    assert_eq!(packet.dropped_picks(), [1]);
    let spare = packet.spare_lines(0, 0).unwrap();
    // Lines 8-11: short of the dropped match at 13-15.
    let mut near = packet.clone();
    assert!(near.grow(0, &spare[..5]));
    assert_eq!(near.results[0].excerpt.end_line, 11);
    assert!(near.put_back(1));
    assert_eq!(near.results[1].excerpt.start_line, 13);
    // The whole chunk, 1-15.
    assert!(packet.grow(0, &spare));
    assert!(!packet.put_back(1));
    assert_eq!(packet.results.len(), 1);
    assert_eq!(packet.dropped_picks(), [1]);
}

#[test]
fn pins_stand_alone_follow_the_first_winner_and_are_labelled() {
    let source = "export class Server {\n  handle() {\n    return 1;\n  }\n}\n";
    let mut corpus = chunk_text("server.ts", source);
    corpus.extend(chunk_text(
        "other.ts",
        "export function handle() {\n  return 2;\n}\n",
    ));
    corpus.extend(chunk_text(
        "third.ts",
        "export function route() {\n  return 3;\n}\n",
    ));
    let chunk = |path: &str| corpus.iter().find(|c| c.path == path).unwrap().clone();
    let mut preparer = crate::navigation::NavigationPreparer::default();
    let navigation = NavigationIndex::new_shared([(
        "server.ts",
        std::sync::Arc::new(preparer.prepare("server.ts", source)),
    )]);
    let pin = (
        Chunk {
            path: "server.ts".into(),
            start_line: 1,
            end_line: 5,
            text: source.trim_end().into(),
            lexical_score: 0.0,
        },
        0.0,
    );
    // A rejected ranking plus one pin: the pin alone is the answer.
    let packet = build_packet_with_pins(
        &corpus,
        &[],
        std::slice::from_ref(&pin),
        &[],
        "Server class",
        &navigation,
    );
    assert_eq!(packet.results.len(), 1);
    assert!(packet.results[0].exact_name);
    let text = packet.render_text();
    assert!(
        text.starts_with("server.ts:1-5 (whole file, exact name match)\n"),
        "{text}"
    );
    // The ranker's first choice leads; the pin precedes its second choice.
    let packet = build_packet_with_pins(
        &corpus,
        &[(chunk("other.ts"), 0.9), (chunk("third.ts"), 0.8)],
        std::slice::from_ref(&pin),
        &[],
        "handle Server",
        &navigation,
    );
    let shown: Vec<_> = packet
        .results
        .iter()
        .map(|r| (r.excerpt.path.as_str(), r.exact_name))
        .collect();
    assert_eq!(
        shown,
        [
            ("other.ts", false),
            ("server.ts", true),
            ("third.ts", false)
        ]
    );
    // A pin the ranker accepted itself is shown once, without the label.
    let packet = build_packet_with_pins(
        &corpus,
        &[(chunk("server.ts"), 0.9)],
        &[pin],
        &[],
        "Server",
        &navigation,
    );
    assert_eq!(packet.results.len(), 1);
    assert!(!packet.results[0].exact_name);
}

#[test]
fn runners_up_fill_spare_slots_of_a_small_packet_and_are_labelled() {
    let mut corpus = chunk_text(
        "accepted.rs",
        "pub fn parcel_dispatch() {\n    deliver();\n}",
    );
    corpus.extend(chunk_text(
        "close.rs",
        "pub fn parcel_route() {\n    plan();\n}",
    ));
    corpus.extend(chunk_text(
        "second.rs",
        "pub fn parcel_label() {\n    print();\n}",
    ));
    corpus.extend(chunk_text(
        "third.rs",
        "pub fn parcel_weigh() {\n    scale();\n}",
    ));
    let chunk = |path: &str| corpus.iter().find(|c| c.path == path).unwrap().clone();
    let navigation = NavigationIndex::new_shared(std::iter::empty());
    let packet = build_packet_with_runners_up(
        &corpus,
        &[(chunk("accepted.rs"), 0.9)],
        &[
            (chunk("close.rs"), 0.45),
            (chunk("second.rs"), 0.4),
            (chunk("third.rs"), 0.36),
        ],
        "parcel dispatch",
        &navigation,
    );
    let shown: Vec<_> = packet
        .results
        .iter()
        .map(|r| (r.excerpt.path.as_str(), r.lower_confidence))
        .collect();
    assert_eq!(
        shown,
        [
            ("accepted.rs", false),
            ("close.rs", true),
            ("second.rs", true)
        ]
    );
    assert!(!packet.omitted, "nothing was cut for size");
    let text = packet.render_text();
    assert!(text.contains("accepted.rs:1-3 (whole file)\n"), "{text}");
    assert!(
        text.contains("close.rs:1-3 (whole file, possible match)\n"),
        "{text}"
    );
    assert!(!text.contains("omitted"), "{text}");

    // Accepted matches always come first and are never displaced.
    let full = build_packet_with_runners_up(
        &corpus,
        &[
            (chunk("accepted.rs"), 0.9),
            (chunk("second.rs"), 0.8),
            (chunk("third.rs"), 0.7),
        ],
        &[(chunk("close.rs"), 0.45)],
        "parcel dispatch",
        &navigation,
    );
    assert!(full.results.iter().all(|r| !r.lower_confidence));

    // A response that is already large keeps to what was accepted.
    let big = format!(
        "pub fn parcel_dispatch() {{\n{}}}",
        "    deliver_the_parcel_to_its_destination();\n".repeat(200)
    );
    let mut corpus = chunk_text("accepted.rs", &big);
    corpus.extend(chunk_text("close.rs", "pub fn parcel_route() {}"));
    let accepted = corpus[0].clone();
    let close = corpus
        .iter()
        .find(|c| c.path == "close.rs")
        .unwrap()
        .clone();
    let packet = build_packet_with_runners_up(
        &corpus,
        &[(accepted, 0.9)],
        &[(close, 0.45)],
        "parcel dispatch",
        &navigation,
    );
    assert_eq!(packet.results.len(), 1);
}
#[test]
fn more_accepted_matches_than_slots_is_not_reported_as_cut_for_size() {
    let mut corpus = Vec::new();
    for index in 0..5 {
        corpus.extend(chunk_text(
            &format!("parcel{index}.rs"),
            "pub fn parcel_dispatch() {\n    deliver();\n}",
        ));
    }
    let winners: Vec<_> = corpus.iter().map(|chunk| (chunk.clone(), 0.9)).collect();
    let packet = build_packet(&corpus, &winners, "parcel dispatch");
    assert_eq!(packet.results.len(), RESULT_LIMIT);
    assert!(packet.truncated, "more matches exist than are shown");
    assert!(!packet.omitted);
    assert!(!packet.render_text().contains("omitted"));
}
#[test]
fn a_match_in_the_doc_comment_returns_the_function_it_documents() {
    let mut lines = vec![
        "import { isRemoteAllowed } from './remote';".to_owned(),
        "".into(),
        "/**".into(),
        " * Infers the dimensions of a remote image after URL authorization.".into(),
        " */".into(),
        "export function inferRemoteSize(url: string): number {".into(),
    ];
    lines.extend((0..90).map(|line| format!("    step_{line}();")));
    lines.push("    if (!isRemoteAllowed(finalUrl)) throw new Error('blocked');".into());
    lines.push("}".into());
    let source = lines.join("\n");
    let mut corpus = chunk_text(
        "first.ts",
        "export function first(): number {\n    return 1;\n}",
    );
    corpus.extend(chunk_text("probe.ts", &source));
    let documented = corpus
        .iter()
        .find(|chunk| chunk.path == "probe.ts" && chunk.text.contains("Infers the dimensions"))
        .unwrap()
        .clone();
    assert!(documented.start_line < 6, "the chunk begins at the comment");
    let winners = [(corpus[0].clone(), 0.9), (documented, 0.8)];
    let packet = build_packet(
        &corpus,
        &winners,
        "infers dimensions of a remote image URL authorization",
    );
    let excerpt = &packet.results[1].excerpt;
    // The function it documents, beginning with that comment.
    assert_eq!((excerpt.start_line, excerpt.end_line), (3, 98));
    assert!(excerpt.text.starts_with("/**\n * Infers the dimensions"));
    assert!(excerpt.definition_complete && !excerpt.truncated);
    assert!(excerpt.text.contains("isRemoteAllowed(finalUrl)"));

    // Code between the matching line and a later declaration is its own evidence.
    let unrelated = "const remoteImageDimensions = 1;\nconsole.log(remoteImageDimensions);\nexport function other(): number {\n    return 2;\n}";
    let corpus = chunk_text("plain.ts", unrelated);
    let packet = build_packet(
        &corpus,
        &[(corpus[0].clone(), 0.9)],
        "remote image dimensions",
    );
    assert_eq!(packet.results[0].excerpt.start_line, 1);
}
#[test]
fn bounded_signature_fallback_preserves_source_without_inventing_a_span() {
    let source = format!(
        "fn transform(\n{}\n) {{\n    produce_output();\n}}",
        ["    value: u32,"; SIGNATURE_LINES + 1].join("\n")
    );
    let result = packet("worker.rs", &source, "transform");
    let excerpt = &result.results[0].excerpt;
    assert!(excerpt.end_line > excerpt.start_line);
    assert!(excerpt.end_line - excerpt.start_line < PRIMARY_IMPLEMENTATION_LINES);
    assert!(excerpt.text.contains("value: u32"));
    assert!(excerpt.truncated);
    let chunks = chunk_text("worker.rs", &source);
    let refs = chunks.iter().collect::<Vec<_>>();
    let snapshot = Snapshot::new("worker.rs", &refs);
    assert!(snapshot.containing(SIGNATURE_LINES + 4).is_none());
}
#[test]
fn prototypes_and_missing_signature_boundaries_do_not_capture_next_function() {
    let source = "fn pending(\n    values: [u8; 8],\n);\nfn actual() {\n    produce_output();\n}";
    let result = packet("worker.rs", source, "pending");
    let excerpt = &result.results[0].excerpt;
    assert_eq!(excerpt.end_line, 3);
    assert!(!excerpt.text.contains("actual"));
    assert!(!excerpt.truncated);
    let corpus = chunk_text("worker.rs", source);
    let winner = corpus
        .iter()
        .find(|chunk| chunk.text.contains("produce_output"))
        .unwrap();
    let result = build_packet(&corpus, &[(winner.clone(), 1.0)], "produce_output");
    assert_eq!(
        result.results[0].excerpt.symbol.as_ref().unwrap().name,
        "actual"
    );

    let source = "fn pending(\n    values: u32,\nfn actual() {\n    produce_output();\n}";
    let chunks = chunk_text("worker.rs", source);
    let refs = chunks.iter().collect::<Vec<_>>();
    let snapshot = Snapshot::new("worker.rs", &refs);
    assert_eq!(snapshot.declarations[0].end, 1);
    assert!(!snapshot.declarations[0].complete);
    assert_eq!(snapshot.containing(4).unwrap().name, "actual");
}
#[test]
fn python_multiline_signature_includes_its_body() {
    let source = "def transform(\n    value: int,\n    other: str,\n) -> dict[str, int]:\n    produce_output()\n    return {}\ndef unrelated():\n    pass";
    let result = packet("worker.py", source, "transform");
    let excerpt = &result.results[0].excerpt;
    assert_eq!(excerpt.end_line, 6);
    assert!(excerpt.text.contains("produce_output()"));
    assert!(!excerpt.text.contains("unrelated"));
    assert!(!excerpt.truncated);
}
#[test]
fn typescript_structural_return_type_uses_honest_context_fallback() {
    let source = "export function transform(): {\n    value: number;\n} {\n    return { value: 42 };\n}\nfunction unrelated() {}";
    let result = packet("worker.ts", source, "transform");
    let excerpt = &result.results[0].excerpt;
    assert!(excerpt.text.contains("return { value: 42 }"));
    assert!(!excerpt.text.contains("unrelated"));
    assert!(excerpt.truncated);
    let corpus = chunk_text("worker.ts", source);
    let refs = corpus.iter().collect::<Vec<_>>();
    let snapshot = Snapshot::new("worker.ts", &refs);
    assert!(snapshot.containing(4).is_none());
}
#[test]
fn does_not_claim_a_nearby_function_as_parent() {
    let source = "fn old() {}\n\nstatic DATA: &[u8] = &[1, 2, 3];\n";
    let corpus = chunk_text("data.rs", source);
    let winner = Chunk {
        path: "data.rs".into(),
        start_line: 3,
        end_line: 3,
        text: "static DATA: &[u8] = &[1, 2, 3];".into(),
        lexical_score: 1.0,
    };
    let result = build_packet(&corpus, &[(winner, 1.0)], "DATA");
    assert!(result.results[0].excerpt.symbol.is_none());
}
#[test]
fn ambiguous_related_definitions_and_missing_names_are_omitted() {
    let mut corpus = chunk_text(
        "main.rs",
        "fn main() {\n    encode_video();\n    absent();\n}\n",
    );
    let winner = corpus[0].clone();
    corpus.extend(chunk_text(
        "first.rs",
        "pub fn encode_video() {\n    output();\n}\n",
    ));
    corpus.extend(chunk_text("second.rs", "fn encode_video() {}\n"));
    corpus.extend(chunk_text("fake.md", "fn absent() {}\n"));
    let packet = build_packet(&corpus, &[(winner, 1.0)], "video");
    assert!(packet.related.is_empty());
}
#[test]
fn supports_common_languages_and_plain_text_fallback() {
    for (path, source, name) in [
        ("main.py", "async def process():\n    send()\n", "process"),
        (
            "main.go",
            "func (s *Server) Serve() {\n  send()\n}\n",
            "Serve",
        ),
        (
            "main.ts",
            "export const render = () => {\n send();\n};\n",
            "render",
        ),
        (
            "Main.java",
            "public void render() {\n send();\n}\n",
            "render",
        ),
    ] {
        let packet = packet(path, source, "send");
        assert_eq!(
            packet.results[0].excerpt.symbol.as_ref().unwrap().name,
            name,
            "{path}"
        );
    }
    let packet = packet(
        "notes.txt",
        "Header\nimportant fact\nother context\n",
        "important",
    );
    assert!(packet.results[0].excerpt.symbol.is_none());
    assert!(packet.related.is_empty());
    assert!(packet.results[0].excerpt.text.contains("other context"));
    assert!(!packet.truncated);
}
#[test]
fn comments_and_strings_do_not_create_fake_definitions_or_break_braces() {
    let mut corpus = chunk_text("main.py", "def main():\n    target()\n");
    let winner = corpus[0].clone();
    corpus.extend(chunk_text(
        "fake.py",
        "text = \"\"\"\ndef target():\n    pass\n\"\"\"\n",
    ));
    corpus.extend(chunk_text("fake.rs", "/*\nfn target() {}\n*/\n"));
    let packet = build_packet(&corpus, &[(winner, 0.9)], "target");
    assert!(packet.related.is_empty());
    let p = super::tests::packet(
        "real.rs",
        "fn real() {\n let x = \"}\";\n target();\n}\n",
        "target",
    );
    assert_eq!(p.results[0].excerpt.symbol.as_ref().unwrap().name, "real");
}
#[test]
fn budgets_include_utf8_escaping_long_lines_and_prioritize_primary() {
    let mut corpus = Vec::new();
    for path in ["one.txt", "two.txt", "three.txt"] {
        corpus.extend(chunk_text(path, &format!("{}\n", "🦀\"\\\t".repeat(4000))));
    }
    let winners = corpus.iter().map(|c| (c.clone(), 1.0)).collect::<Vec<_>>();
    let mut packet = build_packet(&corpus, &winners, "question");
    assert!(serde_json::to_vec(&packet).unwrap().len() <= PACKET_MAX_BYTES);
    packet.fit_to_budget(6000);
    assert!(serde_json::to_vec(&packet).unwrap().len() <= 6000);
    assert_eq!(packet.results.len(), 1);
    assert_eq!(packet.results[0].excerpt.path, "one.txt");
    assert!(packet.truncated);
    assert!(
        packet
            .results
            .iter()
            .all(|r| r.excerpt.truncated && r.excerpt.start_line == 1 && r.excerpt.end_line == 1)
    );
}
#[test]
fn complete_primary_expands_past_the_source_window_across_languages() {
    for (path, header, body, footer) in [
        (
            "delay.rs",
            "fn delay() {",
            "    record();",
            "    final_branch();\n}",
        ),
        (
            "delay.go",
            "func delay() {",
            "    record()",
            "    final_branch()\n}",
        ),
        (
            "delay.py",
            "def delay():",
            "    record()",
            "    final_branch()",
        ),
        (
            "delay.ts",
            "export function delay(args: {\n    count: number;\n}): DelayResult {",
            "    record();",
            "    return final_branch();\n}",
        ),
    ] {
        let source = format!("{header}\n{}\n{footer}", [body; 78].join("\n"));
        let result = packet(path, &source, "delay");
        assert_eq!(result.results[0].excerpt.text, source, "{path}");
        assert!(!result.results[0].excerpt.truncated, "{path}");
    }
}

#[test]
fn simple_typescript_return_annotations_preserve_complete_bodies() {
    for annotation in [
        "number",
        "Result",
        "Types.Result",
        "Types.\n Result",
        "/* note */ Result",
    ] {
        let source = format!(
            "export function compute(value: number): {annotation} {{\n    return value;\n}}"
        );
        let result = packet("compute.ts", &source, "compute");
        assert_eq!(result.results[0].excerpt.text, source);
        assert!(!result.results[0].excerpt.truncated, "{annotation}");
    }
    for annotation in [
        "{ value: number }",
        "Promise<{ value: number }>",
        "Promise<Result>",
        "T extends X ? Y : Z",
        "value is Result",
        "keyof { value: number }",
        "Foo | Bar",
        "Foo[]",
    ] {
        let source = format!(
            "export function compute(value: number): {annotation} {{\n    return value;\n}}\nfunction other() {{}}"
        );
        let result = packet("compute.ts", &source, "compute");
        assert!(result.results[0].excerpt.truncated, "{annotation}");
        assert!(!result.results[0].excerpt.text.contains("function other"));
    }
}

#[test]
fn budget_preserves_complete_primary_and_discards_orphan_helpers() {
    let source = "fn primary() {\n    shared();\n}";
    let mut corpus = chunk_text("primary.rs", source);
    let first = corpus[0].clone();
    let second = chunk_text(
        "secondary.rs",
        "fn secondary() {\n    shared();\n    secondary_only();\n}",
    );
    let winner = second[0].clone();
    corpus.extend(second);
    let mut result = build_packet(&corpus, &[(first, 1.0), (winner, 0.5)], "primary");
    let primary = result.results[0].clone();
    // Use explicit related provenance to isolate budgeting from resolution.
    let helper = packet("helper.rs", "fn shared() { work(); }", "shared")
        .results
        .remove(0)
        .excerpt;
    for (name, sources) in [
        (
            "shared.rs",
            vec![
                SourceLocation {
                    path: "primary.rs".into(),
                    line: 2,
                },
                SourceLocation {
                    path: "secondary.rs".into(),
                    line: 2,
                },
            ],
        ),
        (
            "secondary_helper.rs",
            vec![SourceLocation {
                path: "secondary.rs".into(),
                line: 3,
            }],
        ),
    ] {
        let mut excerpt = helper.clone();
        excerpt.path = name.into();
        result.related.push(RelatedDefinition {
            excerpt,
            relation: "lexical_definition",
            ambiguous: false,
            candidate_count: 1,
            referenced_from: sources,
            target: None,
            anchor_proof: vec![],
        });
    }
    let mut expected = result.clone();
    expected.results.truncate(1);
    expected.related.truncate(1);
    expected.related[0].referenced_from.truncate(1);
    expected.truncated = true;
    let budget = serde_json::to_vec(&expected).unwrap().len();
    result.fit_to_budget(budget);
    assert_eq!(
        serde_json::to_value(&result).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    let primary_only = ContextPacket {
        results: vec![primary],
        related: vec![],
        truncated: true,
        omitted: true,
        dropped: vec![],
    };
    let budget = serde_json::to_vec(&primary_only).unwrap().len();
    result.fit_to_budget(budget);
    assert_eq!(
        serde_json::to_value(&result).unwrap(),
        serde_json::to_value(&primary_only).unwrap()
    );
    assert_eq!(result.results[0].excerpt.text, source);
    assert!(!result.results[0].excerpt.truncated);
    result.fit_to_budget(budget);
    assert_eq!(serde_json::to_vec(&result).unwrap().len(), budget);
    result.fit_to_budget(44);
    assert!(result.results.is_empty());
    assert!(result.related.is_empty());
    assert!(serde_json::to_vec(&result).unwrap().len() <= 44);
}

#[test]
fn primary_fallback_preserves_ranked_evidence_without_claiming_a_complete_symbol() {
    for path in ["worker.rs", "worker.ts", "worker.py"] {
        let source = format!(
            "    // shipment routing destination selection\n{}\n    return selected_destination;",
            ["    record_step();"; 100].join("\n")
        );
        let winner = Chunk {
            path: path.into(),
            start_line: 101,
            end_line: 100 + source.lines().count(),
            text: source.clone().into(),
            lexical_score: 1.0,
        };
        let packet = build_packet(
            std::slice::from_ref(&winner),
            &[(winner.clone(), 1.0)],
            "shipment routing destination selection",
        );
        let result = &packet.results[0].excerpt;
        assert_eq!(result.start_line, winner.start_line);
        assert_eq!(result.end_line, winner.end_line);
        assert_eq!(result.text, source);
        assert!(result.symbol.is_none());
        assert!(result.truncated);
        assert!(packet.truncated);
    }
}

#[test]
fn unbounded_caller_supplied_winner_keeps_the_focused_fallback() {
    let source = format!(
        "    select_destination();\n{}",
        ["    record_step();"; 300].join("\n")
    );
    let winner = Chunk {
        path: "worker.rs".into(),
        start_line: 1,
        end_line: source.lines().count(),
        text: source.into(),
        lexical_score: 1.0,
    };
    let packet = build_packet(
        std::slice::from_ref(&winner),
        &[(winner.clone(), 1.0)],
        "select destination",
    );
    assert_eq!(
        packet.results[0].excerpt.text.lines().count(),
        EXCERPT_LINES
    );
    assert!(
        packet.results[0]
            .excerpt
            .text
            .contains("select_destination")
    );
    assert!(packet.results[0].excerpt.truncated);
}

#[test]
fn oversized_primary_keeps_focus_and_exact_lines_when_shortened() {
    let source = format!(
        "fn process() {{\n{}\n    important_branch();\n{}\n}}",
        ["    work();"; 100].join("\n"),
        ["    other_work();"; 100].join("\n")
    );
    let corpus = chunk_text("process.rs", &source);
    let winner = corpus
        .iter()
        .find(|chunk| chunk.text.contains("important_branch"))
        .unwrap()
        .clone();
    let mut result = build_packet(&corpus, &[(winner, 1.0)], "important_branch");
    result.fit_to_budget(900);
    let excerpt = &result.results[0].excerpt;
    assert!(excerpt.truncated);
    assert!(excerpt.text.contains("important_branch"));
    assert_eq!(
        excerpt.text,
        source
            .lines()
            .skip(excerpt.start_line - 1)
            .take(excerpt.end_line - excerpt.start_line + 1)
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(serde_json::to_vec(&result).unwrap().len() <= 900);
}

#[test]
fn same_named_implementations_in_different_files_remain_when_they_fit() {
    let mut corpus = chunk_text("first.rs", "fn process() { first(); }");
    corpus.extend(chunk_text("second.rs", "fn process() { second(); }"));
    let winners = corpus
        .iter()
        .cloned()
        .map(|chunk| (chunk, 1.0))
        .collect::<Vec<_>>();
    let result = build_packet(&corpus, &winners, "process");
    assert_eq!(result.results.len(), 2);
    assert!(result.results[0].excerpt.text.contains("first();"));
    assert!(result.results[1].excerpt.text.contains("second();"));
}
#[test]
fn gaps_conflicts_and_missing_winners_do_not_fabricate_source() {
    let mut corpus = chunk_text("one.rs", "fn one() {\n do_work();\n}\n");
    let winner = corpus[0].clone();
    corpus.push(Chunk {
        path: "one.rs".into(),
        start_line: 2,
        end_line: 2,
        text: "different();".into(),
        lexical_score: 0.0,
    });
    let packet = build_packet(&corpus, &[(winner.clone(), 1.0)], "work");
    assert!(packet.results.is_empty());
    assert!(packet.truncated);
    assert!(
        build_packet(&[], &[(winner, 1.0)], "one")
            .results
            .is_empty()
    );
}
#[test]
fn quoted_calls_raw_strings_and_rust_lifetimes_are_not_false_relations() {
    for (path, source) in [
        (
            "main.ts",
            "function real() {\n const x = 'prefix { false_helper() }';\n actual();\n}\n",
        ),
        (
            "main.py",
            "def real():\n    x = 'false_helper()'\n    actual()\n",
        ),
        (
            "main.rs",
            "fn real<'a>(x: &'a str, y: &'_ str) {\n let x = r###\"text \" fn false_helper() {\n } false_helper()\n \"###;\n actual();\n}\n",
        ),
    ] {
        let mut corpus = chunk_text(path, source);
        let winner = corpus[0].clone();
        let (other_path, other_source) = match path.rsplit('.').next().unwrap() {
            "ts" => (
                "other.ts",
                "function false_helper() {}\nfunction actual() {}\n",
            ),
            "py" => (
                "other.py",
                "def false_helper():\n    pass\ndef actual():\n    pass\n",
            ),
            _ => ("other.rs", "fn false_helper() {}\nfn actual() {}\n"),
        };
        corpus.extend(chunk_text(other_path, other_source));
        let packet = build_packet(&corpus, &[(winner, 1.0)], "actual");
        assert_eq!(
            packet.results[0].excerpt.symbol.as_ref().unwrap().name,
            "real",
            "{path}"
        );
        assert_eq!(packet.related.len(), 1, "{path}");
        assert_eq!(
            packet.related[0].excerpt.symbol.as_ref().unwrap().name,
            "actual",
            "{path}"
        );
    }
}
fn related_for_files(files: &[(&str, &str)], question: &str) -> ContextPacket {
    let mut corpus = chunk_text(files[0].0, files[0].1);
    let winner = corpus[0].clone();
    for (path, text) in &files[1..] {
        corpus.extend(chunk_text(path, text));
    }
    build_packet(&corpus, &[(winner, 1.0)], question)
}
#[test]
fn qualified_and_receiver_calls_never_degrade_into_bare_names() {
    for call in [
        "urlencoding::encode()",
        "urlencoding\n :: encode()",
        "client.encode()",
        "client\n .encode()",
        "client->encode()",
        "foreign::nested::encode()",
        "foreign::Type::<T>::encode()",
    ] {
        let source = format!("fn login() {{\n {call};\n}}\n");
        let packet = related_for_files(
            &[
                ("src/auth.rs", &source),
                ("src/graphics.rs", "pub fn encode() {}\n"),
            ],
            "encode",
        );
        assert!(packet.related.is_empty(), "{call}");
    }
    let packet = related_for_files(
        &[
            ("src/auth.rs", "fn login() {\n urlencoding::encode();\n}\n"),
            ("src/urlencoding.rs", "pub fn encode() {}\n"),
        ],
        "encode",
    );
    assert!(
        packet.related.is_empty(),
        "a filename alone is not a local module declaration"
    );
}
#[test]
fn bare_calls_do_not_choose_methods_or_other_languages() {
    for (path, source) in [
        (
            "main.rs",
            "fn main() {\n encode();\n}\nimpl Encoder {\n fn encode() {}\n}\n",
        ),
        (
            "main.py",
            "def main():\n    encode()\nclass Encoder:\n    def encode():\n        pass\n",
        ),
        (
            "main.ts",
            "function main() {\n encode();\n}\nclass Encoder {\n function encode() {}\n}\n",
        ),
    ] {
        let packet = related_for_files(&[(path, source)], "encode");
        assert!(packet.related.is_empty(), "{path}");
    }
    let packet = related_for_files(
        &[
            ("main.py", "def main():\n    encode()\n"),
            ("graphics.rs", "fn encode() {}\n"),
        ],
        "encode",
    );
    assert!(packet.related.is_empty());
}
#[test]
fn local_bindings_and_parameters_block_free_function_expansion() {
    for source in [
        "fn main(encode: fn()) {\n encode();\n}\n",
        "fn main() {\n let encode = callback;\n encode();\n}\n",
        "fn main() {\n let (encode, other) = callbacks;\n encode();\n}\n",
    ] {
        let packet = related_for_files(
            &[("main.rs", source), ("encode.rs", "fn encode() {}\n")],
            "encode",
        );
        assert!(packet.related.is_empty(), "{source}");
    }
}
#[test]
fn explicit_rust_paths_and_simple_import_aliases_select_only_their_module() {
    for source in [
        "fn main() {\n crate::encoding::encode();\n}\n",
        "mod encoding;\nfn main() {\n encoding::encode();\n}\n",
        "use crate::encoding::encode;\nfn main() {\n encode();\n}\n",
        "use crate::encoding::encode as write;\nfn main() {\n write();\n}\n",
        "use crate::encoding as codec;\nfn main() {\n codec::encode();\n}\n",
    ] {
        let packet = related_for_files(
            &[
                ("src/main.rs", source),
                ("src/encoding.rs", "pub fn encode() {}\n"),
                ("src/graphics.rs", "pub fn encode() {}\n"),
            ],
            "encode",
        );
        assert_eq!(packet.related.len(), 1, "{source}");
        assert_eq!(
            packet.related[0].excerpt.path, "src/encoding.rs",
            "{source}"
        );
        assert!(!packet.related[0].ambiguous);
        assert_eq!(packet.related[0].candidate_count, 1);
    }
}
#[test]
fn parent_module_import_retains_export_helper_and_same_file_function() {
    let source = "use super::overlay::run_overlay_only_export;\nfn run_export_job() {\n run_overlay_only_export();\n probe_source_video();\n}\n\nfn probe_source_video() {}\n";
    let mut corpus = chunk_text("src/export/job.rs", source);
    let winner = corpus
        .iter()
        .find(|chunk| chunk.text.contains("fn run_export_job"))
        .unwrap()
        .clone();
    corpus.extend(chunk_text(
        "src/export/overlay.rs",
        "pub fn run_overlay_only_export() {}\n",
    ));
    corpus.extend(chunk_text("src/other.rs", "fn probe_source_video() {}\n"));
    let packet = build_packet(&corpus, &[(winner, 1.0)], "run_export_job");
    // The short same-file helper it calls directly follows it, so it comes
    // with the match instead of taking a supporting slot.
    let primary = &packet.results[0].excerpt;
    assert_eq!((primary.start_line, primary.end_line), (2, 7));
    assert_eq!(primary.definitions, 2);
    assert!(primary.text.ends_with("fn probe_source_video() {}"));
    assert_eq!(packet.related.len(), 1);
    assert_eq!(packet.related[0].excerpt.path, "src/export/overlay.rs");
}
#[test]
fn uncertain_imports_do_not_fall_back_to_unrelated_free_functions() {
    for source in [
        "use external::encode;\nfn main() {\n encode();\n}\n",
        "use external::{encode};\nfn main() {\n encode();\n}\n",
        "use external::*;\nfn main() {\n encode();\n}\n",
    ] {
        let packet = related_for_files(
            &[("main.rs", source), ("graphics.rs", "fn encode() {}\n")],
            "encode",
        );
        assert!(packet.related.is_empty(), "{source}");
    }
}
#[test]
fn same_file_sibling_modules_need_an_explicit_path() {
    for (call, expected) in [("encode()", 0), ("crate::graphics::encode()", 1)] {
        let source =
            format!("mod graphics {{\n pub fn encode() {{}}\n}}\nfn main() {{\n {call};\n}}\n");
        let corpus = chunk_text("src/main.rs", &source);
        let winner = corpus
            .iter()
            .find(|chunk| chunk.text.contains("fn main"))
            .unwrap()
            .clone();
        let packet = build_packet(&corpus, &[(winner, 1.0)], "main");
        assert_eq!(packet.related.len(), expected, "{call}");
    }
}
#[test]
fn multiline_imports_wildcards_and_global_bindings_block_external_names() {
    for (path, source, helper_path, helper) in [
        (
            "main.ts",
            "import {\n encode\n} from 'external';\nfunction main() {\n encode();\n}\n",
            "local.ts",
            "function encode() {}\n",
        ),
        (
            "main.ts",
            "const encode = require('external');\nfunction main() {\n encode();\n}\n",
            "local.ts",
            "function encode() {}\n",
        ),
        (
            "main.py",
            "from external import (\n    encode\n)\ndef main():\n    encode()\n",
            "local.py",
            "def encode():\n    pass\n",
        ),
        (
            "main.py",
            "from external import *\ndef main():\n    encode()\n",
            "local.py",
            "def encode():\n    pass\n",
        ),
        (
            "main.py",
            "encode = external()\ndef main():\n    encode()\n",
            "local.py",
            "def encode():\n    pass\n",
        ),
    ] {
        let packet = related_for_files(&[(path, source), (helper_path, helper)], "main");
        assert!(packet.related.is_empty(), "{source}");
    }
}
#[test]
fn same_file_arrow_function_is_still_eligible() {
    let corpus = chunk_text(
        "main.ts",
        "const encode = () => {\n return 1;\n};\nfunction main() {\n encode();\n}\n",
    );
    let winner = corpus
        .iter()
        .find(|chunk| chunk.text.contains("function main"))
        .unwrap()
        .clone();
    let packet = build_packet(&corpus, &[(winner, 1.0)], "main");
    assert_eq!(packet.related.len(), 1);
    assert_eq!(
        packet.related[0].excerpt.symbol.as_ref().unwrap().name,
        "encode"
    );
}
#[test]
fn query_matching_references_outrank_incidental_helpers() {
    let mut corpus = chunk_text(
        "main.rs",
        "fn export() {\n initialize();\n log_state();\n encode_video();\n}\n",
    );
    let winner = corpus[0].clone();
    for name in ["initialize", "log_state", "encode_video"] {
        corpus.extend(chunk_text(
            &format!("{name}.rs"),
            &format!("fn {name}() {{}}\n"),
        ));
    }
    let packet = build_packet(&corpus, &[(winner, 1.0)], "video encoding");
    assert_eq!(packet.related.len(), 2);
    assert_eq!(
        packet.related[0].excerpt.symbol.as_ref().unwrap().name,
        "encode_video"
    );
}
