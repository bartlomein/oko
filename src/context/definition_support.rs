//! Separate complete Python support methods after fitting. Unknown shapes abstain.
use super::selective::{identifiers, lookup_request, names_and_uses};
use super::*;
use crate::navigation::{Definition, DefinitionKind, PARSED_FILE_BYTES};
use std::time::{Duration, Instant};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionTrim {
    path: String,
    before: (usize, usize),
    after: (usize, usize),
    kept: Vec<String>,
    removed: Vec<String>,
}

fn as_chunk(excerpt: &SourceExcerpt) -> Chunk {
    Chunk {
        path: excerpt.path.clone(),
        start_line: excerpt.start_line,
        end_line: excerpt.end_line,
        text: excerpt.text.clone(),
        lexical_score: 0.0,
    }
}

fn reflective(uses: &HashSet<String>) -> bool {
    [
        "getattr",
        "setattr",
        "delattr",
        "eval",
        "exec",
        "globals",
        "locals",
        "__getattribute__",
        "__getattr__",
        "__dict__",
    ]
    .iter()
    .any(|name| uses.contains(*name))
}

fn plain_method(definition: &Definition, lines: &BTreeMap<usize, &str>) -> bool {
    static PLAIN: OnceLock<Regex> = OnceLock::new();
    let header = (definition.start_line..=definition.end_line.min(definition.start_line + 6))
        .filter_map(|n| lines.get(&n).copied())
        .collect::<Vec<_>>()
        .join("\n");
    PLAIN
        .get_or_init(|| Regex::new(r"^\s*def\s+[A-Za-z_]\w*\s*\(\s*self\b").unwrap())
        .is_match(&header)
}

impl ContextPacket {
    /// Only call on a proposal after native growth/refill. The caller compares
    /// final serialized sizes and repairs seen-memory before committing it.
    pub fn trim_lookup_callers(
        &mut self,
        question: &str,
        corpus: &[Chunk],
        navigation: &NavigationIndex,
    ) -> Vec<DefinitionTrim> {
        let started = Instant::now();
        if !lookup_request(question)
            || self.results.len() < 2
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
        let original = self.clone();
        let primary = &original.results[0].excerpt;
        if !primary.path.ends_with(".py")
            || !navigation.has_complete_syntax(&primary.path)
            || primary.outline
            || !primary.omitted.is_empty()
            || original.results[0].seen
        {
            return vec![];
        }
        let definitions = navigation.definitions(&primary.path);
        let primary_defs: Vec<_> = definitions
            .iter()
            .filter(|d| {
                d.complete
                    && matches!(d.kind, DefinitionKind::Method)
                    && d.container.is_some()
                    && primary.start_line <= d.start_line
                    && d.end_line <= primary.end_line
            })
            .collect();
        if primary_defs.len() != 1 {
            return vec![];
        }
        let main = primary_defs[0];
        let owner = main.container.unwrap();
        if !definitions
            .get(owner)
            .is_some_and(|d| d.complete && matches!(d.kind, DefinitionKind::Class))
            || definitions.iter().any(|d| {
                d.container == Some(owner)
                    && matches!(d.name.as_str(), "__getattr__" | "__getattribute__")
            })
        {
            return vec![];
        }
        let mut lines = BTreeMap::new();
        let mut examined = 0;
        for chunk in corpus.iter().filter(|c| c.path == primary.path) {
            examined += chunk.text.len();
            if examined > PARSED_FILE_BYTES || started.elapsed() > Duration::from_millis(50) {
                return vec![];
            }
            let Some(chunk_lines) = crate::search::chunk_lines(chunk) else {
                return vec![];
            };
            for (n, text) in chunk_lines {
                if lines.insert(n, text).is_some_and(|old| old != text) {
                    return vec![];
                }
            }
        }
        if !plain_method(main, &lines)
            || !lines
                .get(&definitions[owner].start_line)
                .is_some_and(|s| s.trim_start().starts_with("class "))
        {
            return vec![];
        }
        // A class-level alias or callback registration can keep a method live
        // without spelling its name in the retained bodies. Preserve that link.
        let class_lines: BTreeMap<_, _> = lines
            .range(definitions[owner].start_line..=definitions[owner].end_line)
            .filter(|(n, _)| {
                !definitions
                    .iter()
                    .any(|d| d.container == Some(owner) && d.start_line <= **n && **n <= d.end_line)
            })
            .map(|(n, text)| (*n, *text))
            .collect();
        let class_uses: HashSet<_> = code_lines(&class_lines, &primary.path)
            .values()
            .flat_map(|line| identifiers(line))
            .collect();
        let mut changes = vec![];
        for (index, support) in original.results.iter().enumerate().skip(1) {
            if started.elapsed() > Duration::from_millis(50) {
                break;
            }
            let old = &support.excerpt;
            if old.path != primary.path
                || support.exact_name
                || support.lower_confidence
                || support.seen
                || support.tag.is_some()
                || !support.parts.is_empty()
                || old.outline
                || !old.omitted.is_empty()
                || support.sources.is_empty()
                || (old.start_line <= primary.end_line && primary.start_line <= old.end_line)
            {
                continue;
            }
            let members: Vec<_> = definitions
                .iter()
                .filter(|d| {
                    d.container == Some(owner)
                        && matches!(d.kind, DefinitionKind::Method)
                        && d.start_line <= old.end_line
                        && old.start_line <= d.end_line
                })
                .collect();
            if !(2..=8).contains(&members.len())
                || members.iter().any(|d| {
                    !d.complete
                        || d.start_line < old.start_line
                        || d.end_line > old.end_line
                        || !plain_method(d, &lines)
                        || definitions
                            .iter()
                            .filter(|other| other.container == Some(owner) && other.name == d.name)
                            .count()
                            != 1
                })
            {
                continue;
            }
            if !(old.start_line..=old.end_line).all(|n| {
                lines.get(&n).is_some_and(|text| {
                    old.shows_exact_line(&old.path, n, text)
                        && (members.iter().any(|d| d.start_line <= n && n <= d.end_line)
                            || text.trim().is_empty()
                            || text.trim_start().starts_with('#'))
                })
            }) {
                continue;
            }
            let chunks: Vec<_> = members
                .iter()
                .map(|d| Chunk {
                    path: old.path.clone(),
                    start_line: d.start_line,
                    end_line: d.end_line,
                    text: (d.start_line..=d.end_line)
                        .map(|n| lines[&n])
                        .collect::<Vec<_>>()
                        .join("\n"),
                    lexical_score: 0.0,
                })
                .collect();
            let uses: Vec<_> = chunks.iter().map(|c| names_and_uses(c).1).collect();
            let mut needed = identifiers(question);
            needed.extend(class_uses.iter().cloned());
            for excerpt in original
                .results
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != index)
                .map(|(_, r)| &r.excerpt)
                .chain(original.related.iter().map(|r| &r.excerpt))
            {
                let (names, refs) = names_and_uses(&as_chunk(excerpt));
                needed.extend(names);
                needed.extend(refs);
            }
            if reflective(&needed) || uses.iter().any(reflective) {
                continue;
            }
            // Remove only optional inbound callers. All other methods remain,
            // and any outward/transitive reference restores a caller too.
            let mut keep: Vec<bool> = members
                .iter()
                .zip(&uses)
                .map(|(d, refs)| !refs.contains(&main.name) || needed.contains(&d.name))
                .collect();
            loop {
                let before = keep.clone();
                for (retain, refs) in keep.iter().zip(&uses) {
                    if *retain {
                        needed.extend(refs.iter().cloned());
                    }
                }
                for (retain, d) in keep.iter_mut().zip(&members) {
                    *retain |= needed.contains(&d.name);
                }
                if keep == before {
                    break;
                }
            }
            if keep.iter().all(|v| *v) || keep.iter().all(|v| !*v) {
                continue;
            }
            let retained: Vec<_> = members
                .iter()
                .zip(&keep)
                .filter_map(|(d, k)| k.then_some(*d))
                .collect();
            let start = retained.iter().map(|d| d.start_line).min().unwrap();
            let end = retained.iter().map(|d| d.end_line).max().unwrap();
            // Never create a discontinuous excerpt or silently cut a body.
            if members
                .iter()
                .zip(&keep)
                .any(|(d, k)| !*k && d.start_line <= end && start <= d.end_line)
            {
                continue;
            }
            let result = &mut self.results[index];
            result.excerpt = SourceExcerpt {
                path: old.path.clone(),
                start_line: start,
                end_line: end,
                text: (start..=end)
                    .map(|n| lines[&n])
                    .collect::<Vec<_>>()
                    .join("\n"),
                symbol: Some(SymbolHeader {
                    name: retained[0].name.clone(),
                    line: start,
                    text: lines[&start].to_owned(),
                    detection: "syntax_declaration",
                    truncated: false,
                }),
                truncated: false,
                whole_file: false,
                definition_complete: true,
                definitions: retained.len(),
                omitted: vec![],
                outline: false,
                focus_line: start,
            };
            result.compact = None;
            result.sources = vec![as_chunk(&result.excerpt)];
            changes.push(DefinitionTrim {
                path: old.path.clone(),
                before: (old.start_line, old.end_line),
                after: (start, end),
                kept: retained.iter().map(|d| d.name.clone()).collect(),
                removed: members
                    .iter()
                    .zip(&keep)
                    .filter_map(|(d, k)| (!*k).then_some(d.name.clone()))
                    .collect(),
            });
        }
        if !changes.is_empty() {
            self.truncated = true;
            self.omitted = true;
            self.prune_related();
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation::NavigationPreparer;

    fn chunk(path: &str, text: &str, start: usize, end: usize) -> Chunk {
        Chunk {
            path: path.into(),
            start_line: start,
            end_line: end,
            text: text
                .split('\n')
                .skip(start - 1)
                .take(end - start + 1)
                .collect::<Vec<_>>()
                .join("\n"),
            lexical_score: 0.0,
        }
    }

    #[test]
    fn keeps_complete_click_parse_helper_without_neighboring_invoke() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/click/core.py"
        ));
        let path = "src/click/core.py";
        let corpus = vec![chunk(path, text, 1, text.split('\n').count())];
        let facts = NavigationPreparer::default().prepare(path, text);
        let nav = NavigationIndex::new([(path, &facts)]);
        let winners = vec![
            (chunk(path, text, 2111, 2136), 0.99),
            (chunk(path, text, 2029, 2110), 0.98),
        ];
        let q = "Where does subcommand resolution retry a missing command with the context token-normalization function?";
        let mut packet = build_packet_with_navigation(&corpus, &winners, q, &nav);
        packet.select_initial_lookup_support(q, &corpus);
        for index in 0..packet.results.len() {
            if let Some(lines) = packet.spare_lines(index, 0) {
                packet.grow(index, &lines);
            }
        }
        let primary = packet.results[0].excerpt.text.clone();
        let changes = packet.trim_lookup_callers(q, &corpus, &nav);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].removed, ["invoke"]);
        assert_eq!(changes[0].kept, ["parse_args"]);
        assert_eq!(packet.results[0].excerpt.text, primary);
        assert_eq!(
            (
                packet.results[1].excerpt.start_line,
                packet.results[1].excerpt.end_line
            ),
            (2029, 2041)
        );
        assert_eq!(
            packet.results[1].excerpt.text,
            chunk(path, text, 2029, 2041).text
        );
        assert!(packet.results[1].excerpt.definition_complete);
        assert!(packet.spare_lines(1, 0).unwrap().is_empty());
    }

    fn synthetic(source: &str, q: &str) -> (ContextPacket, Vec<DefinitionTrim>) {
        let path = "sample.py";
        let corpus = vec![chunk(path, source, 1, source.split('\n').count())];
        let facts = NavigationPreparer::default().prepare(path, source);
        let nav = NavigationIndex::new([(path, &facts)]);
        let defs = nav.definitions(path);
        let primary = defs.iter().find(|d| d.name == "primary_method").unwrap();
        let helper = defs.iter().find(|d| d.name == "helper_method").unwrap();
        let caller = defs.iter().find(|d| d.name == "caller_method").unwrap();
        let make_result = |start, end| {
            let c = chunk(path, source, start, end);
            ContextMatch {
                excerpt: SourceExcerpt {
                    path: path.into(),
                    start_line: start,
                    end_line: end,
                    text: c.text.clone(),
                    symbol: None,
                    truncated: false,
                    whole_file: false,
                    definition_complete: false,
                    definitions: 0,
                    omitted: vec![],
                    outline: false,
                    focus_line: start,
                },
                score: 0.99,
                lower_confidence: false,
                exact_name: false,
                tag: None,
                parts: vec![],
                compact: None,
                sources: vec![c],
                file_end: None,
                seen: false,
            }
        };
        let mut packet = ContextPacket {
            results: vec![
                make_result(primary.start_line, primary.end_line),
                make_result(helper.start_line, caller.end_line),
            ],
            related: vec![],
            truncated: false,
            omitted: false,
            dropped: vec![],
        };
        let before = serde_json::to_value(&packet).unwrap();
        let changes = packet.trim_lookup_callers(q, &corpus, &nav);
        if changes.is_empty() {
            assert_eq!(serde_json::to_value(&packet).unwrap(), before);
        }
        (packet, changes)
    }

    #[test]
    fn retains_transitive_requested_decorated_and_dynamic_support() {
        let base = "class Service:\n    def primary_method(self):\n        return self.helper_method()\n\n    def helper_method(self):\n        return 1\n\n    def caller_method(self):\n        return self.primary_method()\n";
        let q = "Where is the primary behavior implemented?";
        assert_eq!(synthetic(base, q).1.len(), 1);
        assert!(
            synthetic(&base.replace("return 1", "return self.caller_method()"), q)
                .1
                .is_empty()
        );
        assert!(
            synthetic(
                base,
                "Where does caller_method trigger the primary behavior?"
            )
            .1
            .is_empty()
        );
        assert!(
            synthetic(
                &base.replace(
                    "    def caller_method",
                    "    @logged\n    def caller_method"
                ),
                q
            )
            .1
            .is_empty()
        );
        assert!(
            synthetic(
                &base.replace(
                    "return self.helper_method()",
                    "return getattr(self, name)()"
                ),
                q
            )
            .1
            .is_empty()
        );
        assert!(
            synthetic(&format!("{base}    alias = caller_method\n"), q)
                .1
                .is_empty()
        );
        for broad in [
            "Fix the primary behavior",
            "Where are both implementations?",
            "Where are all callers?",
        ] {
            assert!(synthetic(base, broad).1.is_empty());
        }
    }
}
