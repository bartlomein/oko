//! Complete a short, already selected function before optional context growth.
//! The caller opts in for Lupa and accepts a proposal only if the native response fits.
use super::{ContextPacket, SourceExcerpt, SymbolHeader};
use crate::{
    navigation::{DefinitionKind, NavigationIndex, PARSED_FILE_BYTES},
    search::{self, Chunk},
};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

impl ContextPacket {
    /// Propose one atomic completion using parser boundaries and captured source.
    /// Never adds a new ranked result, replaces another result, or reads disk.
    /// Call on a clone: the caller must check the serialized native response cap.
    pub fn complete_selected_function(
        &mut self,
        index: usize,
        corpus: &[Chunk],
        navigation: &NavigationIndex,
    ) -> Option<usize> {
        const MAX_FUNCTION_LINES: usize = 64;
        const MAX_ADDED_LINES: usize = 48;
        let started = Instant::now();
        let result = self.results.get(index)?;
        let old = &result.excerpt;
        if result.seen
            || result.lower_confidence
            || old.whole_file
            || old.outline
            || !old.omitted.is_empty()
        {
            return None;
        }
        let definition = navigation
            .definitions(&old.path)
            .iter()
            .filter(|d| {
                d.complete
                    && matches!(d.kind, DefinitionKind::Function | DefinitionKind::Method)
                    && d.start_line <= old.start_line
                    && d.end_line >= old.end_line
            })
            .min_by_key(|d| d.end_line - d.start_line)?;
        let count = definition.end_line.checked_sub(definition.start_line)? + 1;
        let added = count.checked_sub(old.lines())?;
        if count > MAX_FUNCTION_LINES || added == 0 || added > MAX_ADDED_LINES {
            return None;
        }
        // Do not introduce duplicate source across ranked results.
        if self.results.iter().enumerate().any(|(i, other)| {
            i != index
                && !other.seen
                && other.excerpt.path == old.path
                && other.excerpt.start_line <= definition.end_line
                && other.excerpt.end_line >= definition.start_line
        }) {
            return None;
        }
        let mut lines = BTreeMap::new();
        let mut examined = 0usize;
        for chunk in corpus {
            if started.elapsed() > Duration::from_millis(50) {
                return None;
            }
            if chunk.path != old.path {
                continue;
            }
            examined = examined.checked_add(chunk.text.len())?;
            if examined > PARSED_FILE_BYTES {
                return None;
            }
            for (line, text) in search::chunk_lines(chunk)? {
                if (definition.start_line..=definition.end_line).contains(&line)
                    && lines
                        .insert(line, text)
                        .is_some_and(|previous| previous != text)
                {
                    return None;
                }
            }
        }
        if lines.len() != count
            || !(old.start_line..=old.end_line).all(|line| {
                lines
                    .get(&line)
                    .is_some_and(|text| old.shows_exact_line(&old.path, line, text))
            })
        {
            return None;
        }
        let text = lines.values().copied().collect::<Vec<_>>().join("\n");
        let complete = SourceExcerpt {
            path: old.path.clone(),
            start_line: definition.start_line,
            end_line: definition.end_line,
            text,
            symbol: Some(SymbolHeader {
                name: definition.name.clone(),
                line: definition.start_line,
                text: lines[&definition.start_line].to_owned(),
                detection: "syntax_declaration",
                truncated: false,
            }),
            truncated: false,
            whole_file: false,
            definition_complete: true,
            definitions: 1,
            omitted: vec![],
            outline: false,
            focus_line: old.focus_line,
        };
        // Absorb only exact, completely covered related evidence. Other support survives.
        self.related.retain(|related| {
            !(related.excerpt.path == complete.path
                && related.excerpt.omitted.is_empty()
                && related.excerpt.text.split('\n').count() == related.excerpt.lines()
                && (related.excerpt.start_line..=related.excerpt.end_line)
                    .zip(related.excerpt.text.split('\n'))
                    .all(|(line, text)| complete.shows_exact_line(&complete.path, line, text)))
        });
        self.results[index].excerpt = complete;
        self.results[index].compact = None;
        Some(added)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{context::build_packet_with_navigation, navigation::NavigationPreparer};

    const SOURCE: &str = "export const chooseJob = async ({\n  jobs,\n  active,\n}) => {\n  const index = jobs.indexOf(active);\n  if (index < 0) {\n    return null;\n  }\n  return { job: jobs[index + 1], secret: '' };\n};\n";

    fn fixture(source: &str) -> (Vec<Chunk>, NavigationIndex, ContextPacket) {
        let corpus = vec![Chunk {
            path: "jobs.ts".into(),
            start_line: 1,
            end_line: source.lines().count(),
            text: source.trim_end().into(),
            lexical_score: 0.0,
        }];
        let facts = NavigationPreparer::default().prepare("jobs.ts", source);
        let nav = NavigationIndex::new([("jobs.ts", &facts)]);
        let mut packet = build_packet_with_navigation(
            &corpus,
            &[(corpus[0].clone(), 0.9)],
            "choose next job",
            &nav,
        );
        let pick = &mut packet.results[0].excerpt;
        pick.start_line = 5;
        pick.end_line = 6;
        pick.text = source
            .lines()
            .skip(4)
            .take(2)
            .collect::<Vec<_>>()
            .join("\n");
        pick.truncated = true;
        pick.whole_file = false;
        pick.definition_complete = false;
        pick.definitions = 0;
        pick.focus_line = 5;
        (corpus, nav, packet)
    }

    #[test]
    fn completes_multiline_arrow_including_return_tail_from_snapshot() {
        let (corpus, nav, mut packet) = fixture(SOURCE);
        assert_eq!(packet.complete_selected_function(0, &corpus, &nav), Some(8));
        assert_eq!(packet.results[0].excerpt.text, SOURCE.trim_end());
        assert!(packet.results[0].excerpt.definition_complete);
        assert!(!packet.results[0].excerpt.truncated);
        assert_eq!(packet.complete_selected_function(0, &corpus, &nav), None);
    }

    #[test]
    fn complete_local_constant_does_not_mean_its_enclosing_function_is_complete() {
        let (corpus, nav, mut packet) = fixture(SOURCE);
        let e = &mut packet.results[0].excerpt;
        e.end_line = 5;
        e.text = SOURCE.lines().nth(4).unwrap().into();
        e.definition_complete = true;
        e.definitions = 1;
        e.truncated = false;
        assert_eq!(packet.complete_selected_function(0, &corpus, &nav), Some(9));
        assert_eq!(packet.results[0].excerpt.text, SOURCE.trim_end());
    }

    #[test]
    fn missing_conflicting_or_modified_source_abstains_without_mutation() {
        let (corpus, nav, packet) = fixture(SOURCE);
        for variant in 0..3 {
            let mut chunks = corpus.clone();
            if variant == 0 {
                chunks[0].text = SOURCE.lines().take(7).collect::<Vec<_>>().join("\n");
                chunks[0].end_line = 7;
            }
            if variant == 1 {
                let mut conflict = corpus[0].clone();
                conflict.text = conflict.text.replace("secret", "public");
                chunks.push(conflict);
            }
            if variant == 2 {
                chunks[0].text = chunks[0].text.replace("index < 0", "index < 2");
            }
            let mut actual = packet.clone();
            assert_eq!(actual.complete_selected_function(0, &chunks, &nav), None);
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(&packet).unwrap()
            );
        }
    }

    #[test]
    fn seen_low_confidence_abridged_and_overlapping_results_abstain() {
        let (corpus, nav, packet) = fixture(SOURCE);
        for variant in 0..5 {
            let mut actual = packet.clone();
            match variant {
                0 => actual.results[0].seen = true,
                1 => actual.results[0].lower_confidence = true,
                2 => actual.results[0].excerpt.omitted = vec![(6, 6)],
                3 => actual.results[0].excerpt.outline = true,
                _ => actual.results.push(actual.results[0].clone()),
            }
            let before = serde_json::to_value(&actual).unwrap();
            assert_eq!(actual.complete_selected_function(0, &corpus, &nav), None);
            assert_eq!(serde_json::to_value(actual).unwrap(), before);
        }
    }

    #[test]
    fn large_or_unparsed_function_abstains() {
        let large = SOURCE.replace(
            "  return { job:",
            &("  // padding\n".repeat(70) + "  return { job:"),
        );
        let (corpus, nav, mut packet) = fixture(&large);
        assert_eq!(packet.complete_selected_function(0, &corpus, &nav), None);
        let (corpus, _, mut packet) = fixture(SOURCE);
        let empty = NavigationIndex::new(std::iter::empty());
        assert_eq!(packet.complete_selected_function(0, &corpus, &empty), None);
    }
}
