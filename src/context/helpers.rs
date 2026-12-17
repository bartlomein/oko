//! An opt-in packing cue, not Rust method resolution. An already accepted,
//! short chunk may support a receiver call in the shown primary evidence.
//! Autoderef, traits and receiver types remain unresolved and are labelled so.
use super::{
    ContextPacket, RELATED_LIMIT, RELATED_LINES, RelatedDefinition, SourceExcerpt, SourceLocation,
    SymbolHeader,
};
use crate::{
    navigation::PARSED_FILE_BYTES,
    search::{self, Chunk},
};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use tree_sitter::{Node, ParseOptions, Parser};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PossibleHelper {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub call_site: SourceLocation,
    pub name: String,
}

struct Method {
    name: String,
    start: usize,
    end: usize,
    header: usize,
    scope: usize,
    eligible: bool,
}
struct Call {
    name: String,
    line: usize,
    scope: usize,
    start: usize,
    end: usize,
}
fn end_line(node: Node<'_>) -> usize {
    node.end_position().row + usize::from(node.end_position().column != 0)
}
fn module_scope(mut node: Node<'_>) -> usize {
    while let Some(parent) = node.parent() {
        if parent.kind() == "mod_item" {
            return parent.start_byte() + 1;
        }
        node = parent;
    }
    0
}
fn attribute_start(node: Node<'_>) -> usize {
    let mut first = node.start_position().row + 1;
    let mut previous = node.prev_named_sibling();
    while let Some(item) = previous {
        match item.kind() {
            "attribute_item" => first = item.start_position().row + 1,
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        previous = item.prev_named_sibling();
    }
    first
}
fn method_eligible(node: Node<'_>) -> bool {
    let Some(parent) = node.parent().and_then(|n| n.parent()) else {
        return false;
    };
    if parent.kind() != "impl_item" || parent.child_by_field_name("trait").is_some() {
        return false;
    }
    // A detached method must not hide a conditional impl or enclosing module.
    let mut ancestor = Some(parent);
    while let Some(item) = ancestor {
        if matches!(item.kind(), "impl_item" | "mod_item")
            && attribute_start(item) < item.start_position().row + 1
        {
            return false;
        }
        if matches!(item.kind(), "function_item" | "closure_expression") {
            return false;
        }
        ancestor = item.parent();
    }
    node.child_by_field_name("parameters")
        .is_some_and(|parameters| {
            let mut cursor = parameters.walk();
            parameters
                .named_children(&mut cursor)
                .any(|p| p.kind() == "self_parameter")
        })
}

impl ContextPacket {
    /// Add at most the existing related-evidence allowance, after the caller's
    /// initial byte fit and before optional growth. `accepted` must contain only
    /// finite, above-cutoff model judgements from this request; this function
    /// neither reranks nor interprets lexical scores as model acceptance.
    ///
    /// Only a primary excerpt's real AST receiver calls can nominate a unique
    /// same-module inherent method. A shared name is a possible support cue,
    /// never proof that Rust resolves this receiver to the method. The entire
    /// already-scored chunk (at most RELATED_LINES) preserves nearby evidence.
    pub fn add_possible_rust_helpers(
        &mut self,
        corpus: &[Chunk],
        accepted: &[(Chunk, f64)],
    ) -> Vec<PossibleHelper> {
        let started = Instant::now();
        let Some(primary) = self.results.first().filter(|r| !r.seen) else {
            return vec![];
        };
        if !primary.excerpt.path.ends_with(".rs") || self.related.len() >= RELATED_LIMIT {
            return vec![];
        }
        let path = primary.excerpt.path.clone();
        let mut lines = BTreeMap::new();
        let mut examined_bytes = 0;
        for chunk in corpus {
            if started.elapsed() > Duration::from_millis(50) {
                return vec![];
            }
            if chunk.path != path {
                continue;
            }
            // Bound work before inserting duplicate source or allocating a
            // reconstruction; heavy overlap is grounds to abstain, too.
            examined_bytes += chunk.text.len();
            if examined_bytes > PARSED_FILE_BYTES {
                return vec![];
            }
            let Some(chunk_lines) = search::chunk_lines(chunk) else {
                return vec![];
            };
            for (line, text) in chunk_lines {
                if lines.len() >= 32_768 || started.elapsed() > Duration::from_millis(50) {
                    return vec![];
                }
                if lines.insert(line, text).is_some_and(|old| old != text) {
                    return vec![];
                }
            }
        }
        let Some((&last, _)) = lines.last_key_value() else {
            return vec![];
        };
        if last != lines.len()
            || lines.values().map(|s| s.len() + 1).sum::<usize>() > PARSED_FILE_BYTES
        {
            return vec![];
        }
        let text = lines.values().copied().collect::<Vec<_>>().join("\n");
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .is_err()
        {
            return vec![];
        }
        let mut cancel =
            |_: &tree_sitter::ParseState| started.elapsed() > Duration::from_millis(50);
        let mut read = |offset: usize, _: tree_sitter::Point| &text.as_bytes()[offset..];
        let Some(tree) = parser.parse_with_options(
            &mut read,
            None,
            Some(ParseOptions::new().progress_callback(&mut cancel)),
        ) else {
            return vec![];
        };
        if tree.root_node().has_error() {
            return vec![];
        }
        let mut stack = vec![tree.root_node()];
        let (mut methods, mut calls) = (Vec::new(), Vec::new());
        let mut visited = 0;
        while let Some(node) = stack.pop() {
            visited += 1;
            if visited > 32_768 || started.elapsed() > Duration::from_millis(50) {
                return vec![];
            }
            if matches!(node.kind(), "function_item" | "function_signature_item") {
                if let Some(name) = node.child_by_field_name("name") {
                    methods.push(Method {
                        name: text[name.byte_range()].to_owned(),
                        start: node.start_position().row + 1,
                        end: end_line(node),
                        header: attribute_start(node),
                        scope: module_scope(node),
                        eligible: node.kind() == "function_item" && method_eligible(node),
                    });
                }
            } else if node.kind() == "call_expression" {
                let mut function = node.child_by_field_name("function");
                if let Some(generic) = function.filter(|n| n.kind() == "generic_function") {
                    function = generic.child_by_field_name("function");
                }
                if let Some(field) = function
                    .filter(|n| n.kind() == "field_expression")
                    .and_then(|n| n.child_by_field_name("field"))
                {
                    let line = field.start_position().row + 1;
                    let start = node.start_position().row + 1;
                    let end = end_line(node);
                    // Match original source lines, not only line numbers: a
                    // shortened single line may no longer show the call.
                    if (start..=end)
                        .all(|line| primary.excerpt.shows_exact_line(&path, line, lines[&line]))
                        && calls.len() < 64
                    {
                        calls.push(Call {
                            name: text[field.byte_range()].to_owned(),
                            line,
                            scope: module_scope(node),
                            start,
                            end,
                        });
                    }
                }
            }
            let mut cursor = node.walk();
            let children: Vec<_> = node.named_children(&mut cursor).collect();
            stack.extend(children.into_iter().rev());
        }
        // Only the Lupa helper path prepares this alternative. Preserve every
        // accepted primary source range, but give back surrounding widening
        // before sacrificing supporting definitions. Complete a partially shown
        // eligible method from the verified snapshot; never infer dispatch.
        let primary = &mut self.results[0];
        if !primary.exact_name
            && !primary.excerpt.whole_file
            && primary.excerpt.omitted.is_empty()
            && !primary.sources.is_empty()
        {
            let start = primary.sources.iter().map(|c| c.start_line).min().unwrap();
            let end = primary.sources.iter().map(|c| c.end_line).max().unwrap();
            let mut from = start.max(primary.excerpt.start_line);
            let mut to = end.min(primary.excerpt.end_line);
            for method in &methods {
                if method.eligible && method.header <= to && method.end >= from {
                    from = from.min(method.header);
                    to = to.max(method.end);
                }
            }
            // Complete the trailing method already partly displayed, rather
            // than treating its overlap as a reason to omit its remaining body.
            for method in &methods {
                if method.eligible
                    && method.start <= primary.excerpt.end_line
                    && method.end > primary.excerpt.end_line
                    && method.start >= from
                    && method.end - method.start < RELATED_LINES
                {
                    to = to.max(method.end);
                }
            }
            if from <= to
                && from <= primary.excerpt.focus_line
                && primary.excerpt.focus_line <= to
                && to <= last
            {
                let mut compact = primary.excerpt.clone();
                compact.start_line = from;
                compact.end_line = to;
                compact.text = (from..=to)
                    .map(|n| lines[&n])
                    .collect::<Vec<_>>()
                    .join("\n");
                compact.truncated = true;
                compact.whole_file = false;
                compact.definition_complete = false;
                compact.definitions = 0;
                if compact.text.len() < primary.excerpt.text.len() {
                    primary.compact = Some(compact);
                }
            }
        }
        let mut candidates: Vec<_> = accepted
            .iter()
            .filter(|(c, score)| {
                c.path == path
                    && score.is_finite()
                    && c.start_line > 0
                    && c.end_line >= c.start_line
                    && c.end_line - c.start_line < RELATED_LINES
            })
            .collect();
        candidates.sort_by(|(a, sa), (b, sb)| {
            sb.total_cmp(sa).then_with(|| search::compare_chunks(a, b))
        });
        let mut added = Vec::new();
        for (chunk, _) in candidates {
            if self.related.len() >= RELATED_LIMIT {
                break;
            }
            let Some(source) = search::chunk_lines(chunk) else {
                continue;
            };
            if !source
                .into_iter()
                .all(|(line, value)| lines.get(&line) == Some(&value))
            {
                continue;
            }
            let Some((method, call)) = calls.iter().find_map(|call| {
                let mut matching = methods
                    .iter()
                    .filter(|m| m.name == call.name && m.scope == call.scope);
                let method = matching.next()?;
                (matching.next().is_none()
                    && method.eligible
                    && chunk.start_line <= method.header
                    && method.end <= chunk.end_line)
                    .then_some((method, call))
            }) else {
                continue;
            };
            // Do not add duplicate or overlapping source, including a partial
            // excerpt. Such overlaps remain ordinary fitting's responsibility.
            if self.results.iter().any(|r| {
                (chunk.start_line..=chunk.end_line).any(|line| r.excerpt.shows(&path, line))
            }) || self.related.iter().any(|r| {
                (chunk.start_line..=chunk.end_line).any(|line| r.excerpt.shows(&path, line))
            }) {
                continue;
            }
            let call_site = SourceLocation {
                path: path.clone(),
                line: call.line,
            };
            let helper = PossibleHelper {
                path: path.clone(),
                start_line: chunk.start_line,
                end_line: chunk.end_line,
                call_site: call_site.clone(),
                name: method.name.clone(),
            };
            self.related.push(RelatedDefinition {
                excerpt: SourceExcerpt {
                    path: path.clone(),
                    start_line: chunk.start_line,
                    end_line: chunk.end_line,
                    text: chunk.text.clone(),
                    symbol: Some(SymbolHeader {
                        name: method.name.clone(),
                        line: method.start,
                        text: lines[&method.start].to_owned(),
                        detection: "syntax_declaration",
                        truncated: false,
                    }),
                    // A scored chunk may contain surrounding declarations or
                    // an impl boundary. Do not advertise a whole definition.
                    truncated: true,
                    whole_file: false,
                    definition_complete: false,
                    definitions: 0,
                    omitted: vec![],
                    outline: false,
                    focus_line: method.start,
                },
                relation: "possible_rust_helper",
                ambiguous: true,
                candidate_count: 1,
                referenced_from: vec![call_site],
                target: None,
                anchor_proof: (call.start..=call.end)
                    .map(|line| {
                        (
                            SourceLocation {
                                path: path.clone(),
                                line,
                            },
                            lines[&line].to_owned(),
                        )
                    })
                    .collect(),
            });
            self.truncated = true;
            added.push(helper);
        }
        added
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ContextMatch;

    fn chunk(text: &str, start: usize, end: usize) -> Chunk {
        Chunk {
            path: "sample.rs".into(),
            start_line: start,
            end_line: end,
            text: text
                .lines()
                .skip(start - 1)
                .take(end - start + 1)
                .collect::<Vec<_>>()
                .join("\n"),
            lexical_score: 0.0,
        }
    }
    fn fixture(
        text: &str,
        call: &str,
        definition: &str,
    ) -> (Vec<Chunk>, Vec<(Chunk, f64)>, ContextPacket) {
        let all = chunk(text, 1, text.lines().count());
        let call_line = text.lines().position(|line| line.contains(call)).unwrap() + 1;
        let definition_line = text
            .lines()
            .position(|line| line.contains(definition))
            .unwrap()
            + 1;
        let candidate = chunk(text, definition_line, definition_line + 2);
        let primary = SourceExcerpt {
            path: "sample.rs".into(),
            start_line: call_line,
            end_line: call_line,
            text: text.lines().nth(call_line - 1).unwrap().into(),
            symbol: None,
            truncated: true,
            whole_file: false,
            definition_complete: false,
            definitions: 0,
            omitted: vec![],
            outline: false,
            focus_line: call_line,
        };
        let packet = ContextPacket {
            results: vec![ContextMatch {
                excerpt: primary,
                score: 0.9,
                lower_confidence: false,
                exact_name: false,
                tag: None,
                parts: vec![],
                compact: None,
                sources: vec![],
                file_end: None,
                seen: false,
            }],
            related: vec![],
            truncated: true,
            omitted: false,
            dropped: vec![],
        };
        (vec![all], vec![(candidate, 0.8)], packet)
    }
    #[test]
    fn budget_uses_verified_primary_alternative_before_dropping_helper() {
        let padding = "    // unrelated surrounding context\n".repeat(70);
        let source = SOURCE.replace("fn route", &format!("{padding}fn route"));
        let (corpus, accepted, mut packet) = fixture(&source, "value.inspect", "fn inspect");
        let route = source
            .lines()
            .position(|l| l.starts_with("fn route"))
            .unwrap()
            + 1;
        packet.results[0].sources = vec![chunk(&source, route, route + 2)];
        packet.results[0].excerpt.start_line = 7;
        packet.results[0].excerpt.end_line = route + 2;
        packet.results[0].excerpt.text = chunk(&source, 7, route + 2).text;
        assert_eq!(
            packet.add_possible_rust_helpers(&corpus, &accepted).len(),
            1
        );
        let compact = packet.results[0].compact.clone().unwrap();
        assert_eq!(compact.text, chunk(&source, route, route + 2).text);
        let mut wanted = packet.clone();
        wanted.results[0].excerpt = compact;
        let budget = serde_json::to_vec(&wanted).unwrap().len() + 20;
        packet.fit_to_budget(budget);
        assert_eq!(packet.related.len(), 1);
        assert!(packet.results[0].excerpt.text.contains("value.inspect();"));
        assert!(!packet.results[0].excerpt.text.contains("unrelated"));
        assert!(serde_json::to_vec(&packet).unwrap().len() <= budget);
        packet.fit_to_budget(44);
        assert!(packet.related.is_empty());
    }

    const SOURCE: &str = "struct Parcel;\nimpl Parcel {\n    fn inspect(&self) -> bool {\n        true\n    }\n}\nfn route(value: Parcel) {\n    value.inspect();\n}";

    #[test]
    fn accepted_short_method_is_possible_not_resolved_and_keeps_exact_source() {
        let (corpus, accepted, mut packet) = fixture(SOURCE, "value.inspect", "fn inspect");
        let added = packet.add_possible_rust_helpers(&corpus, &accepted);
        assert_eq!(added.len(), 1);
        assert_eq!(
            (
                added[0].start_line,
                added[0].end_line,
                added[0].call_site.line
            ),
            (3, 5, 8)
        );
        assert_eq!(packet.related[0].excerpt.text, accepted[0].0.text);
        assert!(packet.related[0].ambiguous);
        assert!(
            packet
                .render_text()
                .contains("Possible helper (receiver unresolved) referenced from sample.rs:8")
        );
        assert!(!packet.render_text().contains("resolved_definition"));
        assert!(
            packet
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
        packet.fit_to_budget(16_000);
        assert_eq!(packet.related.len(), 1);
    }

    #[test]
    fn no_judged_candidate_or_nonfinite_score_adds_nothing() {
        let (corpus, mut accepted, mut packet) = fixture(SOURCE, "value.inspect", "fn inspect");
        assert!(packet.add_possible_rust_helpers(&corpus, &[]).is_empty());
        accepted[0].1 = f64::NAN;
        assert!(
            packet
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
    }

    #[test]
    fn text_mentions_and_omitted_or_stubbed_calls_are_not_evidence() {
        for replacement in [
            "// value.inspect();",
            "let text = \"value.inspect()\";",
            "let text = r#\"value.inspect()\"#;",
        ] {
            let source = SOURCE.replace("value.inspect();", replacement);
            let (corpus, accepted, mut packet) = fixture(&source, "value.inspect", "fn inspect");
            assert!(
                packet
                    .add_possible_rust_helpers(&corpus, &accepted)
                    .is_empty()
            );
        }
        let (corpus, accepted, mut packet) = fixture(SOURCE, "value.inspect", "fn inspect");
        packet.results[0].seen = true;
        assert!(
            packet
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
        packet.results[0].seen = false;
        packet.results[0].excerpt.omitted.push((8, 8));
        assert!(
            packet
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
    }

    #[test]
    fn duplicate_names_traits_and_sibling_modules_abstain() {
        for source in [
            format!("{SOURCE}\nstruct Other; impl Other {{ fn inspect(&self) {{}} }}"),
            format!("{SOURCE}\ntrait Other {{ fn inspect(&self); }}"),
            SOURCE.replace("impl Parcel", "impl Inspect for Parcel"),
            SOURCE
                .replace("struct Parcel;\nimpl", "mod other { struct Parcel;\nimpl")
                .replace("\nfn route", "\n}\nfn route"),
            SOURCE.replace("impl Parcel", "#[cfg(unix)]\nimpl Parcel"),
        ] {
            let (corpus, accepted, mut packet) = fixture(&source, "value.inspect", "fn inspect");
            assert!(
                packet
                    .add_possible_rust_helpers(&corpus, &accepted)
                    .is_empty(),
                "{source}"
            );
        }
    }

    #[test]
    fn malformed_missing_conflicting_or_mismatched_source_abstains() {
        let (mut corpus, accepted, mut packet) = fixture(SOURCE, "value.inspect", "fn inspect");
        corpus[0].start_line = 2;
        corpus[0].end_line += 1;
        assert!(
            packet
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
        let (mut corpus, accepted, mut packet) = fixture(SOURCE, "value.inspect", "fn inspect");
        let mut conflicting = accepted[0].0.clone();
        conflicting.text = conflicting.text.replace("true", "false");
        corpus.push(conflicting.clone());
        assert!(
            packet
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
        let (corpus, mut accepted, mut packet) = fixture(SOURCE, "value.inspect", "fn inspect");
        accepted[0].0 = conflicting;
        assert!(
            packet
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
        let invalid = SOURCE.replace("true", "let =");
        let (corpus, accepted, mut packet) = fixture(&invalid, "value.inspect", "fn inspect");
        assert!(
            packet
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
    }

    #[test]
    fn partial_definitions_oversized_chunks_and_existing_overlap_abstain() {
        let (corpus, mut accepted, mut packet) = fixture(SOURCE, "value.inspect", "fn inspect");
        accepted[0].0 = chunk(SOURCE, 3, 4);
        assert!(
            packet
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
        let source = SOURCE.replace("        true", &format!("{}        true", "\n".repeat(35)));
        let (corpus, mut accepted, mut packet) = fixture(&source, "value.inspect", "fn inspect");
        accepted[0].0 = chunk(&source, 3, 40);
        assert!(
            packet
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
        let (corpus, accepted, mut packet) = fixture(SOURCE, "value.inspect", "fn inspect");
        let mut overlap = packet.results[0].clone();
        overlap.excerpt.start_line = 4;
        overlap.excerpt.end_line = 4;
        packet.results.push(overlap);
        assert!(
            packet
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
    }

    #[test]
    fn generic_receiver_syntax_and_scored_neighbor_code_are_preserved() {
        let source = SOURCE
            .replace("fn inspect(&self)", "fn inspect<T>(&self)")
            .replace("value.inspect();", "value.inspect::<u8>();")
            .replace(
                "\n}\nfn route",
                "\n}\nfn adjacent() {\n    useful();\n}\nfn route",
            );
        let (corpus, mut accepted, mut packet) = fixture(&source, "value.inspect", "fn inspect");
        accepted[0].0 = chunk(&source, 3, 9);
        let added = packet.add_possible_rust_helpers(&corpus, &accepted);
        assert_eq!(added.len(), 1);
        assert!(packet.related[0].excerpt.text.contains("useful();"));
        assert_eq!(packet.related[0].excerpt.end_line, 9);
    }

    #[test]
    fn new_relation_prunes_when_actual_anchor_line_is_removed() {
        let (corpus, accepted, mut packet) = fixture(SOURCE, "value.inspect", "fn inspect");
        assert_eq!(
            packet.add_possible_rust_helpers(&corpus, &accepted).len(),
            1
        );
        packet.results[0].excerpt.omitted.push((8, 8));
        packet.prune_related();
        assert!(packet.related.is_empty());
    }

    #[test]
    fn a_cut_single_line_call_tail_cannot_nominate_or_keep_a_helper() {
        let source = SOURCE.replace(
            "    value.inspect();",
            &format!("    /* {} */ value.inspect();", "padding ".repeat(100)),
        );
        let (corpus, accepted, mut packet) = fixture(&source, "value.inspect", "fn inspect");
        let mut shortened = packet.clone();
        assert!(shortened.results[0].excerpt.shrink());
        assert!(!shortened.results[0].excerpt.text.contains("value.inspect"));
        assert!(
            shortened
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
        assert_eq!(
            packet.add_possible_rust_helpers(&corpus, &accepted).len(),
            1
        );
        assert!(packet.results[0].excerpt.shrink());
        packet.prune_related();
        assert!(packet.related.is_empty());
    }

    #[test]
    fn reconstruction_budget_rejects_large_or_heavily_overlapping_input() {
        let source = format!("{SOURCE}\n// {}", "x".repeat(PARSED_FILE_BYTES));
        let (corpus, accepted, mut packet) = fixture(&source, "value.inspect", "fn inspect");
        assert!(
            packet
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
        let (mut corpus, accepted, mut packet) = fixture(SOURCE, "value.inspect", "fn inspect");
        let count = PARSED_FILE_BYTES / corpus[0].text.len() + 1;
        corpus = vec![corpus[0].clone(); count];
        assert!(
            packet
                .add_possible_rust_helpers(&corpus, &accepted)
                .is_empty()
        );
        assert!(packet.related.is_empty());
    }

    #[test]
    fn existing_two_related_slots_bound_recovery_and_fitting_keeps_primary() {
        let source = "struct Parcel;\nimpl Parcel {\n fn first(&self) {\n  work();\n }\n fn second(&self) {\n  work();\n }\n fn third(&self) {\n  work();\n }\n}\nfn route(value: Parcel) {\n value.first(); value.second(); value.third();\n}";
        let (corpus, _, mut packet) = fixture(source, "value.first", "fn first");
        let accepted = vec![
            (chunk(source, 3, 5), 0.7),
            (chunk(source, 6, 8), 0.8),
            (chunk(source, 9, 11), 0.9),
        ];
        let added = packet.add_possible_rust_helpers(&corpus, &accepted);
        assert_eq!(
            added.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(),
            ["third", "second"]
        );
        let budget = serde_json::to_vec(&packet).unwrap().len();
        let mut secondary = packet.results[0].clone();
        secondary.excerpt.path = "unrelated.rs".into();
        secondary.excerpt.text = "large secondary evidence".repeat(200);
        packet.results.push(secondary);
        packet.fit_to_budget(budget);
        assert_eq!(packet.results.len(), 1);
        assert_eq!(
            packet.results[0].excerpt.text,
            " value.first(); value.second(); value.third();"
        );
        assert_eq!(packet.related.len(), 2);
        assert!(serde_json::to_vec(&packet).unwrap().len() <= budget);
    }
}
