//! Bounded implementation lookups may omit long comment-only blocks after
//! fitting. Every executable line, string, candidate and source order survives.
use super::selective::lookup_request;
use super::*;
use std::time::{Duration, Instant};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentTrim {
    path: String,
    removed: Vec<(usize, usize)>,
    comment_bytes: usize,
}

/// A file rebuilt from its chunks: its lines by number, and the numbers of
/// the lines that hold only a comment.
type ParsedLines = (BTreeMap<usize, String>, BTreeSet<usize>);

impl ContextPacket {
    pub fn trim_lookup_comments(&mut self, question: &str, corpus: &[Chunk]) -> Vec<CommentTrim> {
        static DOCUMENTATION: OnceLock<Regex> = OnceLock::new();
        if !lookup_request(question) || DOCUMENTATION.get_or_init(|| Regex::new(
            r"(?i)\b(?:docs?|documented|documentation|comments?|docstrings?|licenses?|pragmas?|annotations?|examples?|rationale|warnings?|deprecated|contracts?)\b"
        ).unwrap()).is_match(question) || self.results.iter().flat_map(|r| &r.parts).collect::<HashSet<_>>().len() > 1 { return vec![]; }
        let started = Instant::now();
        let mut parsed: HashMap<String, Option<ParsedLines>> = HashMap::new();
        let mut changes = vec![];
        for result in &mut self.results {
            if started.elapsed() > Duration::from_millis(150) {
                break;
            }
            let old = &result.excerpt;
            if result.seen || old.outline || !old.omitted.is_empty() || old.truncated {
                continue;
            }
            let entry = parsed.entry(old.path.clone()).or_insert_with(|| {
                let mut lines = BTreeMap::new();
                let mut bytes = 0;
                for c in corpus.iter().filter(|c| c.path == old.path) {
                    bytes += c.text.len();
                    if bytes > crate::navigation::PARSED_FILE_BYTES * 2 {
                        return None;
                    }
                    for (n, text) in crate::search::chunk_lines(c)? {
                        if lines
                            .insert(n, text.to_owned())
                            .is_some_and(|previous| previous != text)
                        {
                            return None;
                        }
                    }
                }
                if lines.is_empty() || lines.keys().copied().ne(1..=lines.len()) {
                    return None;
                }
                let text = lines.values().cloned().collect::<Vec<_>>().join("\n");
                let comments = crate::navigation::comment_only_lines(&old.path, &text)?;
                Some((lines, comments))
            });
            let Some((lines, comments)) = entry else {
                continue;
            };
            // Require exact contiguous source before changing its representation.
            if old.text.split('\n').count() != old.lines()
                || !(old.start_line..=old.end_line).all(|n| {
                    lines
                        .get(&n)
                        .is_some_and(|line| old.shows_exact_line(&old.path, n, line))
                })
            {
                continue;
            }
            let mut ranges: Vec<(usize, usize)> = vec![];
            for &n in comments.range(old.start_line..=old.end_line) {
                if let Some((_, end)) = ranges.last_mut()
                    && *end + 1 == n
                {
                    *end = n;
                } else {
                    ranges.push((n, n));
                }
            }
            ranges.retain(|&(a, b)| {
                // Never cut a comment block at an excerpt boundary, or emit a
                // trailing omission that the generic source renderer cannot show.
                if b >= old.end_line
                    || a > 1 && comments.contains(&(a - 1))
                    || comments.contains(&(b + 1))
                {
                    return false;
                }
                let text = (a..=b)
                    .map(|n| lines[&n].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                b - a + 1 >= 3
                    && text.len() >= 160
                    && ![
                        "go:",
                        "eslint",
                        "@ts-",
                        "istanbul",
                        "noinspection",
                        "#pragma",
                        "# type:",
                    ]
                    .iter()
                    .any(|directive| text.contains(directive))
            });
            if ranges.is_empty() {
                continue;
            }
            let hidden: BTreeSet<_> = ranges.iter().flat_map(|&(a, b)| a..=b).collect();
            let comment_bytes = hidden.iter().map(|n| lines[n].len() + 1).sum();
            let excerpt = &mut result.excerpt;
            excerpt.text = (excerpt.start_line..=excerpt.end_line)
                .filter(|n| !hidden.contains(n))
                .map(|n| lines[&n].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            excerpt.omitted = ranges.clone();
            // Do not call a source excerpt complete when its comments are absent.
            excerpt.whole_file = false;
            excerpt.definition_complete = false;
            excerpt.definitions = 0;
            result.compact = None;
            changes.push(CommentTrim {
                path: excerpt.path.clone(),
                removed: ranges,
                comment_bytes,
            });
        }
        if !changes.is_empty() {
            self.omitted = true;
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn comments() -> String {
        "// A long explanatory comment about the implementation and its ordinary behavior.\n"
            .repeat(4)
    }
    fn packet(path: &str, text: &str) -> (ContextPacket, Vec<Chunk>) {
        let c = Chunk {
            path: path.into(),
            start_line: 1,
            end_line: text.split('\n').count(),
            text: text.into(),
            lexical_score: 0.0,
        };
        let mut p = build_packet(std::slice::from_ref(&c), &[(c.clone(), 0.99)], "");
        p.results[0].excerpt = SourceExcerpt {
            path: path.into(),
            start_line: 1,
            end_line: c.end_line,
            text: text.into(),
            symbol: None,
            truncated: false,
            whole_file: true,
            definition_complete: false,
            definitions: 0,
            omitted: vec![],
            outline: false,
            focus_line: 1,
        };
        (p, vec![c])
    }
    #[test]
    fn preserves_every_noncomment_line_and_accurate_line_numbers() {
        let source = format!("export function sample() {{\n{}return 1;\n}}", comments());
        let (mut p, c) = packet("sample.ts", &source);
        assert_eq!(
            p.trim_lookup_comments("Where does sample return a value?", &c)
                .len(),
            1
        );
        assert_eq!(p.results[0].excerpt.omitted, [(2, 5)]);
        assert_eq!(
            p.results[0].excerpt.text,
            "export function sample() {\nreturn 1;\n}"
        );
        assert!(p.render_text().contains("6\treturn 1;"));
        assert!(
            p.results[0]
                .excerpt
                .shows_exact_line("sample.ts", 6, "return 1;")
        );
        assert!(!p.results[0].excerpt.shows("sample.ts", 2));
    }
    #[test]
    fn abstains_for_docs_edits_broad_requests_unknown_or_mismatching_source() {
        let source = format!("{}export function sample() {{ return 1; }}", comments());
        for q in [
            "Where is sample documented?",
            "Where are the comments?",
            "Change sample",
            "Where are all callers?",
        ] {
            let (mut p, c) = packet("sample.ts", &source);
            assert!(p.trim_lookup_comments(q, &c).is_empty(), "{q}");
        }
        let (mut p, c) = packet("sample.unknown", &source);
        assert!(p.trim_lookup_comments("Where is sample?", &c).is_empty());
        let (mut p, c) = packet("sample.ts", &source);
        p.results[0].excerpt.text.push('x');
        assert!(p.trim_lookup_comments("Where is sample?", &c).is_empty());
    }
    #[test]
    fn parser_preserves_strings_docstrings_inline_code_and_directives() {
        let js = format!(
            "const example = `\n{}`;\nconst value = 1; // inline comment\n",
            comments()
        );
        assert!(
            crate::navigation::comment_only_lines("sample.js", &js)
                .unwrap()
                .is_empty()
        );
        let python = "def sample():\n    \"\"\"This is a docstring.\n    # Not a comment\n    \"\"\"\n    return '# literal'\n";
        assert!(
            crate::navigation::comment_only_lines("sample.py", python)
                .unwrap()
                .is_empty()
        );
        let source = format!(
            "// eslint-disable\n{}export function sample() {{ return 1; }}",
            comments()
        );
        let (mut p, c) = packet("sample.ts", &source);
        assert!(p.trim_lookup_comments("Where is sample?", &c).is_empty());
        assert!(crate::navigation::comment_only_lines("broken.ts", "function {").is_none());
    }
}
