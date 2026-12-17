//! Restore small same-file Go values referenced by a retained lookup. This is
//! conservative lexical inclusion, not Go name-resolution or type checking.
use super::selective::{identifiers, lookup_request};
use super::*;
use crate::navigation::DefinitionKind;
use std::time::{Duration, Instant};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ValueSupport {
    path: String,
    names: Vec<String>,
    start_line: usize,
    end_line: usize,
}

impl ContextPacket {
    pub fn restore_lookup_values(
        &mut self,
        question: &str,
        corpus: &[Chunk],
        nav: &NavigationIndex,
    ) -> Vec<ValueSupport> {
        if !lookup_request(question)
            || self
                .results
                .iter()
                .flat_map(|r| &r.parts)
                .collect::<HashSet<_>>()
                .len()
                > 1
        {
            return vec![];
        }
        let started = Instant::now();
        let original = self.clone();
        let mut changes = vec![];
        let paths: BTreeSet<_> = original
            .results
            .iter()
            .filter(|r| !r.seen && r.excerpt.path.ends_with(".go"))
            .map(|r| r.excerpt.path.clone())
            .collect();
        for path in paths {
            if started.elapsed() > Duration::from_millis(50) || !nav.has_complete_syntax(&path) {
                continue;
            }
            let chunks: Vec<_> = corpus.iter().filter(|c| c.path == path).collect();
            if chunks.iter().map(|c| c.text.len()).sum::<usize>()
                > crate::navigation::PARSED_FILE_BYTES * 2
            {
                continue;
            }
            let snapshot = Snapshot::new(&path, &chunks);
            let shown: Vec<_> = original
                .results
                .iter()
                .filter(|r| !r.seen && r.excerpt.path == path)
                .map(|r| &r.excerpt)
                .chain(
                    original
                        .related
                        .iter()
                        .filter(|r| r.excerpt.path == path)
                        .map(|r| &r.excerpt),
                )
                .collect();
            let mut references: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
            for e in &shown {
                for (&n, text) in snapshot.code.range(e.start_line..=e.end_line) {
                    if snapshot
                        .lines
                        .get(&n)
                        .is_some_and(|line| e.shows_exact_line(&path, n, line))
                    {
                        for name in identifiers(text) {
                            references.entry(name).or_default().insert(n);
                        }
                    }
                }
            }
            let defs = nav.definitions(&path);
            let values: Vec<_> = defs
                .iter()
                .filter(|d| {
                    d.complete
                        && d.container.is_none()
                        && matches!(d.kind, DefinitionKind::Constant)
                        && d.start_line == d.end_line
                        && defs.iter().filter(|other| other.name == d.name).count() == 1
                        && snapshot.code.get(&d.start_line).is_some_and(|line| {
                            // Grouped specs and multiline initializers need a separate
                            // complete-declaration implementation; abstain for now.
                            let words: Vec<_> = line.split_whitespace().collect();
                            words.first().is_some_and(|w| matches!(*w, "var" | "const"))
                                && words.get(1).is_some_and(|w| *w == d.name)
                        })
                })
                .collect();
            let mut needed = BTreeMap::new();
            loop {
                let before = needed.len();
                for d in &values {
                    if !references.contains_key(&d.name) || needed.contains_key(&d.start_line) {
                        continue;
                    }
                    let Some(line) = snapshot.lines.get(&d.start_line) else {
                        continue;
                    };
                    if shown
                        .iter()
                        .any(|e| e.shows_exact_line(&path, d.start_line, line))
                    {
                        continue;
                    }
                    needed.insert(d.start_line, *d);
                    for name in identifiers(&snapshot.code[&d.start_line]) {
                        references.entry(name).or_default().insert(d.start_line);
                    }
                }
                if before == needed.len() {
                    break;
                }
                if needed.len() > 8 {
                    break;
                }
            }
            if needed.is_empty()
                || needed.len() > 8
                || needed
                    .keys()
                    .map(|n| snapshot.lines[n].len())
                    .sum::<usize>()
                    > 2048
            {
                continue;
            }
            let mut groups: Vec<Vec<usize>> = vec![];
            for &n in needed.keys() {
                if let Some(group) = groups.last_mut()
                    && group.last() == Some(&(n - 1))
                {
                    group.push(n);
                } else {
                    groups.push(vec![n]);
                }
            }
            if groups.len() > 3 {
                continue;
            }
            for group in groups {
                let start = group[0];
                let end = *group.last().unwrap();
                let names: Vec<_> = group.iter().map(|n| needed[n].name.clone()).collect();
                let proof: Vec<_> = names
                    .iter()
                    .flat_map(|name| references[name].iter().copied())
                    .filter(|n| !group.contains(n))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .take(8)
                    .filter_map(|n| {
                        snapshot.lines.get(&n).map(|line| {
                            (
                                SourceLocation {
                                    path: path.clone(),
                                    line: n,
                                },
                                (*line).to_owned(),
                            )
                        })
                    })
                    .collect();
                self.related.push(RelatedDefinition {
                    excerpt: SourceExcerpt {
                        path: path.clone(),
                        start_line: start,
                        end_line: end,
                        text: group
                            .iter()
                            .map(|n| snapshot.lines[n])
                            .collect::<Vec<_>>()
                            .join("\n"),
                        symbol: Some(SymbolHeader {
                            name: names.join(", "),
                            line: start,
                            text: snapshot.lines[&start].to_owned(),
                            detection: "syntax_declaration",
                            truncated: false,
                        }),
                        truncated: false,
                        whole_file: false,
                        definition_complete: true,
                        definitions: group.len(),
                        omitted: vec![],
                        outline: false,
                        focus_line: start,
                    },
                    relation: "possible_same_file_values",
                    ambiguous: true,
                    candidate_count: 1,
                    referenced_from: proof.iter().map(|(loc, _)| loc.clone()).collect(),
                    target: None,
                    anchor_proof: proof,
                });
                changes.push(ValueSupport {
                    path: path.clone(),
                    names,
                    start_line: start,
                    end_line: end,
                });
            }
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation::NavigationPreparer;
    fn packet(source: &str) -> (ContextPacket, Vec<Chunk>, crate::navigation::FileFacts) {
        let path = "sample.go";
        let c = Chunk {
            path: path.into(),
            start_line: 1,
            end_line: source.split('\n').count(),
            text: source.into(),
            lexical_score: 0.0,
        };
        let facts = NavigationPreparer::default().prepare(path, source);
        let d = facts
            .definitions
            .iter()
            .find(|d| d.name == "handler")
            .unwrap();
        let text = source
            .split('\n')
            .skip(d.start_line - 1)
            .take(d.end_line - d.start_line + 1)
            .collect::<Vec<_>>()
            .join("\n");
        let picked = Chunk {
            path: path.into(),
            start_line: d.start_line,
            end_line: d.end_line,
            text: text.clone(),
            lexical_score: 0.0,
        };
        let mut p = build_packet(std::slice::from_ref(&c), &[(picked, 0.99)], "");
        p.results[0].excerpt = SourceExcerpt {
            path: path.into(),
            start_line: d.start_line,
            end_line: d.end_line,
            text,
            symbol: None,
            truncated: false,
            whole_file: false,
            definition_complete: true,
            definitions: 1,
            omitted: vec![],
            outline: false,
            focus_line: d.start_line,
        };
        p.related.clear();
        (p, vec![c], facts)
    }
    #[test]
    fn restores_chi_header_names_without_reintroducing_the_wrapper() {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/chi/realip.go"
        ))
        .replace("func realIP(", "func handler(");
        let (mut p, c, f) = packet(&source);
        let nav = NavigationIndex::new([("sample.go", &f)]);
        let before = p.results[0].excerpt.text.clone();
        let added =
            p.restore_lookup_values("Where does the helper choose the request header?", &c, &nav);
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].names, ["trueClientIP", "xForwardedFor", "xRealIP"]);
        assert_eq!(p.related[0].excerpt.start_line, 12);
        assert_eq!(p.related[0].excerpt.end_line, 14);
        assert!(p.related[0].excerpt.text.contains("True-Client-IP"));
        assert_eq!(p.results[0].excerpt.text, before);
        assert!(!p.related[0].excerpt.text.contains("func RealIP"));
    }

    #[test]
    fn restores_referenced_and_transitive_values_without_unrelated_neighbors() {
        let source = "package sample\nconst base = 12\nvar selected = base\nvar unrelated = 99\nfunc handler() int { return selected }\n";
        let (mut p, c, f) = packet(source);
        let nav = NavigationIndex::new([("sample.go", &f)]);
        let original = p.results[0].excerpt.text.clone();
        let added = p.restore_lookup_values("Where is the value returned?", &c, &nav);
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].names, ["base", "selected"]);
        assert_eq!(
            p.related[0].excerpt.text,
            "const base = 12\nvar selected = base"
        );
        assert_eq!(p.results[0].excerpt.text, original);
        assert!(
            p.restore_lookup_values("Where is the value returned?", &c, &nav)
                .is_empty()
        );
    }
    #[test]
    fn does_not_use_strings_or_apply_to_edit_broad_or_partial_requests() {
        let source =
            "package sample\nconst selected = 12\nfunc handler() string { return \"selected\" }\n";
        let (mut p, c, f) = packet(source);
        let nav = NavigationIndex::new([("sample.go", &f)]);
        assert!(
            p.restore_lookup_values("Where is the value returned?", &c, &nav)
                .is_empty()
        );
        let source = source.replace("string { return \"selected\" }", "int { return selected }");
        for q in ["Change handler", "Where are all callers?"] {
            let (mut p, c, f) = packet(&source);
            let nav = NavigationIndex::new([("sample.go", &f)]);
            assert!(p.restore_lookup_values(q, &c, &nav).is_empty());
        }
        let (mut p, c, _) = packet(&source);
        assert!(
            p.restore_lookup_values(
                "Where is the value?",
                &c,
                &NavigationIndex::new(std::iter::empty())
            )
            .is_empty()
        );
    }
}
