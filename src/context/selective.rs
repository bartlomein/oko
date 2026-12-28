//! Experimental initial-edit selection. Lexical links are conservative inclusion
//! evidence, never proof that an excluded result is unnecessary. Measure complete
//! agent sessions before promotion. Scores and their order are left unchanged.
use super::selective_python::PythonScopes;
use super::*;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionDecision {
    path: String,
    start_line: usize,
    end_line: usize,
    kept: bool,
    reason: &'static str,
}

fn edit_request(question: &str) -> bool {
    static EDIT: OnceLock<Regex> = OnceLock::new();
    // Native agents may quote the task as one field in a larger instruction.
    let question = question
        .trim_start()
        .trim_start_matches(['"', '\'', '`', '“', '‘'])
        .trim_start();
    EDIT.get_or_init(|| Regex::new(r"(?i)^\s*(?:please\s+)?(?:(?:in|for|when)\b[^.!?\n]{0,220}?\b)?(?:add|change|fix|make|reject|allow|accept|update|implement|remove|replace|ensure|prevent|support|increase|decrease|reduce|raise|lower|set|adjust)\b").unwrap()).is_match(question)
        && !crate::ranking::asks_for_tests(question)
}

// A bounded implementation lookup can omit inbound callers. Multi-site,
// tracing and broad overview questions abstain; their required evidence may
// live outside the highest-ranked definition. This is a lexical eligibility
// guard, not proof of sufficiency. Complete agent sessions remain the test.
pub(super) fn lookup_request(question: &str) -> bool {
    static LOOKUP: OnceLock<Regex> = OnceLock::new();
    static BROAD: OnceLock<Regex> = OnceLock::new();
    let question = question
        .trim_start()
        .trim_start_matches(['"', '\'', '`', '“', '‘'])
        .trim_start();
    LOOKUP.get_or_init(|| Regex::new(r"(?i)^(?:in\b[^?!\n]{0,180}?,\s*)?where\b").unwrap()).is_match(question)
        && !crate::ranking::asks_for_tests(question)
        && !BROAD.get_or_init(|| Regex::new(r"(?i)\b(?:both|callers?|call\s+sites?|call\s+chain|trace|flow|end.to.end|every|overview|all\s+(?:uses|usages|references|implementations))\b").unwrap()).is_match(question)
        && question.to_lowercase().matches("where").count() == 1
}

// A narrow literal replacement is stronger evidence than a high relevance
// score. It still does not authorize dropping referenced definitions, explicit
// symbols, overlapping source, unknown source or multi-part evidence.
fn bounded_literal_edit(question: &str, primary: &Chunk) -> bool {
    let lower = question.to_lowercase();
    if !edit_request(question)
        || !(lower.contains("make only")
            || lower.contains("from ")
                && lower.contains(" to ")
                && (lower.contains("preserve") || lower.contains("unchanged")))
        || [
            "across",
            "all callers",
            "every",
            "refactor",
            "rename",
            "multiple files",
        ]
        .iter()
        .any(|word| lower.contains(word))
    {
        return false;
    }
    static NUMBER: OnceLock<Regex> = OnceLock::new();
    static QUOTED: OnceLock<Regex> = OnceLock::new();
    let number = NUMBER.get_or_init(|| Regex::new(r"(?i)\bfrom\s+(\d+(?:\.\d+)?)\b").unwrap());
    if let Some(value) = number.captures(question) {
        let exact = Regex::new(&format!(r"\b{}\b", regex::escape(&value[1]))).unwrap();
        if exact.is_match(&primary.text) {
            return true;
        }
    }
    QUOTED
        .get_or_init(|| Regex::new(r#"["“]([^"”\n]{3,120})["”]"#).unwrap())
        .captures_iter(question)
        .any(|value| primary.text.contains(&value[1]))
}

// Use exact, case-sensitive source identifiers, not stemmed English words.
pub(super) fn identifiers(text: &str) -> HashSet<String> {
    static IDENT: OnceLock<Regex> = OnceLock::new();
    IDENT
        .get_or_init(|| Regex::new(r"\b[A-Za-z_][A-Za-z_0-9]*\b").unwrap())
        .find_iter(text)
        .map(|m| m.as_str().to_owned())
        .collect()
}

fn raw_names_and_uses(chunk: &Chunk) -> (HashSet<String>, HashSet<String>) {
    let lines: BTreeMap<_, _> = chunk
        .text
        .split('\n')
        .enumerate()
        .map(|(i, line)| (chunk.start_line + i, line))
        .collect();
    let code = code_lines(&lines, &chunk.path);
    let decls = declarations(&chunk.path, &code);
    static TYPE: OnceLock<Regex> = OnceLock::new();
    let type_pattern = TYPE.get_or_init(|| Regex::new(r"^\s*(?:(?:pub(?:\([^)]*\))?|export|default|abstract)\s+)*(?:class|struct|enum|type|interface|trait)\s+([A-Za-z_][A-Za-z_0-9]*)\b").unwrap());
    let mut declared: Vec<_> = decls.iter().map(|d| (d.line, d.name.clone())).collect();
    for (&line, text) in &code {
        if let Some(capture) = type_pattern.captures(text) {
            declared.push((line, capture[1].to_owned()));
        }
    }
    // Include named values, including Python assignments and Go const/var
    // groups. This prevents a constant-only primary from being treated as an
    // unknown implementation. Lexical links remain conservative inclusion cues.
    static VALUE: OnceLock<Regex> = OnceLock::new();
    let value_pattern = VALUE.get_or_init(|| Regex::new(r"^\s*(?:(?:export|pub(?:\([^)]*\))?|static|const|let|var|mut)\s+)*([A-Za-z_][A-Za-z_0-9]*)\s*(?::[^=\n]+)?\s*=\s*[^=]").unwrap());
    if decls.is_empty() {
        for (&line, text) in &code {
            if let Some(capture) = value_pattern.captures(text) {
                declared.push((line, capture[1].to_owned()));
            }
        }
    }
    let names = declared
        .iter()
        .filter(|(_, name)| name.len() >= 4 && !name.starts_with("__"))
        .map(|(_, name)| name.clone())
        .collect();
    let mut uses = HashSet::new();
    for (line, text) in code {
        let mut words = identifiers(&text);
        // A declaration with the same method name is not a call/reference to
        // the primary implementation. Keep annotation/body uses on that line.
        for (_, name) in declared.iter().filter(|(n, _)| *n == line) {
            words.remove(name);
        }
        uses.extend(words);
    }
    (names, uses)
}

// Only the lookup route uses corrected declaration ownership. Imports still
// remain in the reference set, but cannot masquerade as supplied definitions.
pub(super) fn names_and_uses(chunk: &Chunk) -> (HashSet<String>, HashSet<String>) {
    let (names, uses) = raw_names_and_uses(chunk);
    if !chunk.text.contains("import")
        || !chunk
            .text
            .lines()
            .any(|line| line.trim_start().starts_with("type "))
    {
        return (names, uses);
    }
    let Some(masked) = crate::navigation::mask_static_imports(&chunk.path, &chunk.text) else {
        return (names, uses);
    };
    let mut source = chunk.clone();
    source.text = masked.into();
    (raw_names_and_uses(&source).0, uses)
}

// Inclusion-only aliases from JavaScript/TypeScript fields and assignments.
// Chunks can start below a field initializer: this.batchSize still depends on
// the constant assigned near the class header. Same-file ambiguous names are
// unioned conservatively; this map never proves that a result can be removed.
fn field_bindings(
    corpus: &[Chunk],
    wanted: &HashSet<String>,
) -> HashMap<String, HashMap<String, HashSet<String>>> {
    static BINDING: OnceLock<Regex> = OnceLock::new();
    let pattern = BINDING.get_or_init(|| Regex::new(r"(?m)^\s*(?:(?:private|protected|public|readonly|static|declare|abstract|override|export|const|let|var)\s+)*(?:this\.)?([A-Za-z_][A-Za-z_0-9]*)\s*(?::[^=;\n]+)?\s*=\s*([^=;][^;]*);").unwrap());
    let mut files: HashMap<String, BTreeMap<usize, &str>> = HashMap::new();
    for chunk in corpus {
        if wanted.contains(&chunk.path)
            && [".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs"]
                .iter()
                .any(|ext| chunk.path.ends_with(ext))
        {
            for (i, line) in chunk.text.split('\n').enumerate() {
                files
                    .entry(chunk.path.clone())
                    .or_default()
                    .insert(chunk.start_line + i, line);
            }
        }
    }
    files
        .into_iter()
        .map(|(path, lines)| {
            let code = code_lines(&lines, &path)
                .into_values()
                .collect::<Vec<_>>()
                .join("\n");
            let mut aliases: HashMap<String, HashSet<String>> = HashMap::new();
            for capture in pattern.captures_iter(&code) {
                aliases
                    .entry(capture[1].to_owned())
                    .or_default()
                    .extend(identifiers(&capture[2]));
            }
            (path, aliases)
        })
        .collect()
}

fn uses_with_bindings(
    source: &Chunk,
    bindings: &HashMap<String, HashMap<String, HashSet<String>>>,
) -> HashSet<String> {
    let (_, mut uses) = names_and_uses(source);
    if let Some(aliases) = bindings.get(&source.path) {
        loop {
            let dependencies: HashSet<_> = uses
                .iter()
                .filter_map(|name| aliases.get(name))
                .flatten()
                .cloned()
                .collect();
            let previous = uses.len();
            uses.extend(dependencies);
            if uses.len() == previous {
                break;
            }
        }
    }
    uses
}

#[cfg(test)]
fn support_reason(
    primary: &Chunk,
    other: &ContextMatch,
    question: &HashSet<String>,
    scopes: &PythonScopes,
) -> &'static str {
    support_reason_with(primary, other, question, scopes, raw_names_and_uses)
}

fn support_reason_with(
    primary: &Chunk,
    other: &ContextMatch,
    question: &HashSet<String>,
    scopes: &PythonScopes,
    facts: fn(&Chunk) -> (HashSet<String>, HashSet<String>),
) -> &'static str {
    if other.exact_name {
        return "explicit_name";
    }
    if !other.parts.is_empty() {
        return "question_part";
    }
    if other.sources.is_empty() {
        return "unknown_source_keep";
    }
    let (primary_names, primary_uses) = facts(primary);
    if primary_names.is_empty() {
        return "unknown_primary_keep";
    }
    let mut other_owner_link = false;
    for source in &other.sources {
        if source.path == primary.path
            && source.start_line <= primary.end_line
            && primary.start_line <= source.end_line
        {
            return "overlapping_source";
        }
        let (names, uses) = facts(source);
        if !names.is_disjoint(question) {
            return "requested_symbol";
        }
        for name in primary_names.intersection(&uses) {
            if !scopes.only_other_methods(source, primary, name) {
                return "references_primary";
            }
            other_owner_link = true;
        }
        for name in names.intersection(&primary_uses) {
            if !scopes.only_other_methods(primary, source, name) {
                return "primary_references_support";
            }
            other_owner_link = true;
        }
        if names.is_empty() {
            return "unknown_support_keep";
        }
    }
    if other_owner_link {
        "other_class_method_only"
    } else {
        "no_direct_identifier_link"
    }
}

// Select accepted source chunks before packet construction can merge an
// optional caller into the primary excerpt. These private, unexpanded matches
// are selection evidence only: build_packet still validates and renders the
// retained chunks against the original source snapshot. Pins remain protected.
pub fn select_lookup_candidates(
    question: &str,
    corpus: &[Chunk],
    winners: &mut Vec<(Chunk, f64)>,
    pins: &[(Chunk, f64)],
    runners_up: &mut Vec<(Chunk, f64)>,
    shown_runners: &[(String, usize, usize)],
) -> Vec<SelectionDecision> {
    if !lookup_request(question) || winners.is_empty() {
        return vec![];
    }
    let raw_match = |(chunk, score): &(Chunk, f64), exact_name, lower_confidence| ContextMatch {
        excerpt: SourceExcerpt {
            path: chunk.path.clone(),
            start_line: chunk.start_line,
            end_line: chunk.end_line,
            text: chunk.text.to_string(),
            symbol: None,
            truncated: true,
            whole_file: false,
            definition_complete: false,
            definitions: 0,
            omitted: vec![],
            outline: false,
            focus_line: chunk.start_line,
        },
        score: *score,
        lower_confidence,
        exact_name,
        tag: None,
        parts: vec![],
        compact: None,
        sources: vec![chunk.clone()],
        file_end: None,
        seen: false,
    };
    // Removing high-confidence context must not reveal new import-only or
    // otherwise unrecognized lower-confidence chunks just to fill empty space.
    // Keep unknown evidence that the unmodified packet already showed.
    let unshown_unknown = |chunk: &Chunk| {
        names_and_uses(chunk).0.is_empty()
            && !shown_runners.iter().any(|(path, start, end)| {
                path == &chunk.path && *start <= chunk.end_line && chunk.start_line <= *end
            })
    };
    let withheld: Vec<_> = runners_up
        .iter()
        .filter(|(c, _)| unshown_unknown(c))
        .map(|(c, _)| SelectionDecision {
            path: c.path.clone(),
            start_line: c.start_line,
            end_line: c.end_line,
            kept: false,
            reason: "unshown_unknown_runner",
        })
        .collect();
    let mut packet = ContextPacket {
        results: winners
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let pinned = pins.iter().any(|(pin, _)| {
                    pin.path == item.0.path
                        && pin.start_line <= item.0.end_line
                        && item.0.start_line <= pin.end_line
                });
                let mut result = raw_match(item, pinned, false);
                if i == 0 {
                    result.parts.push(1);
                }
                result
            })
            .chain(pins.iter().map(|item| raw_match(item, true, false)))
            .collect(),
        related: vec![],
        truncated: false,
        omitted: false,
        dropped: runners_up
            .iter()
            .filter(|(c, _)| !unshown_unknown(c))
            .enumerate()
            .map(|(i, item)| (i, raw_match(item, false, true)))
            .collect(),
    };
    let mut decisions = packet.select_initial_lookup_support(question, corpus);
    decisions.extend(withheld);
    let kept = |(chunk, _): &(Chunk, f64)| {
        decisions.iter().any(|d| {
            d.kept
                && d.path == chunk.path
                && d.start_line == chunk.start_line
                && d.end_line == chunk.end_line
        })
    };
    winners.retain(&kept);
    runners_up.retain(kept);
    decisions
}

impl ContextPacket {
    /// Pre-merge selection is only needed when the primary combined sources.
    pub fn primary_merges_sources(&self) -> bool {
        self.results.first().is_some_and(|r| r.sources.len() > 1)
    }

    /// A rebuild is useful only if selection removes a source from the merged
    /// primary. Removing unrelated support alone must not open new result slots.
    pub fn primary_contains_removed_source(&self, retained: &[(&str, usize, usize)]) -> bool {
        self.results.first().is_some_and(|r| {
            r.sources.iter().any(|source| {
                !retained.iter().any(|(path, start, end)| {
                    *path == source.path && *start == source.start_line && *end == source.end_line
                })
            })
        })
    }

    /// Only called by the successful Lupa initial-hook route, for a single
    /// explicit edit request. Keep all primary source, referenced definitions,
    /// tests/callers that name it, and explicit named/part evidence. No new model
    /// calls and no smaller global cap. Excluded results cannot refill later.
    pub fn select_initial_edit_support(
        &mut self,
        question: &str,
        corpus: &[Chunk],
    ) -> Vec<SelectionDecision> {
        self.select_initial_support(question, corpus, false)
    }

    pub fn select_initial_lookup_support(
        &mut self,
        question: &str,
        corpus: &[Chunk],
    ) -> Vec<SelectionDecision> {
        if !lookup_request(question) {
            return vec![];
        }
        self.select_initial_support(question, corpus, true)
    }

    fn select_initial_support(
        &mut self,
        question: &str,
        corpus: &[Chunk],
        lookup: bool,
    ) -> Vec<SelectionDecision> {
        if (!lookup && !edit_request(question))
            || self.results.is_empty()
            || self
                .results
                .iter()
                .flat_map(|r| r.parts.iter())
                .collect::<HashSet<_>>()
                .len()
                > 1
        {
            return vec![];
        }
        let Some(primary) = self.results[0].sources.first().cloned() else {
            return vec![];
        };
        let original_results = self.results.clone();
        let original_dropped = self.dropped.clone();
        let wanted = self
            .results
            .iter()
            .chain(self.dropped.iter().map(|(_, r)| r))
            .flat_map(|r| r.sources.iter().map(|c| c.path.clone()))
            .collect();
        let scopes = PythonScopes::new(corpus, &wanted);
        let bindings = field_bindings(corpus, &wanted);
        let narrow = lookup || bounded_literal_edit(question, &primary);
        let question = identifiers(question);
        let facts = if lookup {
            names_and_uses
        } else {
            raw_names_and_uses
        };
        let reason_for = |result: &ContextMatch| {
            let reason = support_reason_with(&primary, result, &question, &scopes, facts);
            if narrow && reason == "references_primary" {
                // Calls into the primary are optional for this bounded edit;
                // definitions used by the primary remain protected.
                let (names, uses) = facts(&primary);
                let needed = result.sources.iter().any(|source| {
                    let (other_names, _) = facts(source);
                    !other_names.is_disjoint(&uses)
                        || other_names.iter().any(|name| names.contains(name))
                });
                if !needed {
                    return if lookup {
                        "lookup_optional_caller"
                    } else {
                        "bounded_edit_optional_caller"
                    };
                }
            }
            reason
        };
        let mut decisions = vec![];
        let mut index = 0;
        self.results.retain(|result| {
            let reason = if index == 0 {
                "primary"
            } else {
                reason_for(result)
            };
            index += 1;
            let kept = !matches!(
                reason,
                "no_direct_identifier_link"
                    | "other_class_method_only"
                    | "bounded_edit_optional_caller"
                    | "lookup_optional_caller"
            );
            decisions.push(SelectionDecision {
                path: result.excerpt.path.clone(),
                start_line: result.excerpt.start_line,
                end_line: result.excerpt.end_line,
                kept,
                reason,
            });
            kept
        });
        self.dropped.retain(|(_, result)| {
            let reason = reason_for(result);
            let kept = !matches!(
                reason,
                "no_direct_identifier_link"
                    | "other_class_method_only"
                    | "bounded_edit_optional_caller"
                    | "lookup_optional_caller"
            );
            decisions.push(SelectionDecision {
                path: result.excerpt.path.clone(),
                start_line: result.excerpt.start_line,
                end_line: result.excerpt.end_line,
                kept,
                reason,
            });
            kept
        });
        // A retained helper can itself depend on another selected definition.
        // Follow these outward dependencies to a fixed point. Looking only at
        // the first result misses dependencies of helpers and class-field aliases.
        // This does not restore inbound callers/tests merely because they use
        // the primary. Unknown Python ownership remains conservative.
        loop {
            let kept: Vec<&ContextMatch> = self
                .results
                .iter()
                .chain(self.dropped.iter().map(|(_, r)| r))
                .collect();
            let mut restore = HashSet::new();
            for candidate in original_results
                .iter()
                .chain(original_dropped.iter().map(|(_, r)| r))
            {
                let key = (
                    candidate.excerpt.path.clone(),
                    candidate.excerpt.start_line,
                    candidate.excerpt.end_line,
                );
                if decisions
                    .iter()
                    .any(|d| d.kept && (d.path.clone(), d.start_line, d.end_line) == key)
                {
                    continue;
                }
                let needed = candidate.sources.iter().any(|target| {
                    let (names, _) = facts(target);
                    kept.iter().any(|parent| {
                        parent.sources.iter().any(|source| {
                            let uses = uses_with_bindings(source, &bindings);
                            names
                                .intersection(&uses)
                                .any(|name| !scopes.only_other_methods(source, target, name))
                        })
                    })
                });
                if needed {
                    restore.insert(key);
                }
            }
            if restore.is_empty() {
                break;
            }
            for decision in &mut decisions {
                if restore.contains(&(
                    decision.path.clone(),
                    decision.start_line,
                    decision.end_line,
                )) {
                    decision.kept = true;
                    decision.reason = "dependency_of_retained_support";
                }
            }
            let keep = |r: &ContextMatch| {
                decisions.iter().any(|d| {
                    d.kept
                        && d.path == r.excerpt.path
                        && d.start_line == r.excerpt.start_line
                        && d.end_line == r.excerpt.end_line
                })
            };
            self.results = original_results
                .iter()
                .filter(|r| keep(r))
                .cloned()
                .collect();
            self.dropped = original_dropped
                .iter()
                .filter(|(_, r)| keep(r))
                .cloned()
                .collect();
        }
        if decisions.iter().any(|d| !d.kept) {
            self.truncated = true;
            self.omitted = true;
            self.prune_related();
        }
        decisions
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn imported_types_are_not_supplied_definitions_for_bounded_lookups() {
        let primary = chunk(
            "join.ts",
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/address/joinAddressParts.ts"
            )),
        );
        let caller = chunk(
            "format.ts",
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/address/formatAddressLine.ts"
            )),
        );
        assert!(raw_names_and_uses(&caller).0.contains("AddressPart"));
        let (names, uses) = names_and_uses(&caller);
        assert!(!names.contains("AddressPart"));
        assert!(names.contains("formatAddressLine"));
        assert!(uses.contains("AddressPart") && uses.contains("joinAddressParts"));
        let corpus = vec![primary.clone(), caller.clone()];
        let mut p = build_packet(&corpus, &[(primary.clone(), 0.99)], "");
        p.results = vec![result(&primary), result(&caller)];
        let previous = p.clone();
        let changes = p.select_initial_lookup_support(
            "Where does the address join select and join fields?",
            &corpus,
        );
        assert_eq!(p.results.len(), 1, "{changes:?}");
        assert!(
            changes
                .iter()
                .any(|d| d.path == "format.ts" && !d.kept && d.reason == "lookup_optional_caller")
        );
        let mut edit = previous;
        edit.select_initial_edit_support(
            "Change the join separator from 1 to 2. Preserve everything else.",
            &corpus,
        );
        assert_eq!(
            edit.results.len(),
            2,
            "Existing edit selection remains unchanged"
        );
    }

    #[test]
    fn import_mask_preserves_local_types_values_and_unknown_syntax() {
        let code = "import {\n type Shared,\n} from 'types';\nexport type Local = Shared;\nexport const Shared = 2;\nexport function helper() { return Shared; }\n";
        let (names, uses) = names_and_uses(&chunk("types.ts", code));
        assert!(names.contains("Local") && uses.contains("Shared"));
        let without_function = code.replace("export function helper() { return Shared; }", "");
        assert!(
            names_and_uses(&chunk("types.ts", &without_function))
                .0
                .contains("Shared")
        );
        let partial = "import {\n type Shared,\n";
        assert_eq!(
            names_and_uses(&chunk("partial.ts", partial)),
            raw_names_and_uses(&chunk("partial.ts", partial))
        );
        let local = "type Shared\n = string;\nexport const value = 1;\n";
        assert!(
            names_and_uses(&chunk("local.ts", local))
                .0
                .contains("Shared")
        );
    }

    use super::*;
    #[test]
    fn removing_callers_does_not_expose_unshown_unknown_runner_but_preserves_shown_evidence() {
        let primary = chunk("helper.ts", "export function helperThing() { return 1; }\n");
        let caller = chunk(
            "caller.ts",
            "export function invokeThing() { return helperThing(); }\n",
        );
        let imports = chunk("page.ts", "import { Page } from './page';\n");
        let corpus = vec![primary.clone(), caller.clone(), imports.clone()];
        let mut winners = vec![(primary.clone(), 0.99), (caller, 0.98)];
        let mut runners = vec![(imports.clone(), 0.3)];
        let decisions = select_lookup_candidates(
            "Where is the helper implemented?",
            &corpus,
            &mut winners,
            &[],
            &mut runners,
            &[],
        );
        assert_eq!(winners.len(), 1);
        assert!(runners.is_empty());
        assert!(
            decisions
                .iter()
                .any(|d| d.reason == "unshown_unknown_runner" && !d.kept)
        );
        runners.push((imports.clone(), 0.3));
        select_lookup_candidates(
            "Where is the helper implemented?",
            &corpus,
            &mut winners,
            &[],
            &mut runners,
            &[(imports.path.clone(), imports.start_line, imports.end_line)],
        );
        assert_eq!(runners.len(), 1);
    }

    #[test]
    fn lookup_candidate_filter_prevents_actual_helper_caller_merge() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/chi/throttle.go"
        ));
        let whole = chunk("middleware/throttle.go", text);
        let slice = |start: usize, end: usize| Chunk {
            path: whole.path.clone(),
            start_line: start,
            end_line: end,
            text: text
                .lines()
                .skip(start - 1)
                .take(end - start + 1)
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
            lexical_score: 0.0,
        };
        let helper = slice(136, 163);
        let caller = slice(31, 135);
        let options = slice(1, 30);
        let corpus = vec![whole];
        let mut winners = vec![(helper.clone(), 0.99), (options, 0.98), (caller, 0.97)];
        let question = "Where does throttling turn a retry duration into a nonnegative, rounded-up number of seconds for the Retry-After header?";
        let facts = crate::navigation::NavigationPreparer::default()
            .prepare("middleware/throttle.go", text);
        let nav = NavigationIndex::new([("middleware/throttle.go", &facts)]);
        let before = build_packet_with_navigation(&corpus, &winners, question, &nav);
        assert!(
            before
                .results
                .iter()
                .any(|r| r.excerpt.start_line <= 46 && r.excerpt.end_line >= 150),
            "{:?}",
            before
                .results
                .iter()
                .map(|r| (r.excerpt.start_line, r.excerpt.end_line))
                .collect::<Vec<_>>()
        );
        assert!(before.primary_merges_sources());
        // The separate options chunk is not part of the merged primary. Its
        // removal alone must not trigger a rebuild that can expose new helpers.
        let retained_primary = [
            (helper.path.as_str(), 136, 163),
            (helper.path.as_str(), 31, 135),
        ];
        assert!(!before.primary_contains_removed_source(&retained_primary));
        let decisions =
            select_lookup_candidates(question, &corpus, &mut winners, &[], &mut vec![], &[]);
        assert!(decisions.iter().any(|d| !d.kept && d.start_line == 31));
        assert_eq!(winners.len(), 1);
        assert_eq!(winners[0].0.text, helper.text);
        assert!(before.primary_contains_removed_source(&[(helper.path.as_str(), 136, 163)]));
        let after = build_packet_with_navigation(&corpus, &winners, question, &nav);
        assert!(!after.primary_merges_sources());
        assert!(
            after
                .results
                .iter()
                .any(|r| r.excerpt.start_line <= 150 && r.excerpt.end_line >= 163)
        );
        assert!(after.results.iter().all(|r| r.excerpt.start_line > 135));
    }

    #[test]
    fn raw_lookup_keeps_pins_transitive_helpers_and_rejects_broad_activation() {
        let p = chunk(
            "main.ts",
            "export function resolveThing() { return helperThing(); }\n",
        );
        let h = chunk(
            "helper.ts",
            "export function helperThing() { return LIMIT_VALUE; }\n",
        );
        let c = chunk("const.ts", "export const LIMIT_VALUE = 10;\n");
        let caller = chunk(
            "caller.ts",
            "export function invokeThing() { return resolveThing(); }\n",
        );
        let corpus = vec![p.clone(), h.clone(), c.clone(), caller.clone()];
        let mut winners = vec![(p.clone(), 0.99), (caller.clone(), 0.98), (h.clone(), 0.97)];
        let mut runners = vec![(c.clone(), 0.5)];
        select_lookup_candidates(
            "Where is the thing resolved?",
            &corpus,
            &mut winners,
            &[],
            &mut runners,
            &[],
        );
        assert_eq!(
            winners
                .iter()
                .map(|x| x.0.path.as_str())
                .collect::<Vec<_>>(),
            vec!["main.ts", "helper.ts"]
        );
        assert_eq!(runners[0].0.text, c.text);
        winners.push((caller.clone(), 0.98));
        select_lookup_candidates(
            "Where is the thing resolved?",
            &corpus,
            &mut winners,
            &[(caller.clone(), 0.98)],
            &mut runners,
            &[],
        );
        assert!(winners.iter().any(|x| x.0.path == caller.path));
        for question in [
            "Change the thing",
            "Where are both implementations?",
            "Where are its callers?",
            "Where are tests?",
        ] {
            let before = winners.iter().map(|x| x.0.text.clone()).collect::<Vec<_>>();
            assert!(
                select_lookup_candidates(question, &corpus, &mut winners, &[], &mut runners, &[])
                    .is_empty()
            );
            assert_eq!(
                before,
                winners.iter().map(|x| x.0.text.clone()).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn bounded_lookup_keeps_dependencies_and_omits_inbound_callers() {
        let primary = chunk(
            "normalize.ts",
            "export function normalizeText(value) { return foldAccents(value); }\n",
        );
        let helper = chunk(
            "fold.ts",
            "export function foldAccents(value) { return value; }\n",
        );
        let caller = chunk(
            "filter.ts",
            "export function filterItems(items) { return items.map(normalizeText); }\n",
        );
        let corpus = vec![primary.clone(), helper.clone(), caller.clone()];
        let mut packet = build_packet(&corpus, &[(primary.clone(), 0.99)], "");
        packet.results = vec![result(&primary), result(&helper), result(&caller)];
        packet.select_initial_lookup_support(
            "In the frontend, where is search text normalized?",
            &corpus,
        );
        assert_eq!(
            packet
                .results
                .iter()
                .map(|r| r.excerpt.path.as_str())
                .collect::<Vec<_>>(),
            vec!["normalize.ts", "fold.ts"]
        );
    }

    #[test]
    fn lookup_preserves_explicit_and_unknown_evidence_and_abstains_on_broad_requests() {
        let primary = chunk(
            "normalize.ts",
            "export function normalizeText(value) { return value; }\n",
        );
        let caller = chunk(
            "filter.ts",
            "export function filterItems(items) { return items.map(normalizeText); }\n",
        );
        let corpus = vec![primary.clone(), caller.clone()];
        let mut packet = build_packet(&corpus, &[(primary.clone(), 0.99)], "");
        packet.results.push(result(&caller));
        packet
            .select_initial_lookup_support("Where does filterItems call the normalizer?", &corpus);
        assert_eq!(packet.results.len(), 2);
        for question in [
            "Where are both implementations?",
            "Where are its callers?",
            "Where is the call chain?",
            "Where is this and where is that?",
            "Explain normalization",
            "Change the normalizer",
            "Where are all uses of normalizeText?",
            "Where are the normalization tests?",
        ] {
            assert!(
                packet
                    .select_initial_lookup_support(question, &corpus)
                    .is_empty(),
                "{question}"
            );
        }
        packet.results[1].sources.clear();
        packet.select_initial_lookup_support("Where is text normalized?", &corpus);
        assert_eq!(packet.results.len(), 2);
        packet.results[0].parts = vec![1];
        packet.results[1].parts = vec![2];
        assert!(
            packet
                .select_initial_lookup_support("Where is text normalized?", &corpus)
                .is_empty()
        );
    }

    #[test]
    fn actual_trash_cleanup_keeps_constant_behind_class_field() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/cleanup/trash-cleanup.service.ts"
        ));
        let whole = chunk("trash-cleanup.service.ts", text);
        let slice = |start: usize, end: usize| Chunk {
            path: whole.path.clone(),
            start_line: start,
            end_line: end,
            text: text
                .lines()
                .skip(start - 1)
                .take(end - start + 1)
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
            lexical_score: 0.0,
        };
        let primary = slice(73, 82);
        let helper = slice(26, 62);
        let constant = chunk(
            "batch.constant.ts",
            "export const TRASH_CLEANUP_BATCH_SIZE = 1_000;\n",
        );
        let unrelated = chunk("other.ts", "export const UNRELATED_VALUE = 7;\n");
        let corpus = vec![whole, constant.clone(), unrelated.clone()];
        let mut packet = build_packet(&corpus, &[(primary.clone(), 0.99)], "");
        packet.results = vec![
            result(&primary),
            result(&helper),
            result(&constant),
            result(&unrelated),
        ];
        let decisions = packet.select_initial_edit_support(
            "Change the trash cleanup batch size from 1000 to 500. Preserve other behavior.",
            &corpus,
        );
        assert!(decisions.iter().any(|d| d.path == constant.path && d.kept));
        assert!(
            decisions
                .iter()
                .any(|d| d.path == unrelated.path && !d.kept)
        );
    }

    #[test]
    fn field_bindings_follow_multiline_aliases_and_stop_cycles() {
        let whole = chunk(
            "settings.ts",
            "class Settings {\n private readonly batchSize =\n   LIMIT_ALIAS;\n}\nconst LIMIT_ALIAS = BATCH_LIMIT;\nconst cycleA = cycleB;\nconst cycleB = cycleA;\n",
        );
        let body = chunk(
            "settings.ts",
            "function run() { return this.batchSize + cycleA; }\n",
        );
        let bindings = field_bindings(
            std::slice::from_ref(&whole),
            &HashSet::from([whole.path.clone()]),
        );
        let uses = uses_with_bindings(&body, &bindings);
        assert!(uses.contains("BATCH_LIMIT"));
        assert!(uses.contains("cycleB"));
        assert!(!uses.contains("UNRELATED_VALUE"));
    }

    #[test]
    fn retained_helpers_keep_transitive_constant_dependencies() {
        let primary = chunk(
            "worker.ts",
            "export function cleanTrash() { return runBatch(); }\n",
        );
        let helper = chunk(
            "batch.ts",
            "export function runBatch() { return loadRows(BATCH_LIMIT); }\n",
        );
        let constant = chunk("limits.ts", "export const BATCH_LIMIT = 1_000;\n");
        let unrelated = chunk("other.ts", "export function unrelated() { return 9; }\n");
        let corpus = vec![
            primary.clone(),
            helper.clone(),
            constant.clone(),
            unrelated.clone(),
        ];
        let mut packet = build_packet(&corpus, &[(primary.clone(), 0.99)], "");
        packet.results = vec![
            result(&primary),
            result(&helper),
            result(&constant),
            result(&unrelated),
        ];
        let decisions = packet.select_initial_edit_support(
            "Change the trash cleanup batch size from 1000 to 500. Preserve other behavior.",
            &corpus,
        );
        assert_eq!(
            packet
                .results
                .iter()
                .map(|r| r.excerpt.path.as_str())
                .collect::<Vec<_>>(),
            vec!["worker.ts", "batch.ts", "limits.ts"]
        );
        assert!(decisions.iter().any(|d| d.path == "limits.ts"
            && d.kept
            && d.reason == "dependency_of_retained_support"));
    }
    #[test]
    fn bounded_constant_edit_omits_callers_but_keeps_a_requested_definition() {
        let primary = chunk("limits.go", "var defaultQueueWait = 60\n");
        let caller = chunk("serve.go", "func ServeQueue() { wait(defaultQueueWait) }\n");
        let test = chunk(
            "limits_test.go",
            "func TestQueueWait() { check(defaultQueueWait) }\n",
        );
        let corpus = vec![primary.clone(), caller.clone(), test.clone()];
        let mut packet = build_packet(&corpus, &[(primary.clone(), 0.99)], "");
        packet.results = vec![result(&primary), result(&caller), result(&test)];
        let decisions = packet.select_initial_edit_support(
            "Change defaultQueueWait from 60 to 45. Preserve other behavior. Make only this code change.", &corpus);
        assert_eq!(packet.results.len(), 1);
        assert_eq!(packet.results[0].sources[0].text, primary.text);
        assert_eq!(
            decisions
                .iter()
                .filter(|d| d.reason == "bounded_edit_optional_caller")
                .count(),
            2
        );
        let mut explicit = result(&caller);
        explicit.exact_name = true;
        packet.results.push(explicit);
        packet.select_initial_edit_support(
            "Change defaultQueueWait from 60 to 45. Make only this code change.",
            &corpus,
        );
        assert_eq!(packet.results.len(), 2);
    }

    #[test]
    fn contextual_edit_language_does_not_enable_lookup_or_broad_change_pruning() {
        let primary = chunk("format.py", "def format_value():\n    return 80\n");
        assert!(bounded_literal_edit(
            "In the formatter, change the width from 80 to 88. Make only this code change.",
            &primary
        ));
        assert!(!edit_request(
            "Where does the formatter change the width from 80 to 88?"
        ));
        assert!(!bounded_literal_edit(
            "Change width from 80 to 88 across every caller. Make only this code change.",
            &primary
        ));
        assert!(!bounded_literal_edit(
            "Change width from 42 to 44. Make only this code change.",
            &primary
        ));
        assert!(!bounded_literal_edit(
            "Change width from 80 to 88 and add tests. Make only this code change.",
            &primary
        ));
        assert!(!bounded_literal_edit(
            "Change behavior of format_value.",
            &primary
        ));
    }

    #[test]
    fn bounded_edit_preserves_called_helpers_and_unrecognized_source() {
        let primary = chunk("format.py", "def format_value():\n    return helper(80)\n");
        let helper = chunk("helper.py", "def helper(width):\n    return width\n");
        let corpus = vec![primary.clone(), helper.clone()];
        let mut packet = build_packet(&corpus, &[(primary.clone(), 0.99)], "");
        let mut unknown = result(&helper);
        unknown.sources.clear();
        packet.results = vec![result(&primary), result(&helper), unknown];
        packet.select_initial_edit_support(
            "Change width from 80 to 88. Make only this code change.",
            &corpus,
        );
        assert_eq!(packet.results.len(), 3);
    }

    fn chunk(path: &str, text: &str) -> Chunk {
        Chunk {
            path: path.into(),
            start_line: 1,
            end_line: text.split('\n').count(),
            text: text.into(),
            lexical_score: 0.0,
        }
    }
    fn result(c: &Chunk) -> ContextMatch {
        build_packet(std::slice::from_ref(c), &[(c.clone(), 0.99)], "")
            .results
            .remove(0)
    }
    #[test]
    fn preserves_referenced_tests_and_error_types_but_rejects_same_named_other_method() {
        let p = chunk(
            "auth.py",
            "class PrimaryAuth:\n    def auth_flow(self, request):\n        return build_header(request)\n",
        );
        let test = chunk(
            "test_auth.py",
            "def test_primary_auth():\n    assert PrimaryAuth().auth_flow(None)\n",
        );
        let other = chunk(
            "other.py",
            "class OtherAuth:\n    def auth_flow(self, request):\n        return lookup_credentials(request)\n",
        );
        let helper = chunk(
            "header.py",
            "def build_header(request):\n    return request\n",
        );
        let q = identifiers("Reject invalid usernames in PrimaryAuth");
        assert_eq!(
            support_reason(&p, &result(&test), &q, &PythonScopes::default()),
            "references_primary"
        );
        assert_eq!(
            support_reason(&p, &result(&other), &q, &PythonScopes::default()),
            "no_direct_identifier_link"
        );
        assert_eq!(
            support_reason(&p, &result(&helper), &q, &PythonScopes::default()),
            "primary_references_support"
        );
        let rust = chunk(
            "parse.rs",
            "pub fn parse_amount(value: &str) -> Result<u64, AmountError> {\n    Err(AmountError)\n}\n",
        );
        let error = chunk("error.rs", "pub struct AmountError;\n");
        assert_eq!(
            support_reason(
                &rust,
                &result(&error),
                &HashSet::new(),
                &PythonScopes::default()
            ),
            "primary_references_support"
        );
    }
    #[test]
    fn requested_symbols_and_unknown_evidence_are_kept() {
        let p = chunk("owner.py", "def process_order():\n    return 1\n");
        let other = chunk("other.py", "def validate_order():\n    return 2\n");
        assert_eq!(
            support_reason(
                &p,
                &result(&other),
                &identifiers("Change validate_order"),
                &PythonScopes::default()
            ),
            "requested_symbol"
        );
        let mut r = result(&other);
        r.sources.clear();
        assert_eq!(
            support_reason(&p, &r, &HashSet::new(), &PythonScopes::default()),
            "unknown_source_keep"
        );
    }
    #[test]
    fn filters_results_and_refill_pool_without_truncating_primary_or_reordering_support() {
        let p = chunk(
            "owner.py",
            "def process_order():\n    return validate_order()\n",
        );
        let support = chunk("check.py", "def validate_order():\n    return 1\n");
        let noise = chunk("other.py", "def unrelated_owner():\n    return 2\n");
        let mut packet = build_packet(std::slice::from_ref(&p), &[(p.clone(), 0.99)], "");
        packet.results[0].parts.push(1); // A single Q1 tag is not a multipart prompt.
        let original = packet.results[0].excerpt.text.clone();
        packet.results.push(result(&noise));
        packet.results.push(result(&support));
        packet.dropped.push((3, result(&noise)));
        let decisions = packet.select_initial_edit_support("Fix order validation", &[]);
        assert_eq!(decisions.iter().filter(|d| !d.kept).count(), 2);
        assert_eq!(packet.results.len(), 2);
        assert!(packet.dropped.is_empty());
        assert_eq!(packet.results[0].excerpt.text, original);
        assert_eq!(packet.results[1].excerpt.path, "check.py");
    }
    #[test]
    fn searches_test_requests_and_multipart_packets_abstain() {
        assert!(edit_request("Accept lowercase size suffixes"));
        assert!(edit_request("\"Make dimension parsing strict.\""));
        assert!(edit_request("‘Reject invalid usernames’"));
        assert!(!edit_request("\"Do not change order validation\""));
        assert!(!edit_request("Where is order validation implemented?"));
        assert!(!edit_request("Do not change order validation"));
        assert!(!edit_request("Add tests for order validation"));
        let p = chunk("owner.py", "def process_order():\n    return 1\n");
        let mut packet = build_packet(std::slice::from_ref(&p), &[(p.clone(), 0.99)], "");
        packet.results[0].parts.extend([1, 2]);
        assert!(
            packet
                .select_initial_edit_support("Fix order validation", &[])
                .is_empty()
        );
    }
    #[test]
    fn actual_authentication_snapshot_rejects_different_class_helper_but_keeps_tests() {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/httpx/httpx/_auth.py"
        ));
        let tests = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/httpx/tests/test_auth.py"
        ));
        let whole = chunk("httpx/_auth.py", source);
        let tests = chunk("tests/test_auth.py", tests);
        let slice = |start: usize, end: usize| Chunk {
            path: whole.path.clone(),
            start_line: start,
            end_line: end,
            text: source
                .split('\n')
                .skip(start - 1)
                .take(end - start + 1)
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
            lexical_score: 0.0,
        };
        let primary = slice(126, 142);
        let neighbor = slice(157, 186);
        let wanted = HashSet::from([whole.path.clone(), tests.path.clone()]);
        let scopes = PythonScopes::new(&[whole.clone(), tests.clone()], &wanted);
        assert_eq!(
            support_reason(
                &primary,
                &result(&neighbor),
                &identifiers("Reject invalid usernames in BasicAuth"),
                &scopes
            ),
            "other_class_method_only"
        );
        let test_chunk = Chunk {
            path: tests.path.clone(),
            start_line: 1,
            end_line: 41,
            text: tests
                .text
                .split('\n')
                .take(41)
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
            lexical_score: 0.0,
        };
        assert_eq!(
            support_reason(&primary, &result(&test_chunk), &HashSet::new(), &scopes),
            "references_primary"
        );
        let own_helper = slice(139, 142);
        assert!(!scopes.only_other_methods(&primary, &own_helper, "_build_auth_header"));
    }
}
