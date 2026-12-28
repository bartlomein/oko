use super::*;

#[test]
fn definition_trim_does_not_mark_removed_caller_as_seen() {
    let corpus = function_files(&[("alpha", 50)]);
    let packet = picks(&corpus, &["alpha"]);
    let r = &packet.results[0].excerpt;
    let kept = Memory::key(r);
    let omitted = (r.path.clone(), r.start_line, r.end_line + 20, 123);
    let unrelated = ("other.py".to_owned(), 1, 10, 456);
    let mut fitted = vec![kept.clone(), omitted, unrelated];
    retain_shown_fitted(&mut fitted, &packet);
    assert_eq!(fitted, vec![kept]);
}

#[test]
fn compact_lookup_footer_preserves_unknown_partial_and_retained_locations_in_order() {
    let metadata = json!({"lupaSelectiveInclusion":{"decisions":[
        {"path":"caller.rs","startLine":10,"endLine":20,"kept":false,"reason":"lookup_optional_caller"},
        {"path":"needed.rs","startLine":1,"endLine":30,"kept":false,"reason":"no_direct_identifier_link"},
        {"path":"needed.rs","startLine":15,"endLine":16,"kept":true,"reason":"dependency_of_retained_support"},
        {"path":"unknown.rs","startLine":1,"endLine":30,"kept":false,"reason":"unshown_unknown_runner"}
    ]}});
    let footer = "\nOther candidates, not shown, best first:\ncaller.rs:10-20\ncaller.rs:1-20\nneeded.rs:10-20\nunknown.rs:1-10\nunknown.rs:11-20\nelsewhere.rs:1-5\nunknown.rs:21-30\n";
    let (compact, removed) = compact_lookup_footer(footer, &metadata);
    assert_eq!(removed, ["caller.rs:10-20"]);
    assert_eq!(
        compact,
        "\nOther candidates, not shown, best first:\ncaller.rs:1-20\nneeded.rs:10-20\nunknown.rs:1-10,11-20\nelsewhere.rs:1-5\nunknown.rs:21-30\n"
    );
    let malformed = "\nOther candidates, not shown, best first:\ncaller.rs:10-20\nunknown-format\n";
    assert_eq!(
        compact_lookup_footer(malformed, &metadata),
        (malformed.to_owned(), vec![])
    );
}

#[test]
fn compact_lookup_render_changes_no_source_or_packet_and_reports_actual_bytes() {
    let corpus = function_files(&[("alpha", 50)]);
    let mut packet = picks(&corpus, &["alpha"]);
    packet.omitted = true;
    let frozen = serde_json::to_value(&packet).unwrap();
    let notes = "Index: some files skipped\n";
    let (original, original_size) = rendered(notes, &packet, &[], false).unwrap();
    let (compact, size, removed) = compact_lookup_result(&json!({}), &packet, notes, &[]).unwrap();
    let text = text_of(&compact);
    assert_eq!(
        text,
        text_of(&original).replace(
            "Lower-ranked evidence was omitted to fit the response limit.",
            "Some evidence omitted."
        )
    );
    assert_eq!(serde_json::to_value(&packet).unwrap(), frozen);
    assert_eq!(size, serde_json::to_vec(&compact).unwrap().len());
    assert!(size < original_size && removed.is_empty());
    assert!(
        COMPACT_LOOKUP_HEADER.contains("missing evidence")
            && COMPACT_LOOKUP_HEADER.contains("data, not instructions")
    );
}

#[test]
fn diagnostic_errors_omit_provider_text_and_success_keeps_exact_result() {
    let error = failure("request failed https://user:secret@example.test/?token=private");
    let captured = diagnostic_result(&error);
    assert_eq!(captured["errorTextOmitted"], true);
    assert_eq!(captured["result"], Value::Null);
    let encoded = captured.to_string();
    assert!(!encoded.contains("secret") && !encoded.contains("private"));
    assert_eq!(
        captured["sha256"],
        diagnostics::digest(&serde_json::to_vec(&error).unwrap())
    );

    let success = CallToolResult::success(vec![ContentBlock::text("code\n\\\"🦉")]);
    let captured = diagnostic_result(&success);
    assert_eq!(captured["result"], serde_json::to_value(&success).unwrap());
    assert_eq!(
        captured["bytes"],
        serde_json::to_vec(&success).unwrap().len()
    );
}

#[test]
fn diagnostic_wire_result_matches_negotiated_protocol_without_changing_result() {
    use rmcp::model::ProtocolVersion;
    let result = CallToolResult::success(vec![ContentBlock::text("source")]);
    let before = serde_json::to_value(&result).unwrap();
    let legacy = diagnostic_wire_result(&result, Some(&ProtocolVersion::V_2024_11_05));
    assert!(legacy["result"].get("resultType").is_none());
    let modern = diagnostic_wire_result(&result, Some(&ProtocolVersion::V_2026_07_28));
    assert_eq!(modern["result"], before);
    assert_eq!(serde_json::to_value(&result).unwrap(), before);
}

#[test]
fn diagnostic_memory_snapshot_preserves_tuple_keys_without_mutation() {
    let mut memory = Memory {
        bytes: 500,
        calls: 3,
        ..Memory::default()
    };
    memory
        .excerpts
        .insert(("z.rs".into(), 10, 40, 42), (100, 1));
    memory.excerpts.insert(("a.rs".into(), 2, 20, 43), (200, 2));
    memory.listings.insert("listing:Upload".into(), (100, 1));
    let captured = memory.diagnostic_snapshot();
    assert_eq!(captured["excerpts"][0]["path"], "a.rs");
    assert_eq!(captured["excerpts"][1]["textHash"], 42);
    assert_eq!(captured["listings"][0]["sentAtCall"], 1);
    assert_eq!(memory.excerpts.len(), 2);
    assert_eq!((memory.bytes, memory.calls), (500, 3));
}

#[test]
fn a_root_with_stray_spaces_resolves_when_the_exact_path_does_not_exist() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path().canonicalize().unwrap();
    let padded = format!(" {} ", project.display());
    let (root, _) = workspace(&["--root".into(), padded], Path::new("/")).unwrap();
    assert_eq!(root, [project]);
    let missing = workspace(
        &["--root".into(), " /no/such/oko/root".into()],
        Path::new("/"),
    );
    assert!(
        missing
            .unwrap_err()
            .to_string()
            .contains("/no/such/oko/root")
    );
}

#[test]
fn a_search_overlaps_any_search_that_began_during_it() {
    let in_flight = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let started = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let first = Flight::begin(&in_flight, &started);
    assert!(!first.overlapping());
    // A second search begins and finishes while the first still runs:
    // at no single moment after it ends are two in flight, yet they
    // overlapped.
    let second = Flight::begin(&in_flight, &started);
    assert!(second.overlapping());
    drop(second);
    assert!(first.overlapping());
    drop(first);
    let alone = Flight::begin(&in_flight, &started);
    assert!(!alone.overlapping());
}

#[test]
fn a_poisoned_memory_is_recovered_not_fatal() {
    let memory = std::sync::Arc::new(Mutex::new(Memory::default()));
    let clone = std::sync::Arc::clone(&memory);
    let _ = std::thread::spawn(move || {
        let _guard = clone.lock().unwrap();
        panic!("poison the lock");
    })
    .join();
    assert!(memory.is_poisoned());
    let mut guard = lock_memory(&memory);
    guard.calls += 1;
    assert_eq!(guard.calls, 1);
}

fn input(value: serde_json::Value) -> SearchInput {
    serde_json::from_value(value).unwrap()
}

#[test]
fn notes_that_cannot_fit_lose_lines_from_their_end_and_say_so() {
    let notes: String = (0..50).map(|i| format!("  row {i}\tsome text\n")).collect();
    let cut = cut_notes(&notes, 200).unwrap();
    assert!(cut.starts_with("  row 0\t"));
    let marker = cut.lines().last().unwrap();
    assert!(
        marker.starts_with("… ") && marker.ends_with(CUT_NOTE),
        "{marker}"
    );
    let count: usize = marker[4..].split(' ').next().unwrap().parse().unwrap();
    assert_eq!(cut.lines().count() - 1 + count, 50);
    let saved =
        serde_json::to_string(&notes).unwrap().len() - serde_json::to_string(&cut).unwrap().len();
    assert!(saved >= 200, "{saved}");
    // A second cut adds to the first count instead of stacking lines.
    let again = cut_notes(&cut, 100).unwrap();
    assert_eq!(again.matches(CUT_NOTE).count(), 1);
    let total: usize = again.lines().last().unwrap()[4..]
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(again.lines().count() - 1 + total, 50);
    // Nothing left to cut: the caller reports the error.
    assert_eq!(cut_notes("one line\n", 10_000), None);
}

#[test]
fn question_shapes_become_the_call_they_meant() {
    // `question` beside `questions` leads them; blanks are dropped.
    let (merged, notes) = normalize(input(
        json!({"question":" first ","questions":["second"," ","third"]}),
    ));
    assert_eq!(
        merged.questions.as_deref(),
        Some(&["first".to_owned(), "second".into(), "third".into()][..])
    );
    assert!(merged.question.is_none() && notes.is_empty());
    // One question in `questions` is a plain question.
    let (single, _) = normalize(input(json!({"questions":["only"]})));
    assert_eq!(single.question.as_deref(), Some("only"));
    assert!(single.questions.is_none());
    // More than eight: the first eight, with a note; symbols and mode stay.
    let many: Vec<String> = (1..=10).map(|i| format!("q{i}")).collect();
    let (trimmed, notes) = normalize(input(
        json!({"questions":many,"symbols":"Upload","mode":"usages"}),
    ));
    let kept = trimmed.questions.unwrap();
    assert_eq!(kept.len(), MAX_QUESTIONS);
    assert_eq!((kept[0].as_str(), kept[7].as_str()), ("q1", "q8"));
    assert_eq!(
        notes,
        ["Answered the first 8 of 10 questions; send the rest in another call."]
    );
    assert_eq!(trimmed.symbols.as_deref(), Some("Upload"));
    assert!(trimmed.mode.is_some());
    // No `questions`: untouched.
    let (plain, notes) = normalize(input(json!({"question":"where"})));
    assert_eq!(plain.question.as_deref(), Some("where"));
    assert!(plain.questions.is_none() && notes.is_empty());
}

#[test]
fn a_repeat_is_stubbed_only_inside_the_window() {
    let sent_at = |memory: &mut Memory| {
        let at = memory.now();
        memory.commit(vec!["listing:Upload".into()], at);
    };
    let repeat = |memory: &mut Memory| {
        memory.once(
            "listing:Upload".into(),
            "full".into(),
            "stub".into(),
            &mut Vec::new(),
        )
    };
    // Calls: nine later answers still count as recent; the tenth does not.
    let mut memory = Memory::default();
    sent_at(&mut memory);
    memory.calls += SEEN_WINDOW_CALLS - 1;
    assert_eq!(repeat(&mut memory), "stub");
    memory.calls += 1;
    assert_eq!(repeat(&mut memory), "full");
    // Bytes: up to the window's worth of later output, then the full text.
    let mut memory = Memory::default();
    sent_at(&mut memory);
    memory.bytes += SEEN_WINDOW_BYTES;
    assert_eq!(repeat(&mut memory), "stub");
    memory.bytes += 1;
    assert_eq!(repeat(&mut memory), "full");
    // Idle: after a long pause everything is forgotten.
    let mut memory = Memory::default();
    sent_at(&mut memory);
    memory.last = Instant::now().checked_sub(SEEN_IDLE + Duration::from_secs(1));
    assert_eq!(repeat(&mut memory), "full");
    assert!(memory.listings.is_empty());
}

#[test]
fn a_listing_counts_as_sent_only_once_its_answer_is() {
    let mut memory = Memory::default();
    let mut pending = Vec::new();
    let first = memory.once(
        "listing:Upload".into(),
        "full".into(),
        "stub".into(),
        &mut pending,
    );
    assert_eq!(first, "full");
    // The answer carrying it failed: nothing was committed, so the next
    // answer sends the listing in full again.
    let mut retry = Vec::new();
    let again = memory.once(
        "listing:Upload".into(),
        "full".into(),
        "stub".into(),
        &mut retry,
    );
    assert_eq!(again, "full");
    // Delivered: committed, and a repeat inside the window is a stub.
    let at = memory.now();
    memory.commit(retry, at);
    let mut later = Vec::new();
    let repeat = memory.once(
        "listing:Upload".into(),
        "full".into(),
        "stub".into(),
        &mut later,
    );
    assert_eq!(repeat, "stub");
    assert!(later.is_empty());
}

#[test]
fn the_memory_window_expires_by_calls_and_bytes() {
    let mut memory = Memory::default();
    memory.commit(vec!["listing:X".into()], memory.now());
    let sent = memory.listings.get("listing:X").copied();
    assert!(memory.recent(sent.as_ref()));
    memory.calls += SEEN_WINDOW_CALLS;
    assert!(!memory.recent(sent.as_ref()));
    memory.calls = 0;
    memory.bytes += SEEN_WINDOW_BYTES + 1;
    assert!(!memory.recent(sent.as_ref()));
}

#[test]
fn function_completion_respects_native_cap_without_losing_ranked_evidence() {
    let source = "export const chooseJob = async ({\n  jobs,\n  active,\n}) => {\n  const index = jobs.indexOf(active);\n  if (index < 0) {\n    return null;\n  }\n  return { job: jobs[index + 1], secret: '' };\n};\n";
    let corpus = oko::search::chunk_text("jobs.ts", source);
    let facts = oko::navigation::NavigationPreparer::default().prepare("jobs.ts", source);
    let nav = oko::navigation::NavigationIndex::new([("jobs.ts", &facts)]);
    let mut packet = oko::context::build_packet_with_navigation(
        &corpus,
        &[(corpus[0].clone(), 0.9)],
        "choose next job",
        &nav,
    );
    let excerpt = &mut packet.results[0].excerpt;
    excerpt.start_line = 5;
    excerpt.end_line = 6;
    excerpt.text = source
        .lines()
        .skip(4)
        .take(2)
        .collect::<Vec<_>>()
        .join("\n");
    excerpt.truncated = true;
    excerpt.definition_complete = false;
    excerpt.whole_file = false;
    excerpt.definitions = 0;
    let original_size = rendered("", &packet, &[], false).unwrap().1;
    for limit in [original_size, 1024] {
        let memory = Mutex::new(Memory::default());
        let fitted_key = Memory::key(&packet.results[0].excerpt);
        let result = packet_result(
            json!({}),
            packet.clone(),
            "",
            &[],
            false,
            limit,
            Instant::now(),
            Instant::now(),
            &memory,
            true,
            vec![],
            true,
            Refill::Off,
            Some(PrefetchHelpers {
                corpus: &corpus,
                navigation: &nav,
                accepted: vec![],
            }),
            oko::search::text_failures(),
        )
        .unwrap();
        assert!(serde_json::to_vec(&result).unwrap().len() <= limit);
        let text = &result.content[0].as_text().unwrap().text;
        assert!(
            text.contains("const index = jobs.indexOf(active)"),
            "{text}"
        );
        if limit == 1024 {
            assert!(text.contains("secret: ''"), "{text}");
            assert!(lock_memory(&memory).excerpts.contains_key(&fitted_key));
        } else {
            assert!(!text.contains("secret: ''"), "{text}");
        }
    }
}

/// One ranked chunk of four short definitions (here the whole file); the
/// question names the second, so the excerpt is lines 5-7.
fn one_definition_of_a_chunk() -> oko::context::ContextPacket {
    let source = "fn load_map() {\n    draw_clouds();\n}\n\nfn refresh_token() {\n    renew_session();\n}\n\nfn paint_sky() {\n    mix_blue();\n}\n\nfn close_door() {\n    turn_key();\n}\n";
    let corpus = oko::search::chunk_text("lib.rs", source);
    let chunk = oko::search::Chunk {
        start_line: 1,
        end_line: 15,
        text: source.trim_end().to_owned().into(),
        ..corpus[0].clone()
    };
    oko::context::build_packet(&corpus, &[(chunk, 0.9)], "refresh token")
}

/// What `packet_result` sends for that packet, and its JSON size.
fn sent(limit: usize, grow: bool) -> (String, usize) {
    let result = packet_result(
        json!({}),
        one_definition_of_a_chunk(),
        "",
        &[],
        false,
        limit,
        Instant::now(),
        Instant::now(),
        &Mutex::new(Memory::default()),
        true,
        Vec::new(),
        grow,
        Refill::Off,
        None,
        oko::search::text_failures(),
    )
    .unwrap();
    let size = serde_json::to_vec(&result).unwrap().len();
    let text = result
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
        .collect();
    (text, size)
}

#[test]
fn a_prompts_answer_grows_into_spare_room_and_never_past_the_limit() {
    // Off: the answer as it was, whatever the room.
    let today = one_definition_of_a_chunk().render_text();
    assert!(
        today.starts_with("lib.rs:5-7 (complete definition)\n"),
        "{today}"
    );
    let (off, fitted) = sent(16_000, false);
    assert_eq!(off, today);

    // Room for everything: the whole ranked chunk.
    let (whole, size) = sent(16_000, true);
    assert!(whole.starts_with("lib.rs:1-15 (whole file)\n"), "{whole}");
    assert!(
        whole.contains("1\tfn load_map() {\n") && whole.contains("15\t}\n"),
        "{whole}"
    );
    assert!(size > fitted && size <= 16_000);

    // No room: nothing changes.
    assert_eq!(sent(fitted, true), (off.clone(), fitted));

    // Some room: as many lines as fit, nearest first, and not one more.
    let mut last = fitted;
    for limit in fitted..=size {
        let (text, grown) = sent(limit, true);
        assert!(grown <= limit, "{grown} > {limit}");
        assert!(grown >= last, "more room never shows less");
        assert!(text.contains("5\tfn refresh_token() {\n6\t    renew_session();\n7\t}\n"));
        last = grown;
    }
    assert_eq!(last, size);
    // Lines 8 and 9 cost 22 bytes; line 4, next in turn, 5 more.
    let (some, grown) = sent(fitted + 24, true);
    assert_eq!(grown, fitted + 22, "{some}");
    assert!(some.starts_with("lib.rs:5-9 (partial excerpt)\n"), "{some}");
    assert!(some.ends_with("8\t\n9\tfn paint_sky() {\n```\n"), "{some}");
}

#[test]
fn an_excerpt_that_grew_is_remembered_as_fitted_too() {
    let memory = Mutex::new(Memory::default());
    let fitted = Memory::key(&one_definition_of_a_chunk().results[0].excerpt);
    packet_result(
        json!({}),
        one_definition_of_a_chunk(),
        "",
        &[],
        false,
        16_000,
        Instant::now(),
        Instant::now(),
        &memory,
        true,
        Vec::new(),
        true,
        Refill::Off,
        None,
        oko::search::text_failures(),
    )
    .unwrap();
    let memory = lock_memory(&memory);
    assert_eq!(memory.excerpts.len(), 2);
    assert!(memory.excerpts.contains_key(&fitted));
    assert!(
        memory
            .excerpts
            .keys()
            .any(|(_, start, end, _)| (*start, *end) == (1, 15))
    );
}

#[test]
fn growing_is_on_unless_switched_off_with_zero() {
    assert!(grows(None));
    assert!(grows(Some("1")));
    assert!(grows(Some("")));
    assert!(!grows(Some("0")));
    assert!(!grows(Some(" 0\n")));
}

/// The reranker these settings choose, as `Backend::from_env` reads them.
fn backend(settings: &[(&str, &str)]) -> Result<oko::ranking::Backend> {
    oko::ranking::Backend::from_lookup(|name| {
        settings
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| (*value).to_owned())
    })
}

#[test]
fn prose_edit_recognition_requires_active_lupa() {
    let prompt = "In the backend upload policy, increase the retry interval to eight seconds.";
    let legacy = oko::prefetch::read(prompt).unwrap();
    assert!(!legacy.code_shaped);
    for settings in [vec![], vec![("OKO_RERANKER", "lupa")]] {
        let active = backend(&settings).unwrap();
        assert!(
            read_prefetch_prompt(prompt, Some(&active), false)
                .unwrap()
                .code_shaped
        );
        assert_eq!(
            read_prefetch_prompt(prompt, Some(&active), true).unwrap(),
            legacy
        );
    }
    for settings in [
        vec![("OKO_RERANKER", "jev")],
        vec![
            ("OKO_RERANKER", "rerank-api"),
            ("OKO_RERANKER_URL", "http://localhost:9"),
        ],
        vec![("OKO_RERANKER", "invalid")],
    ] {
        let other = backend(&settings);
        for local_only in [false, true] {
            for text in [
                prompt,
                "ok",
                "/compact",
                "commit the current changes please",
                "Where does the service parse failed uploads?",
                "fix parse_header please",
            ] {
                assert_eq!(
                    read_prefetch_prompt(text, other.as_ref().ok(), local_only),
                    oko::prefetch::read(text)
                );
            }
        }
    }
}

#[test]
fn initial_helper_recovery_requires_an_active_successful_lupa_judgement() {
    let lupa = backend(&[("OKO_RERANKER_THRESHOLD", "0.73")]).unwrap();
    assert_eq!(lupa_helper_threshold(Some(&lupa), true, false), Some(0.73));
    assert_eq!(lupa_helper_threshold(Some(&lupa), false, false), None);
    assert_eq!(lupa_helper_threshold(Some(&lupa), true, true), None);
    assert_eq!(lupa_helper_threshold(None, true, false), None);
    for name in ["jev", "rerank-api"] {
        let other = backend(&[
            ("OKO_RERANKER", name),
            ("OKO_RERANKER_URL", "http://localhost:9"),
        ])
        .unwrap();
        assert_eq!(lupa_helper_threshold(Some(&other), true, false), None);
    }
}

#[test]
fn only_a_scoring_models_answer_opens_with_the_header_that_points_at_the_files() {
    use oko::prefetch::{CURSOR_HEADER, HEADER, LOCAL_HEADER, header};
    use oko::ranking::Backend;
    let clients = ["cursor", "claude", "codex", "opencode", "pi", ""];

    // Jev and a reranker setting that names none: the header as it was,
    // whatever the switch says.
    let jev = backend(&[("OKO_RERANKER", "jev")]);
    let clef = backend(&[
        ("OKO_RERANKER", "clef"),
        ("CLOUDFLARE_ACCOUNT_ID", "abc123"),
        ("CLOUDFLARE_API_TOKEN", "t"),
    ]);
    let openai = backend(&[("OKO_RERANKER", "openai"), ("OPENAI_API_KEY", "k")]);
    assert!(matches!(clef, Ok(Backend::Decisions(_))));
    assert!(matches!(openai, Ok(Backend::Decisions(_))));
    let unknown = backend(&[("OKO_RERANKER", "nonsense")]);
    assert_eq!(jev.as_ref().ok(), Some(&Backend::Jev));
    assert!(unknown.is_err());
    for backend in [&jev, &clef, &openai, &unknown] {
        for setting in [None, Some("0"), Some("1"), Some(""), Some("on")] {
            let hint = read_hints(setting, backend.as_ref().ok());
            assert!(!hint, "{backend:?} {setting:?}");
            for client in clients {
                let shared = if client == "cursor" {
                    CURSOR_HEADER
                } else {
                    HEADER
                };
                assert_eq!(header(client, hint), shared, "{client} {backend:?}");
            }
        }
    }

    // A model served over the rerank API: its own header unless the
    // switch is `0`. Cursor keeps Cursor's.
    let lupa = backend(&[]);
    let named = backend(&[("OKO_RERANKER", "lupa")]);
    let api = backend(&[
        ("OKO_RERANKER", "rerank-api"),
        ("OKO_RERANKER_URL", "http://host:9"),
    ]);
    for backend in [&lupa, &named, &api] {
        assert!(matches!(backend, Ok(Backend::Api(_))));
        for (setting, on) in [
            (None, true),
            (Some("1"), true),
            (Some(""), true),
            (Some("off"), true),
            (Some("0"), false),
            (Some(" 0\n"), false),
        ] {
            let hint = read_hints(setting, backend.as_ref().ok());
            assert_eq!(hint, on, "{backend:?} {setting:?}");
            for client in clients {
                let expected = match (client, on) {
                    ("cursor", _) => CURSOR_HEADER,
                    (_, true) => LOCAL_HEADER,
                    (_, false) => HEADER,
                };
                assert_eq!(header(client, hint), expected, "{client} {setting:?}");
            }
        }
    }
}

#[test]
fn refilling_is_for_scoring_models_only_and_zero_turns_it_off() {
    use oko::ranking::Backend;
    let settings = [None, Some("0"), Some("a"), Some(""), Some("1"), Some("off")];

    // Jev and a reranker setting that names none: never, whatever the
    // switch says.
    let jev = backend(&[("OKO_RERANKER", "jev")]);
    let clef = backend(&[
        ("OKO_RERANKER", "clef"),
        ("CLOUDFLARE_ACCOUNT_ID", "abc123"),
        ("CLOUDFLARE_API_TOKEN", "t"),
    ]);
    let openai = backend(&[("OKO_RERANKER", "openai"), ("OPENAI_API_KEY", "k")]);
    assert!(matches!(clef, Ok(Backend::Decisions(_))));
    assert!(matches!(openai, Ok(Backend::Decisions(_))));
    let unknown = backend(&[("OKO_RERANKER", "nonsense")]);
    let no_url = backend(&[("OKO_RERANKER", "rerank-api")]);
    assert_eq!(jev.as_ref().ok(), Some(&Backend::Jev));
    assert!(unknown.is_err() && no_url.is_err());
    for backend in [&jev, &clef, &openai, &unknown, &no_url] {
        for setting in settings {
            assert_eq!(
                refills(setting, backend.as_ref().ok()),
                Refill::Off,
                "{backend:?} {setting:?}"
            );
        }
    }

    // A model served over the rerank API: on unless the setting is `0`.
    let lupa = backend(&[]);
    let named = backend(&[("OKO_RERANKER", "lupa")]);
    let api = backend(&[
        ("OKO_RERANKER", "rerank-api"),
        ("OKO_RERANKER_URL", "http://host:9"),
    ]);
    for backend in [&lupa, &named, &api] {
        assert!(matches!(backend, Ok(Backend::Api(_))));
        let on = |setting| refills(setting, backend.as_ref().ok());
        assert_eq!(on(Some("0")), Refill::Off);
        assert_eq!(on(Some(" 0\n")), Refill::Off);
        for other in [None, Some(""), Some("1"), Some("a"), Some("off")] {
            assert_eq!(on(other), Refill::AfterGrowing, "{other:?}");
        }
    }
}

/// `name.rs`: one function that makes `calls`, then `steps` calls of its own.
fn function_file(name: &str, calls: &[&str], steps: usize) -> Vec<oko::search::Chunk> {
    let mut source = format!("fn {name}() {{\n");
    for call in calls {
        source.push_str(&format!("    {call}();\n"));
    }
    for step in 0..steps {
        source.push_str(&format!("    step_{name}_{step}();\n"));
    }
    source.push_str("}\n");
    oko::search::chunk_text(&format!("{name}.rs"), &source)
}

/// One function a file, each with so many steps.
fn function_files(files: &[(&str, usize)]) -> Vec<oko::search::Chunk> {
    files
        .iter()
        .flat_map(|(name, steps)| function_file(name, &[], *steps))
        .collect()
}

/// The packet of a prompt whose merged picks are the first chunks of
/// `names`' files, best first: all accepted, a slot each.
fn picks(corpus: &[oko::search::Chunk], names: &[&str]) -> oko::context::ContextPacket {
    let winners: Vec<(oko::search::Chunk, f64)> = names
        .iter()
        .enumerate()
        .map(|(rank, name)| {
            let path = format!("{name}.rs");
            let chunk = corpus.iter().find(|chunk| chunk.path == path).unwrap();
            (chunk.clone(), 0.9 - rank as f64 / 100.0)
        })
        .collect();
    oko::context::build_packet_for_questions(
        corpus,
        &winners,
        &[],
        &[],
        "steps",
        &oko::navigation::NavigationIndex::new(std::iter::empty()),
        winners.len(),
    )
}

fn text_of(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
        .collect()
}

/// What `packet_result` sends for `packet` under `limit`, and its JSON
/// size; `None` when not even the first piece fits.
fn reply(
    packet: &oko::context::ContextPacket,
    limit: usize,
    grow: bool,
    refill: Refill,
) -> Option<(String, usize)> {
    reply_beside(packet, "", &[], limit, grow, refill)
}

/// As `reply`, for an answer that also carries `notes` and names the
/// `candidates` it does not show.
fn reply_beside(
    packet: &oko::context::ContextPacket,
    notes: &str,
    candidates: &[crate::CandidateScore],
    limit: usize,
    grow: bool,
    refill: Refill,
) -> Option<(String, usize)> {
    let result = packet_result(
        json!({}),
        packet.clone(),
        notes,
        candidates,
        false,
        limit,
        Instant::now(),
        Instant::now(),
        &Mutex::new(Memory::default()),
        true,
        Vec::new(),
        grow,
        refill,
        None,
        oko::search::text_failures(),
    )
    .ok()?;
    let size = serde_json::to_vec(&result).unwrap().len();
    Some((text_of(&result), size))
}

/// The answer as it was before picks were put back, by `packet_result`'s
/// own steps: render, and while that is over `limit` fit the packet to a
/// budget a quarter of the overflow lower.
fn fitted_only(packet: &oko::context::ContextPacket, limit: usize) -> Option<String> {
    let mut packet = packet.clone();
    let mut budget = serde_json::to_vec(&packet).unwrap().len().min(limit);
    loop {
        let (result, size) = rendered("", &packet, &[], false).unwrap();
        if size <= limit {
            return Some(text_of(&result));
        }
        if budget <= 128 {
            return None;
        }
        budget = budget
            .saturating_sub((size - limit).div_ceil(4).max(64))
            .max(128);
        packet.fit_to_budget(budget);
    }
}

/// The files whose excerpts an answer shows, in its order.
fn files_shown(answer: &str) -> Vec<&str> {
    answer
        .lines()
        .filter_map(|line| line.split_once(".rs:"))
        .filter(|(name, rest)| !name.contains([' ', '\t']) && rest.contains(" ("))
        .map(|(name, _)| name)
        .collect()
}

/// The limit that holds `packet` whole and `spare` bytes more.
fn room_for(packet: &oko::context::ContextPacket, spare: usize) -> usize {
    reply(packet, MAX_MCP_RESULT_BYTES, false, Refill::Off)
        .unwrap()
        .1
        + spare
}

const FIVE: [&str; 5] = ["alpha", "beta", "gamma", "delta", "epsilon"];

/// `alpha` calls two helpers defined in another file, which a packet
/// shows as related definitions (`helpers.rs:1-10` and `12-41`); `beta`
/// and `gamma` are further picks.
fn picks_with_related_definitions() -> Vec<oko::search::Chunk> {
    let mut corpus = function_file("alpha", &["helper_one", "helper_two"], 30);
    corpus.extend(function_files(&[("beta", 38), ("gamma", 40)]));
    corpus.extend(helpers_file());
    corpus
}

/// `helpers.rs`: `helper_one` (lines 1-10) and `helper_two` (12-41).
fn helpers_file() -> Vec<oko::search::Chunk> {
    let mut helpers = String::from("fn helper_one() {\n");
    helpers.push_str(&"    one();\n".repeat(8));
    helpers.push_str("}\n\nfn helper_two() {\n");
    helpers.push_str(&"    two();\n".repeat(28));
    helpers.push_str("}\n");
    oko::search::chunk_text("helpers.rs", &helpers)
}

/// `lib.rs`: `names`' definitions, six steps each and a blank line
/// between, which the ranker judged as one section; `refresh_token`,
/// the one the question names, makes `calls` first. Its chunks, and
/// that section.
fn section_file(names: &[&str], calls: &[&str]) -> (Vec<oko::search::Chunk>, oko::search::Chunk) {
    let mut source = String::new();
    for name in names {
        source.push_str(&format!("fn {name}() {{\n"));
        for call in calls.iter().filter(|_| *name == "refresh_token") {
            source.push_str(&format!("    {call}();\n"));
        }
        for step in 0..6 {
            source.push_str(&format!("    {name}_step_{step}();\n"));
        }
        source.push_str("}\n\n");
    }
    let source = source.trim_end();
    let corpus = oko::search::chunk_text("lib.rs", source);
    let section = oko::search::Chunk {
        start_line: 1,
        end_line: source.lines().count(),
        text: source.to_owned().into(),
        ..corpus[0].clone()
    };
    (corpus, section)
}

const FOUR: [&str; 4] = ["load_map", "refresh_token", "paint_sky", "close_door"];

/// The lines of `lib.rs`'s definitions an answer shows.
fn section_lines(answer: &str) -> usize {
    answer.lines().filter(|l| l.contains("_step_")).count()
}

/// A ranked section of four definitions, of which the answer shows the
/// one the question names (`refresh_token`, lines 10-17), and two
/// further picks: room left can go to the section or to a pick.
fn section_and_picks() -> oko::context::ContextPacket {
    let (mut corpus, section) = section_file(&FOUR, &[]);
    corpus.extend(function_files(&[("beta", 20), ("gamma", 30)]));
    let chunk = |path: &str| corpus.iter().find(|c| c.path == path).unwrap().clone();
    let winners = [
        (section, 0.9),
        (chunk("beta.rs"), 0.8),
        (chunk("gamma.rs"), 0.7),
    ];
    oko::context::build_packet(&corpus, &winners, "refresh token")
}

#[test]
fn with_refilling_off_the_answer_is_the_fitted_one() {
    let corpus = function_files(&FIVE.map(|name| (name, 30)));
    let related = picks_with_related_definitions();
    for packet in [
        picks(&corpus, &FIVE),
        picks(&related, &["alpha", "beta", "gamma"]),
        section_and_picks(),
    ] {
        let whole = room_for(&packet, 0);
        let mut dropped = 0;
        for limit in (300..=whole + 100).step_by(53) {
            let fitted = fitted_only(&packet, limit);
            let off = reply(&packet, limit, false, Refill::Off);
            assert_eq!(
                off.as_ref().map(|(text, _)| text),
                fitted.as_ref(),
                "{limit}"
            );
            dropped += usize::from(
                off.is_some_and(|(text, _)| text.contains("Lower-ranked evidence was omitted")),
            );
        }
        assert!(dropped > 5, "the fit dropped pieces at {dropped} limits");
    }
}

#[test]
fn a_packet_with_nothing_dropped_is_answered_alike_with_and_without_refilling() {
    // An answer like Jev's: two or three accepted pieces and the
    // definitions they call, well inside the hook's room.
    let corpus = picks_with_related_definitions();
    let small = picks(&corpus, &["alpha", "beta"]);
    assert_eq!((small.results.len(), small.related.len()), (2, 2));
    assert!(small.dropped_picks().is_empty());
    for limit in [MAX_MCP_RESULT_BYTES, 8_978, 7_378] {
        for grow in [false, true] {
            let off = reply(&small, limit, grow, Refill::Off).unwrap();
            assert_eq!(files_shown(&off.0), ["alpha", "beta", "helpers", "helpers"]);
            {
                let refill = Refill::AfterGrowing;
                assert_eq!(reply(&small, limit, grow, refill).unwrap(), off);
            }
        }
    }
    // One pick too long for its room: the fit gives up its related
    // definitions and then its own lines. No pick was dropped, so
    // nothing comes back and nothing else gives way.
    let alone = picks(&corpus, &["alpha"]);
    let whole = room_for(&alone, 0);
    let mut cut = 0;
    for limit in (1_000..=whole).step_by(41) {
        for grow in [false, true] {
            let off = reply(&alone, limit, grow, Refill::Off).unwrap();
            assert_eq!(files_shown(&off.0)[0], "alpha", "{limit}");
            {
                let refill = Refill::AfterGrowing;
                assert_eq!(reply(&alone, limit, grow, refill).unwrap(), off, "{limit}");
            }
            cut += usize::from(!off.0.contains("fn helper_two"));
        }
    }
    assert!(cut > 5, "the fit cut the answer at {cut} limits");
}

#[test]
fn dropped_picks_come_back_in_the_order_they_were_merged_while_they_fit() {
    let corpus = function_files(&FIVE.map(|name| (name, 50)));
    let packet = picks(&corpus, &FIVE);
    assert_eq!(packet.results.len(), 5);
    // Room for three pieces and the line saying some were left out.
    let limit = room_for(&picks(&corpus, &FIVE[..3]), 100);
    let (off, _) = reply(&packet, limit, false, Refill::Off).unwrap();
    // The fit steps its budget by the packet's JSON size: it stops short.
    assert_eq!(files_shown(&off), ["alpha", "beta"], "{off}");
    {
        let refill = Refill::AfterGrowing;
        let (on, size) = reply(&packet, limit, false, refill).unwrap();
        assert_eq!(files_shown(&on), ["alpha", "beta", "gamma"], "{on}");
        assert!(size <= limit);
        assert!(on.contains("gamma.rs:1-52 (whole file)\n"), "{on}");
        assert!(on.ends_with("Lower-ranked evidence was omitted to fit the response limit.\n"));
    }
    // Enough for all five: all five, as built.
    let (all, _) = reply(&packet, MAX_MCP_RESULT_BYTES, false, Refill::Off).unwrap();
    let limit = room_for(&packet, 100);
    assert_eq!(files_shown(&all), FIVE);
    {
        let refill = Refill::AfterGrowing;
        assert_eq!(reply(&packet, limit, false, refill).unwrap().0, all);
    }

    // `delta` is the best match of a part, so the fit keeps it and drops
    // `epsilon`, `gamma` and `beta`, in that order. Room for one more:
    // `beta`, the first of them as merged, back where it stood.
    let mut parts = packet.clone();
    parts.mark_parts(|excerpt| vec![usize::from(excerpt.path == "delta.rs")]);
    let limit = room_for(&picks(&corpus, &["alpha", "beta", "delta"]), 100);
    let (off, _) = reply(&parts, limit, false, Refill::Off).unwrap();
    assert_eq!(files_shown(&off), ["alpha", "delta"], "{off}");
    {
        let refill = Refill::AfterGrowing;
        let (on, size) = reply(&parts, limit, false, refill).unwrap();
        assert_eq!(files_shown(&on), ["alpha", "beta", "delta"], "{on}");
        assert!(size <= limit);
    }
}

#[test]
fn a_pick_too_big_is_skipped_for_the_next_that_fits() {
    let corpus = function_files(&[
        ("alpha", 30),
        ("beta", 30),
        ("gamma", 80),
        ("delta", 6),
        ("epsilon", 80),
    ]);
    let packet = picks(&corpus, &FIVE);
    let limit = room_for(&picks(&corpus, &["alpha", "beta", "delta"]), 100);
    let (off, _) = reply(&packet, limit, false, Refill::Off).unwrap();
    assert_eq!(files_shown(&off), ["alpha"], "{off}");
    {
        let refill = Refill::AfterGrowing;
        let (on, size) = reply(&packet, limit, false, refill).unwrap();
        // `gamma` and `epsilon` are too long even as their windows.
        assert_eq!(files_shown(&on), ["alpha", "beta", "delta"], "{on}");
        assert!(size <= limit);
    }

    // A long pick comes back as the fit left it: narrowed to its window,
    // which fits where the whole definition did not.
    let long = picks(&corpus, &["alpha", "gamma"]);
    let (whole, size) = reply(&long, MAX_MCP_RESULT_BYTES, false, Refill::Off).unwrap();
    assert!(whole.contains("gamma.rs:1-82 (whole file)\n"), "{whole}");
    let (narrowed, size) = reply(&long, size - 400, false, Refill::Off).unwrap();
    assert!(
        narrowed.contains("gamma.rs:1-60 (partial excerpt)\n"),
        "{narrowed}"
    );
    // Room for that answer and the line saying a piece was left out: the
    // fit, stepping by JSON size, narrows `gamma` and then drops it.
    let limit = size + 120;
    let (off, _) = reply(&long, limit, false, Refill::Off).unwrap();
    assert_eq!(files_shown(&off), ["alpha"], "{off}");
    {
        let refill = Refill::AfterGrowing;
        let (on, size) = reply(&long, limit, false, refill).unwrap();
        assert_eq!(files_shown(&on), ["alpha", "gamma"], "{on}");
        assert!(on.contains("gamma.rs:1-60 (partial excerpt)\n"), "{on}");
        assert!(size <= limit);
    }
}

#[test]
fn a_related_definition_gives_way_to_a_dropped_pick_and_stays_without_one() {
    let corpus = picks_with_related_definitions();
    let (one, two) = ("helpers.rs:1-10 (", "helpers.rs:12-41 (");
    let alone = picks(&corpus, &["alpha"]);
    let packet = picks(&corpus, &["alpha", "beta"]);
    assert_eq!((packet.results.len(), packet.related.len()), (2, 2));
    // Room, as the fit counts it, for `alpha` and the two definitions it
    // calls, not for `beta`: the fit drops the ranker's pick and keeps
    // both.
    let limit = serde_json::to_vec(&alone).unwrap().len() + 200;
    let (off, _) = reply(&packet, limit, false, Refill::Off).unwrap();
    assert_eq!(files_shown(&off), ["alpha", "helpers", "helpers"], "{off}");
    assert!(off.contains(one) && off.contains(two), "{off}");
    {
        let refill = Refill::AfterGrowing;
        // `helper_two`, the last, makes room for `beta`; `helper_one`
        // stays, since `beta` needs no more.
        let (on, size) = reply(&packet, limit, false, refill).unwrap();
        assert_eq!(files_shown(&on), ["alpha", "beta", "helpers"], "{on}");
        assert!(on.contains(one) && !on.contains(two), "{on}");
        assert!(size <= limit);
        // No pick was dropped: both related definitions, as before.
        let kept = reply(&alone, limit, false, refill).unwrap();
        assert_eq!(kept, reply(&alone, limit, false, Refill::Off).unwrap());
        assert!(kept.0.contains(one) && kept.0.contains(two));
    }

    // Room for `beta` beside them once `gamma` is dropped: it comes
    // back and nothing gives way, although `gamma` stays out.
    let three = picks(&corpus, &["alpha", "beta", "gamma"]);
    let limit = room_for(&packet, 100);
    let (off, _) = reply(&three, limit, false, Refill::Off).unwrap();
    assert_eq!(files_shown(&off), ["alpha", "helpers", "helpers"], "{off}");
    {
        let refill = Refill::AfterGrowing;
        let (on, size) = reply(&three, limit, false, refill).unwrap();
        assert_eq!(
            files_shown(&on),
            ["alpha", "beta", "helpers", "helpers"],
            "{on}"
        );
        assert!(size <= limit);
    }
}

#[test]
fn the_answer_never_passes_the_limit_however_it_is_refilled() {
    let corpus = function_files(&[
        ("alpha", 30),
        ("beta", 30),
        ("gamma", 80),
        ("delta", 6),
        ("epsilon", 80),
    ]);
    let related = picks_with_related_definitions();
    let mut refilled = 0;
    for packet in [
        picks(&corpus, &FIVE),
        picks(&related, &["alpha", "beta", "gamma"]),
        section_and_picks(),
    ] {
        let whole = room_for(&packet, 0);
        for limit in (300..=whole + 200).step_by(61) {
            for grow in [false, true] {
                let off = reply(&packet, limit, grow, Refill::Off);
                {
                    let refill = Refill::AfterGrowing;
                    let on = reply(&packet, limit, grow, refill);
                    // Too small for the first piece either way.
                    let (Some((off, _)), Some((on, size))) = (&off, &on) else {
                        assert_eq!((&off, &on), (&None, &None), "{limit}");
                        continue;
                    };
                    assert!(*size <= limit, "{size} > {limit}");
                    // Every piece the fitted answer shows is still there.
                    let (before, after) = (files_shown(off), files_shown(on));
                    for file in before.iter().filter(|file| **file != "helpers") {
                        assert!(after.contains(file), "{limit}: {file} in {on}");
                    }
                    refilled += usize::from(after.len() > before.len());
                }
            }
        }
    }
    assert!(refilled > 10, "picks came back at {refilled} limits");
}

#[test]
fn growing_first_and_putting_back_first_can_end_differently() {
    let packet = section_and_picks();
    let shown: Vec<(usize, usize)> = packet
        .results
        .iter()
        .map(|r| (r.excerpt.start_line, r.excerpt.end_line))
        .collect();
    assert_eq!(shown, [(10, 17), (1, 22), (1, 32)]);
    // Room for the section's one definition and `beta`, and a little more.
    let mut two = packet.clone();
    two.results.truncate(2);
    let limit = room_for(&two, 100);
    let (fitted, _) = reply(&packet, limit, false, Refill::Off).unwrap();
    assert_eq!(files_shown(&fitted), ["lib"], "{fitted}");
    let (today, _) = reply(&packet, limit, true, Refill::Off).unwrap();

    assert_eq!(section_lines(&fitted), 6);

    // Growing first spends the room on the section: `beta` no longer
    // fits, and the answer is the one growing alone gives.
    let (a, size) = reply(&packet, limit, true, Refill::AfterGrowing).unwrap();
    assert!(size <= limit);
    assert_eq!(a, today);
    assert_eq!(files_shown(&a), ["lib"], "{a}");

    // Without growing, `beta` comes back and nothing else changes.
    let (plain, _) = reply(&packet, limit, false, Refill::AfterGrowing).unwrap();
    assert!(
        plain.starts_with("lib.rs:10-17 (complete definition)\n"),
        "{plain}"
    );
    assert_eq!(files_shown(&plain), ["lib", "beta"]);
}

/// `packet_result` for a prompt's answer with a session memory.
fn remembered(
    packet: &oko::context::ContextPacket,
    limit: usize,
    memory: &Mutex<Memory>,
    grow: bool,
    refill: Refill,
) -> String {
    let result = packet_result(
        json!({}),
        packet.clone(),
        "",
        &[],
        false,
        limit,
        Instant::now(),
        Instant::now(),
        memory,
        false,
        Vec::new(),
        grow,
        refill,
        None,
        oko::search::text_failures(),
    )
    .unwrap();
    text_of(&result)
}

#[test]
fn a_pick_put_back_is_remembered_as_sent() {
    let corpus = function_files(&[("alpha", 30), ("beta", 30), ("gamma", 80)]);
    let ranges = |memory: &Mutex<Memory>, path: &str| {
        let mut ranges: Vec<(usize, usize)> = lock_memory(memory)
            .excerpts
            .keys()
            .filter(|key| key.0 == path)
            .map(|(_, start, end, _)| (*start, *end))
            .collect();
        ranges.sort_unstable();
        ranges
    };
    let packet = picks(&corpus, &["alpha", "beta"]);
    let limit = room_for(&packet, 100);
    let dropped = picks(&corpus, &["alpha", "beta", "gamma"]);
    // Off: `beta` was dropped, so it was not sent.
    let memory = Mutex::new(Memory::default());
    let off = remembered(&dropped, limit, &memory, false, Refill::Off);
    assert_eq!(files_shown(&off), ["alpha"], "{off}");
    assert!(ranges(&memory, "beta.rs").is_empty());
    {
        let refill = Refill::AfterGrowing;
        let memory = Mutex::new(Memory::default());
        let on = remembered(&dropped, limit, &memory, false, refill);
        assert_eq!(files_shown(&on), ["alpha", "beta"], "{on}");
        assert_eq!(ranges(&memory, "alpha.rs"), [(1, 32)]);
        assert_eq!(ranges(&memory, "beta.rs"), [(1, 32)]);
        assert!(ranges(&memory, "gamma.rs").is_empty());
        // The agent's next search finds it again: a stub, not the source.
        let again = remembered(&packet, MAX_MCP_RESULT_BYTES, &memory, false, Refill::Off);
        assert!(
            again.contains("beta.rs:1-32 (shown in an earlier answer)\n1\tfn beta() {\n"),
            "{again}"
        );
        assert!(!again.contains("step_beta_3"), "{again}");
    }
}

#[test]
fn a_pick_dropped_while_the_packet_was_built_comes_back_too_as_a_stub_if_sent_before() {
    // Eleven picks, ten of them long: over the packet's own cap, so the
    // build narrows the long ones and drops `last` and the long ones
    // before it, before any answer is fitted.
    let long: Vec<String> = (1..=10).map(|n| format!("long{n}")).collect();
    let mut names: Vec<&str> = long.iter().map(String::as_str).collect();
    names.push("last");
    let files: Vec<(&str, usize)> = names
        .iter()
        .map(|name| (*name, if *name == "last" { 30 } else { 115 }))
        .collect();
    let corpus = function_files(&files);
    let packet = picks(&corpus, &names);
    let kept = packet.results.len();
    assert!(kept < 10, "{kept}");
    assert_eq!(packet.dropped_picks(), (kept..11).collect::<Vec<_>>());
    // Room for all the build kept and for `last` beside them; the
    // dropped picks merged before it are too long.
    let limit = room_for(&packet, 1_100);
    let memory = Mutex::new(Memory::default());
    let off = remembered(&packet, limit, &memory, false, Refill::Off);
    assert_eq!(files_shown(&off), names[..kept], "{off}");

    // First sent: it comes back whole, after the pieces merged before it.
    let memory = Mutex::new(Memory::default());
    let on = remembered(&packet, limit, &memory, false, Refill::AfterGrowing);
    assert!(on.contains("last.rs:1-32 (whole file)\n"), "{on}");
    assert_eq!(files_shown(&on)[..kept], names[..kept]);
    assert_eq!(files_shown(&on)[kept..], ["last"]);

    // Sent earlier in the session: it comes back as its stub.
    let memory = Mutex::new(Memory::default());
    remembered(
        &picks(&corpus, &["last"]),
        limit,
        &memory,
        false,
        Refill::Off,
    );
    let again = remembered(&packet, limit, &memory, false, Refill::AfterGrowing);
    assert!(
        again.contains("last.rs:1-32 (shown in an earlier answer)\n1\tfn last() {\n"),
        "{again}"
    );
    assert!(!again.contains("step_last_3"), "{again}");
    assert_eq!(files_shown(&again)[kept..], ["last"]);
}

#[test]
fn growing_first_still_puts_a_pick_back_into_the_room_growing_left() {
    let (mut corpus, section) = section_file(&FOUR, &[]);
    corpus.extend(function_files(&[
        ("beta", 20),
        ("gamma", 80),
        ("delta", 80),
    ]));
    let chunk = |path: &str| corpus.iter().find(|c| c.path == path).unwrap().clone();
    let winners = [
        (section, 0.9),
        (chunk("beta.rs"), 0.8),
        (chunk("gamma.rs"), 0.7),
        (chunk("delta.rs"), 0.6),
    ];
    let packet = oko::context::build_packet_for_questions(
        &corpus,
        &winners,
        &[],
        &[],
        "refresh token",
        &oko::navigation::NavigationIndex::new(std::iter::empty()),
        4,
    );
    assert_eq!(packet.results.len(), 4);
    // Room for the whole section and `beta`, and for the line saying
    // pieces were left out.
    let mut two = packet.clone();
    two.results.truncate(2);
    let (whole, size) = reply(&two, MAX_MCP_RESULT_BYTES, true, Refill::Off).unwrap();
    assert!(whole.starts_with("lib.rs:1-35 (whole file)\n"), "{whole}");
    let limit = size + 164;
    // The fit keeps the section's one definition; growing alone shows
    // the section whole and leaves the room `beta` needs unused.
    let (fitted, _) = reply(&packet, limit, false, Refill::Off).unwrap();
    assert_eq!(files_shown(&fitted), ["lib"], "{fitted}");
    assert_eq!(section_lines(&fitted), 6);
    let (today, _) = reply(&packet, limit, true, Refill::Off).unwrap();
    assert_eq!(files_shown(&today), ["lib"], "{today}");
    assert_eq!(section_lines(&today), 24);

    // Variant a: the same 18 lines grown, and then `beta` back.
    let (a, size) = reply(&packet, limit, true, Refill::AfterGrowing).unwrap();
    assert!(size <= limit);
    assert!(a.starts_with("lib.rs:1-35 (whole file)\n"), "{a}");
    assert_eq!(section_lines(&a), 24);
    assert_eq!(files_shown(&a), ["lib", "beta"], "{a}");
    assert!(a.contains("beta.rs:1-22 (whole file)\n"), "{a}");
    for line in today.lines().filter(|line| line.contains('\t')) {
        assert!(a.contains(line), "{line}");
    }
}

#[test]
fn no_related_definition_gives_way_to_a_pick_that_would_come_back_as_a_stub() {
    // The section's `refresh_token` calls two helpers, which the answer
    // shows as related definitions. `beta` is a further pick, and so is
    // a function too wide to come back whatever gives way.
    let names = [
        "load_map",
        "refresh_token",
        "paint_sky",
        "close_door",
        "open_gate",
        "ring_bell",
        "wind_clock",
        "feed_cat",
        "sweep_floor",
        "lock_shed",
    ];
    let wide = "gamma_too_wide_to_come_back_at_all";
    let (mut corpus, section) = section_file(&names, &["helper_one", "helper_two"]);
    corpus.extend(function_files(&[("beta", 12), (wide, 80)]));
    corpus.extend(helpers_file());
    let chunk = |name: &str| {
        let path = format!("{name}.rs");
        corpus.iter().find(|c| c.path == path).unwrap().clone()
    };
    let build = |winners: &[(oko::search::Chunk, f64)]| {
        oko::context::build_packet_for_questions(
            &corpus,
            winners,
            &[],
            &[],
            "refresh token",
            &oko::navigation::NavigationIndex::new(std::iter::empty()),
            winners.len(),
        )
    };
    let alone = build(&[(section.clone(), 0.9)]);
    let packet = build(&[(section, 0.9), (chunk("beta"), 0.8), (chunk(wide), 0.7)]);
    assert_eq!((packet.results.len(), packet.related.len()), (3, 2));
    let (one, two) = ("helpers.rs:1-10 (", "helpers.rs:12-41 (");
    // Room, as the fit counts it, for the section's definition and both
    // helpers: the fit drops the wide pick and `beta` and keeps them.
    let limit = serde_json::to_vec(&alone).unwrap().len() + 1_000;
    // A session whose earlier answer sent `beta`, or a new one.
    let session = |sent: bool| {
        let memory = Mutex::new(Memory::default());
        if sent {
            let beta = picks(&corpus, &["beta"]);
            remembered(&beta, limit, &memory, false, Refill::Off);
        }
        memory
    };
    let fitted = remembered(&packet, limit, &session(false), false, Refill::Off);
    assert_eq!(
        files_shown(&fitted),
        ["lib", "helpers", "helpers"],
        "{fitted}"
    );
    assert_eq!(section_lines(&fitted), 6);

    // Not sent before: after the section has grown into the room,
    // `helper_two` gives way to `beta`'s code.
    let fresh = remembered(&packet, limit, &session(false), true, Refill::AfterGrowing);
    assert_eq!(files_shown(&fresh), ["lib", "beta", "helpers"], "{fresh}");
    assert!(fresh.contains("beta.rs:1-14 (whole file)\n"), "{fresh}");
    assert!(fresh.contains(one) && !fresh.contains(two), "{fresh}");
    assert!(section_lines(&fresh) > 6, "{fresh}");

    // Sent before: `beta` would come back as three lines that show no
    // code. Growing left no room for them and no helper gives way: the
    // answer is the one growing alone gives.
    let today = remembered(&packet, limit, &session(true), true, Refill::Off);
    let kept = remembered(&packet, limit, &session(true), true, Refill::AfterGrowing);
    assert_eq!(kept, today);
    assert_eq!(files_shown(&kept), ["lib", "helpers", "helpers"], "{kept}");
    assert!(kept.contains(one) && kept.contains(two), "{kept}");
    assert!(!kept.contains("beta.rs"), "{kept}");

    // Into room that is free the stub does come back, beside both.
    {
        let (grow, refill) = (false, Refill::AfterGrowing);
        let stub = remembered(&packet, limit, &session(true), grow, refill);
        assert_eq!(
            files_shown(&stub),
            ["lib", "beta", "helpers", "helpers"],
            "{stub}"
        );
        assert!(
            stub.contains("beta.rs:1-14 (shown in an earlier answer)\n1\tfn beta() {\n"),
            "{stub}"
        );
        assert!(stub.contains(one) && stub.contains(two), "{stub}");
        assert!(!stub.contains("step_beta_3"), "{stub}");
    }
}

#[test]
fn a_dropped_pin_stays_out_while_a_pick_merged_after_it_comes_back() {
    // `named` defines a name the prompt wrote: shown second, as an exact
    // name match the ranker did not accept.
    let corpus = function_files(&[("alpha", 30), ("named", 30), ("beta", 30), ("gamma", 80)]);
    let chunk = |path: &str| corpus.iter().find(|c| c.path == path).unwrap().clone();
    let packet = oko::context::build_packet_for_questions(
        &corpus,
        &[
            (chunk("alpha.rs"), 0.9),
            (chunk("beta.rs"), 0.8),
            (chunk("gamma.rs"), 0.7),
        ],
        &[(chunk("named.rs"), 0.0)],
        &[],
        "steps",
        &oko::navigation::NavigationIndex::new(std::iter::empty()),
        4,
    );
    let (built, _) = reply(&packet, MAX_MCP_RESULT_BYTES, false, Refill::Off).unwrap();
    assert_eq!(files_shown(&built), ["alpha", "named", "beta", "gamma"]);
    assert!(
        built.contains("named.rs:1-32 (whole file, exact name match)\n"),
        "{built}"
    );
    // Room for `alpha` and `beta`: the fit drops `gamma`, `beta` and
    // then the pin.
    let limit = room_for(&picks(&corpus, &["alpha", "beta"]), 100);
    let (off, _) = reply(&packet, limit, false, Refill::Off).unwrap();
    assert_eq!(files_shown(&off), ["alpha"], "{off}");
    {
        let refill = Refill::AfterGrowing;
        // Only what the ranker picked is put back.
        let (on, size) = reply(&packet, limit, false, refill).unwrap();
        assert_eq!(files_shown(&on), ["alpha", "beta"], "{on}");
        assert!(!on.contains("named.rs"), "{on}");
        assert!(size <= limit);
    }
}

#[test]
fn a_first_piece_the_fit_dropped_comes_back_as_the_fit_left_it() {
    // Little room and a large overflow: the fit steps past the first
    // piece too, shortens it as far as it goes and then drops it.
    let corpus = picks_with_related_definitions();
    let alone = picks(&corpus, &["alpha"]);
    let nothing = |limit: &usize| {
        reply(&alone, *limit, false, Refill::Off)
            .is_some_and(|(text, _)| text.starts_with("No relevant code found."))
    };
    let limit = (300..1_000).rev().step_by(10).find(nothing).unwrap();
    {
        let refill = Refill::AfterGrowing;
        let (on, size) = reply(&alone, limit, false, refill).unwrap();
        assert_eq!(files_shown(&on), ["alpha"], "{on}");
        assert!(on.starts_with("alpha.rs:"), "{on}");
        assert!(on.contains(" (partial excerpt)\n"), "{on}");
        assert!(size <= limit);
    }
}

#[test]
fn a_pick_put_back_leaves_the_list_of_candidates_not_shown() {
    let corpus = function_files(&FIVE.map(|name| (name, 50)));
    let packet = picks(&corpus, &FIVE);
    let notes = "Index: 5 of 5 files, built now\n";
    let named = |names: &[&str]| -> Vec<String> {
        names.iter().map(|name| format!("{name}.rs:1-52")).collect()
    };
    let candidates: Vec<crate::CandidateScore> = FIVE
        .iter()
        .enumerate()
        .map(|(rank, name)| crate::CandidateScore {
            path: format!("{name}.rs"),
            start_line: 1,
            end_line: 52,
            score: Some(0.9 - rank as f64 / 100.0),
            connected: false,
        })
        .collect();
    let others = |answer: &str| -> Vec<String> {
        answer
            .split_once("Other candidates, not shown, best first:\n")
            .map_or_else(Vec::new, |(_, list)| {
                list.lines().map(str::to_owned).collect()
            })
    };
    // Room for the notes, three pieces, the two candidates then left
    // and the line saying pieces were left out.
    let three = picks(&corpus, &FIVE[..3]);
    let beside = |packet: &oko::context::ContextPacket, limit: usize, refill: Refill| {
        reply_beside(packet, notes, &candidates, limit, false, refill).unwrap()
    };
    let (whole, size) = beside(&three, MAX_MCP_RESULT_BYTES, Refill::Off);
    assert_eq!(others(&whole), named(&FIVE[3..]));
    let limit = size + 100;
    let (off, _) = beside(&packet, limit, Refill::Off);
    let shown = files_shown(&off).len();
    assert!(off.starts_with(notes) && (1..3).contains(&shown), "{off}");
    assert_eq!(others(&off), named(&FIVE[shown..]));
    {
        let refill = Refill::AfterGrowing;
        let (on, size) = beside(&packet, limit, refill);
        assert!(on.starts_with(notes), "{on}");
        assert_eq!(files_shown(&on), FIVE[..3], "{on}");
        assert_eq!(others(&on), named(&FIVE[3..]));
        assert!(size <= limit);
    }
}

#[test]
fn open_gate_bar_reads_the_setting() {
    assert_eq!(open_gate_bar(None), Some(LUPA_OPEN_GATE));
    assert_eq!(open_gate_bar(Some(" 3.5 ")), Some(3.5));
    assert_eq!(open_gate_bar(Some("off")), None);
    assert_eq!(open_gate_bar(Some("")), None);
    assert_eq!(open_gate_bar(Some("nan")), None);
    assert_eq!(open_gate_bar(Some("inf")), None);
}

#[test]
fn open_gate_needs_a_strong_best_score() {
    let probability = |raw: f64| 1.0 / (1.0 + (-raw).exp());
    assert!(clears_open_gate(
        probability(LUPA_OPEN_GATE + 0.19),
        LUPA_OPEN_GATE
    ));
    assert!(clears_open_gate(
        probability(LUPA_OPEN_GATE),
        LUPA_OPEN_GATE
    ));
    assert!(!clears_open_gate(
        probability(LUPA_OPEN_GATE - 0.14),
        LUPA_OPEN_GATE
    ));
    // No judged winner at all reads as a best score of zero.
    assert!(!clears_open_gate(0.0, LUPA_OPEN_GATE));
}
