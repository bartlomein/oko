//! The exact-name floor: a definition named in the question is always a
//! candidate, and is shown even when the relevance ranker rejects it.
//!
//! Agents ask for code by name far more often than by behaviour, and a
//! one-line definition loses a keyword shortlist to files that repeat the
//! name. The index knows every definition; this module finds the ones the
//! question names, chooses among same-named definitions with the question's
//! own hints, and turns each into a whole-definition chunk to pin.
use crate::navigation::{DefinitionKind, DefinitionRef, NavigationIndex};
use crate::search::{self, Chunk};
use regex::Regex;
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

/// At most this many definitions are pinned per search.
const MAX_PINS: usize = 3;
/// A leaf name defined this many times outside tests is common (`render`,
/// `execute`, `Page`): pinning one needs a container or path hint.
const COMMON_NAME_DEFINITIONS: usize = 5;
/// Identifiers considered per question, in order of appearance.
const MAX_IDENTIFIERS: usize = 8;
/// Same-named definitions listed beside the pinned one.
const ALSO_DEFINED: usize = 3;

/// A definition the question names, as a chunk to rank and show.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pin {
    pub name: String,
    pub qualified: String,
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub kind: DefinitionKind,
    #[serde(skip)]
    pub chunk: Chunk,
}

impl Pin {
    /// A definition pinned whole: its span's text as the chunk.
    fn new(definition: &crate::navigation::Definition, path: &str, text: String) -> Self {
        Pin {
            name: definition.name.clone(),
            qualified: definition.qualified.clone(),
            path: path.to_owned(),
            start_line: definition.start_line,
            end_line: definition.end_line,
            kind: definition.kind,
            chunk: Chunk {
                path: path.to_owned(),
                start_line: definition.start_line,
                end_line: definition.end_line,
                text,
                lexical_score: 0.0,
            },
        }
    }
    pub fn is(&self, chunk: &Chunk) -> bool {
        chunk.path == self.path
            && chunk.start_line == self.start_line
            && chunk.end_line == self.end_line
    }
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Floor {
    /// Identifier-shaped words found in the question.
    pub identifiers: Vec<String>,
    pub pins: Vec<Pin>,
    /// What the agent cannot see from the excerpts: other definitions of a
    /// pinned name, and common names that needed a hint.
    pub notes: Vec<String>,
    /// Opt-in implementation pins appended after the original definitions.
    /// Callers may reserve those result slots without changing other routes.
    #[serde(skip)]
    pub added_rust_impls: usize,
}

struct Patterns {
    token: Regex,
    backticked: Regex,
    camel: Regex,
    pascal: Regex,
}
fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| Patterns {
        token: Regex::new(r"[A-Za-z_][A-Za-z0-9_]*(?:(?:::|\.|#)[A-Za-z_][A-Za-z0-9_]*)*").unwrap(),
        backticked: Regex::new(r"`([^`\n]{1,80})`").unwrap(),
        camel: Regex::new(r"[a-z0-9][A-Z]").unwrap(),
        pascal: Regex::new(r"^[A-Z][a-z0-9]+[A-Z]").unwrap(),
    })
}

/// Words that follow a name when the name is a symbol: "Upload model".
const CODE_NOUNS: &[&str] = &[
    "class",
    "trait",
    "struct",
    "enum",
    "interface",
    "module",
    "model",
    "type",
    "component",
    "hook",
    "middleware",
    "handler",
    "service",
    "controller",
    "helper",
    "mixin",
    "decorator",
    "macro",
    "function",
    "method",
    "object",
    "impl",
    "subclass",
    "superclass",
    "constructor",
    "record",
    "error",
    "exception",
    "job",
    "serializer",
    "validator",
    "mailer",
    "worker",
];
/// Frameworks, languages and formats named in questions: not code to pin.
const STOP: &[&str] = &[
    "ActiveRecord",
    "GitHub",
    "GitLab",
    "JavaScript",
    "TypeScript",
    "CoffeeScript",
    "WebSocket",
    "WebSockets",
    "GraphQL",
    "PostgreSQL",
    "MySQL",
    "SQLite",
    "MongoDB",
    "OpenAPI",
    "OAuth",
    "JWT",
    "JSON",
    "YAML",
    "TOML",
    "HTML",
    "CSS",
    "HTTP",
    "HTTPS",
    "URL",
    "URI",
    "API",
    "REST",
    "ReactDOM",
    "NextJS",
    "NodeJS",
    "DevTools",
    "iOS",
    "macOS",
    "WebAssembly",
    "WebKit",
    "PostCSS",
    "TailwindCSS",
    "ESLint",
    "TypeORM",
    "SQLAlchemy",
    "ActiveJob",
    "ActiveSupport",
    "ActiveModel",
    "ActionController",
    "ActionView",
    "ActionMailer",
    "ActiveStorage",
    "RSpec",
    "MiniTest",
    "PyTest",
    "JUnit",
    "GoLang",
    "RustLang",
    "StackOverflow",
    "README",
    "TODO",
];
/// Sentence words agents capitalize; never a symbol on their own.
const PROSE: &[&str] = &[
    "The",
    "This",
    "That",
    "These",
    "Those",
    "For",
    "From",
    "With",
    "Without",
    "And",
    "Or",
    "But",
    "In",
    "On",
    "At",
    "To",
    "Of",
    "If",
    "Is",
    "Are",
    "Does",
    "Do",
    "Can",
    "Should",
    "Must",
    "Will",
    "Need",
    "Please",
    "Trace",
    "Locate",
    "Return",
    "Find",
    "Show",
    "Explain",
    "List",
    "How",
    "What",
    "Where",
    "Which",
    "Who",
    "Why",
    "When",
    "Describe",
    "Identify",
    "Compare",
    "Check",
    "Look",
    "Get",
    "Give",
    "Include",
    "Read",
    "Search",
    "Follow",
    "Map",
    "Walk",
    "Note",
    "Also",
    "Then",
    "Provide",
    "Focus",
    "Start",
    "Determine",
    "Implementation",
    "Definition",
    "Code",
    "File",
    "Files",
    "Test",
    "Tests",
    "Data",
    "Method",
    "Methods",
    "Function",
    "Functions",
    "Class",
    "Classes",
    "Module",
    "Modules",
    "Config",
    "Default",
    "Main",
    "Base",
    "Core",
    "Client",
    "Request",
    "Response",
    "Route",
    "Routes",
    "Router",
    "Handler",
    "Handlers",
    "Model",
    "Models",
    "View",
    "Views",
    "Controller",
    "Controllers",
    "Helper",
    "Helpers",
    "Service",
    "Services",
    "Component",
    "Components",
    "Middleware",
    "Plugin",
    "Plugins",
    "Session",
    "Token",
    "Tokens",
    "Key",
    "Keys",
    "Cache",
    "Store",
    "Context",
    "Engine",
    "Server",
    "Client",
    "Build",
    "Dev",
    "Static",
    "Dynamic",
    "Remote",
    "Local",
    "Public",
    "Private",
    "Content",
    "Encoding",
    "Type",
    "Types",
    "Error",
    "Errors",
    "Value",
    "Values",
    "Name",
    "Names",
    "Path",
    "Paths",
];

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `needle` occurs in `hay` as a whole word.
pub fn contains_word(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut from = 0;
    while let Some(offset) = hay[from..].find(needle) {
        let start = from + offset;
        let end = start + needle.len();
        let before = hay[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let after = hay[end..].chars().next().is_none_or(|c| !is_word_char(c));
        if before && after {
            return true;
        }
        from = start + needle.len().max(1);
        if from > hay.len() {
            break;
        }
    }
    false
}

/// Identifier-shaped words of a question, in order: qualified names
/// (`Flask.wsgi_app`, `Foo::bar`), snake_case, camelCase, PascalCase with two
/// humps, anything in backticks, and a Capitalized word next to a code noun
/// ("Upload model", "class Upload").
pub fn identifiers(question: &str) -> Vec<String> {
    let p = patterns();
    let mut found: Vec<String> = Vec::new();
    let mut push = |name: &str| {
        let name = name.trim_end_matches("()");
        if name.len() >= 2
            && found.len() < MAX_IDENTIFIERS
            && !STOP.contains(&name)
            && !found.iter().any(|f| f == name)
        {
            found.push(name.to_owned());
        }
    };
    for capture in p.backticked.captures_iter(question) {
        let inner = capture[1].trim();
        if p.token
            .find(inner)
            .is_some_and(|m| m.as_str().len() == inner.trim_end_matches("()").len())
        {
            push(inner);
        }
    }
    let matches: Vec<_> = p.token.find_iter(question).collect();
    for (index, found_token) in matches.iter().enumerate() {
        let token = found_token.as_str();
        let qualified = token.contains("::") || token.contains('.') || token.contains('#');
        if qualified {
            // Not `e.g.` or a file name: every segment is a plausible name.
            let segments: Vec<&str> = token
                .split(['.', '#'])
                .flat_map(|s| s.split("::"))
                .collect();
            let plausible = segments
                .iter()
                .all(|s| s.len() >= 2 && s.chars().any(|c| c.is_alphabetic()));
            let file = segments
                .last()
                .is_some_and(|ext| FILE_EXTENSIONS.contains(ext));
            if plausible && !file {
                push(token);
            } else if plausible && file && segments.len() == 2 {
                // `Javalin.java` or `upload_serializer.rb`: the file stem is
                // the class or module agents mean, when it is shaped like one.
                let stem = segments[0];
                let capitalized = stem.starts_with(|c: char| c.is_uppercase())
                    && stem.chars().any(|c| c.is_lowercase());
                if stem.contains('_') || p.camel.is_match(stem) || capitalized {
                    push(stem);
                }
            }
            continue;
        }
        let has_lower = token.chars().any(|c| c.is_lowercase());
        let snake = token.contains('_') && token.chars().any(|c| c.is_alphabetic());
        let camel = has_lower && p.camel.is_match(token);
        let pascal = p.pascal.is_match(token);
        if snake || camel || pascal {
            push(token);
            continue;
        }
        if token.starts_with(|c: char| c.is_uppercase()) && has_lower {
            let after = question[found_token.end()..].trim_start();
            // "Upload ActiveRecord model": the framework name in between does
            // not hide the noun.
            let next = matches[index + 1..]
                .iter()
                .map(|m| m.as_str())
                .find(|word| !STOP.contains(word))
                .map(str::to_ascii_lowercase);
            let previous = index
                .checked_sub(1)
                .and_then(|i| matches.get(i))
                .map(|m| m.as_str().to_ascii_lowercase());
            let noun_after = after.starts_with(|c: char| c.is_alphabetic())
                && next.as_deref().is_some_and(|w| CODE_NOUNS.contains(&w));
            let noun_before = previous.as_deref().is_some_and(|w| CODE_NOUNS.contains(&w));
            let repeated = question.matches(token).count() >= 2;
            let prose = PROSE.contains(&token);
            let sentence_start = question[..found_token.start()]
                .trim_end()
                .chars()
                .next_back()
                .is_none_or(|c| matches!(c, '.' | ':' | ';' | '!' | '?'));
            if noun_after || noun_before || (repeated && !prose) || (!prose && !sentence_start) {
                push(token);
            }
        }
    }
    found
}

pub const FILE_EXTENSIONS: &[&str] = &[
    "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "rb", "rs", "go", "java", "kt", "cs", "php",
    "swift", "scala", "json", "md", "yml", "yaml", "toml", "html", "css", "scss", "vue", "svelte",
];

/// A Rust `impl` block: the only Rust definition recorded as a class (structs,
/// enums and traits are types).
fn is_rust_impl(navigation: &NavigationIndex, reference: DefinitionRef) -> bool {
    navigation.get(reference).kind == DefinitionKind::Class
        && navigation.path(reference).ends_with(".rs")
}

/// Everything the question names that the index defines, as pins.
pub fn floor(question: &str, navigation: &NavigationIndex, corpus: &[Chunk]) -> Floor {
    resolve(
        identifiers(question),
        question,
        navigation,
        corpus,
        MAX_PINS,
    )
}

/// Names given explicitly (`symbols`): each is looked up like a question's
/// identifier, with the names themselves as the hint text and room for all.
pub fn pins_for_names(names: &[String], navigation: &NavigationIndex, corpus: &[Chunk]) -> Floor {
    let hint = names.join(" ");
    resolve(
        names.to_vec(),
        &hint,
        navigation,
        corpus,
        names.len().max(1),
    )
}

/// Explicit type lookup with a small amount of its implementation. Callers
/// opt in; ordinary name lookup and question-derived floors stay unchanged.
/// Rust ownership is established from syntax in the same file and module,
/// never from a shared leaf name alone. Trait impls and unresolved owners are
/// deliberately left to ordinary search.
pub fn pins_for_names_with_rust_impls(
    names: &[String],
    navigation: &NavigationIndex,
    corpus: &[Chunk],
) -> Floor {
    const MAX_IMPLS_PER_TYPE: usize = 2;
    const MAX_IMPLS: usize = 4;
    const MAX_IMPL_CHARS: usize = 12_000;

    let mut result = pins_for_names(names, navigation, corpus);
    let mut files = BTreeMap::new();
    let mut added = Vec::new();
    let mut chars = 0;
    let mut examined_pins = 0;
    let mut skipped: BTreeMap<&str, usize> = BTreeMap::new();
    // Limit both file parsing and additions independently of the caller's
    // number of explicit symbols. The declaration pins are never replaced.
    for pin in result.pins.iter().take(MAX_IDENTIFIERS) {
        if added.len() == MAX_IMPLS {
            break;
        }
        examined_pins += 1;
        if pin.kind != DefinitionKind::Type || !pin.path.ends_with(".rs") {
            continue;
        }
        // The existing lookup may choose one of several same-named types.
        // Do not turn that heuristic choice into an ownership assertion.
        let definitions: Vec<_> = navigation
            .lookup(&pin.name)
            .iter()
            .filter(|r| navigation.get(**r).kind == DefinitionKind::Type)
            .collect();
        if definitions.len() != 1 {
            *skipped.entry("ambiguous_type").or_default() += 1;
            continue;
        }
        let Some(file) = files
            .entry(pin.path.as_str())
            .or_insert_with(|| rust_file(corpus, &pin.path))
            .as_ref()
        else {
            *skipped
                .entry("source_unavailable_or_unparseable")
                .or_default() += 1;
            continue;
        };
        let Some(scope) = rust_type_scope(file.tree.root_node(), &file.text, pin, 0) else {
            *skipped.entry("concrete_type_scope_unresolved").or_default() += 1;
            continue;
        };
        let mut count = 0;
        let mut cursor = scope.walk();
        for item in scope.named_children(&mut cursor) {
            if count == MAX_IMPLS_PER_TYPE || added.len() == MAX_IMPLS {
                break;
            }
            if item.kind() != "impl_item" {
                continue;
            }
            if item.child_by_field_name("trait").is_some() {
                *skipped.entry("trait_impl").or_default() += 1;
                continue;
            }
            let Some(mut owner) = item.child_by_field_name("type") else {
                continue;
            };
            // `impl<T> Wrapper<T>` implements Wrapper, not its argument T.
            // Only `self::Type` is resolvable without import/module analysis.
            while owner.kind() == "generic_type" {
                let Some(inner) = owner.child_by_field_name("type") else {
                    break;
                };
                owner = inner;
            }
            let owns_type = match owner.kind() {
                "type_identifier" => file.text[owner.byte_range()] == pin.name,
                "scoped_type_identifier" => {
                    owner
                        .child_by_field_name("path")
                        .is_some_and(|path| &file.text[path.byte_range()] == "self")
                        && owner
                            .child_by_field_name("name")
                            .is_some_and(|name| file.text[name.byte_range()] == pin.name)
                }
                _ => false,
            };
            if !owns_type {
                *skipped.entry("different_or_unresolved_owner").or_default() += 1;
                continue;
            }
            let Some(first) = rust_outer_attributes(item) else {
                *skipped.entry("multiline_attribute").or_default() += 1;
                continue;
            };
            let start = first.start_position().row + 1;
            let end = rust_end_line(item);
            let declaration = item.start_position().row + 1;
            // Match the unchanged renderer's attachment bound. Restrict the
            // header to whole one-line attributes and line comments so no
            // condition can disappear during its declaration expansion.
            if declaration - start > 24
                || file.lines.range(start..declaration).any(|(_, line)| {
                    let line = line.trim();
                    !(line.starts_with("#[") || line.starts_with("//"))
                })
            {
                *skipped.entry("unpreservable_attribute_header").or_default() += 1;
                continue;
            }
            let before = file.text[..first.start_byte()]
                .rsplit('\n')
                .next()
                .unwrap_or("");
            let after = file.text[item.end_byte()..]
                .split('\n')
                .next()
                .unwrap_or("")
                .trim();
            if end - start + 1 > search::FUNCTION_CHUNK_LINES
                || !before.trim().is_empty()
                || !(after.is_empty() || after.starts_with("//"))
            {
                *skipped.entry("span_too_large_or_shared_line").or_default() += 1;
                continue;
            }
            let Some(definition) = navigation.definitions(&pin.path).iter().find(|d| {
                d.complete
                    && d.kind == DefinitionKind::Class
                    && d.start_line == item.start_position().row + 1
                    && d.end_line == end
            }) else {
                *skipped.entry("index_span_unresolved").or_default() += 1;
                continue;
            };
            if result
                .pins
                .iter()
                .chain(added.iter())
                .any(|p: &Pin| p.path == pin.path && p.start_line <= start && p.end_line >= end)
            {
                *skipped.entry("already_pinned").or_default() += 1;
                continue;
            }
            let Some(text) = span_text(&file.lines, start, end) else {
                continue;
            };
            let length = text.chars().count();
            if chars + length > MAX_IMPL_CHARS {
                *skipped.entry("character_budget").or_default() += 1;
                continue;
            }
            chars += length;
            count += 1;
            let mut implementation = Pin::new(definition, &pin.path, text);
            // Outer attributes are siblings in the Rust grammar. Preserve
            // them, especially cfg/cfg_attr, rather than implying the body
            // applies unconditionally. Source line provenance stays exact.
            implementation.start_line = start;
            implementation.chunk.start_line = start;
            added.push(implementation);
        }
    }
    crate::diagnostics::event("floor.rust_impls", || {
        serde_json::json!({
            "baselinePins": result.pins.len(),
        "examinedPins": examined_pins,
        "examinedFiles": files.len(),
        "parsedFiles": files.values().filter(|file| file.is_some()).count(),
            "addedCharacters": chars,
            "added": added,
            "skipped": skipped,
            "limits": {
                "blocksPerType": MAX_IMPLS_PER_TYPE, "blocks": MAX_IMPLS,
                "linesPerBlock": search::FUNCTION_CHUNK_LINES,
                "characters": MAX_IMPL_CHARS, "examinedPins": MAX_IDENTIFIERS,
            },
        })
    });
    result.added_rust_impls = added.len();
    result.pins.extend(added);
    result
}

struct RustFile<'a> {
    text: String,
    tree: tree_sitter::Tree,
    lines: BTreeMap<usize, &'a str>,
}

fn rust_file<'a>(corpus: &'a [Chunk], path: &str) -> Option<RustFile<'a>> {
    let mut lines = BTreeMap::new();
    for chunk in corpus.iter().filter(|c| c.path == path) {
        for (line, text) in search::chunk_lines(chunk)? {
            if lines
                .insert(line, text)
                .is_some_and(|previous| previous != text)
            {
                return None;
            }
        }
    }
    let last = *lines.last_key_value()?.0;
    // Missing source lines could erase a module boundary and invent ownership.
    // Bound allocation before reconstructing a potentially sparse snapshot.
    if last != lines.len()
        || lines.values().map(|line| line.len() + 1).sum::<usize>()
            > crate::navigation::PARSED_FILE_BYTES
    {
        return None;
    }
    let text = span_text(&lines, 1, last)?;
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .ok()?;
    let started = std::time::Instant::now();
    let mut cancel =
        |_: &tree_sitter::ParseState| started.elapsed() > std::time::Duration::from_millis(50);
    let mut read = |offset: usize, _: tree_sitter::Point| &text.as_bytes()[offset..];
    let tree = parser.parse_with_options(
        &mut read,
        None,
        Some(tree_sitter::ParseOptions::new().progress_callback(&mut cancel)),
    )?;
    if tree.root_node().has_error() {
        return None;
    }
    Some(RustFile { text, tree, lines })
}

fn rust_end_line(node: tree_sitter::Node<'_>) -> usize {
    let end = node.end_position();
    end.row + usize::from(end.column != 0)
}

fn rust_outer_attributes(mut item: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut previous = item.prev_named_sibling();
    while let Some(node) = previous {
        match node.kind() {
            "attribute_item" => {
                // The shared excerpt renderer preserves one-line attributes,
                // but may omit a multiline attribute when expanding an impl.
                // Abstain rather than hide the condition or alter all backends.
                if rust_end_line(node) != node.start_position().row + 1 {
                    return None;
                }
                item = node;
            }
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        previous = node.prev_named_sibling();
    }
    Some(item)
}

/// Locate the declaration's actual lexical module. Rust navigation currently
/// indexes module members by leaf name, so its `qualified` field cannot prove
/// that an impl in a sibling module belongs to this declaration.
fn rust_type_scope<'a>(
    scope: tree_sitter::Node<'a>,
    text: &str,
    pin: &Pin,
    depth: usize,
) -> Option<tree_sitter::Node<'a>> {
    if depth >= 32 {
        return None;
    }
    let mut cursor = scope.walk();
    for item in scope.named_children(&mut cursor) {
        if matches!(item.kind(), "struct_item" | "enum_item" | "union_item")
            && item.start_position().row + 1 == pin.start_line
            && rust_end_line(item) == pin.end_line
            && item
                .child_by_field_name("name")
                .is_some_and(|name| text[name.byte_range()] == pin.name)
        {
            return Some(scope);
        }
        if item.kind() == "mod_item"
            && let Some(found) = item
                .child_by_field_name("body")
                .and_then(|body| rust_type_scope(body, text, pin, depth + 1))
        {
            return Some(found);
        }
    }
    None
}

fn resolve(
    identifiers: Vec<String>,
    question: &str,
    navigation: &NavigationIndex,
    corpus: &[Chunk],
    max_pins: usize,
) -> Floor {
    let mut result = Floor {
        identifiers: identifiers.clone(),
        ..Floor::default()
    };
    let mut lines_by_path: BTreeMap<&str, BTreeMap<usize, &str>> = BTreeMap::new();
    let mut seen: HashSet<(String, usize, usize)> = HashSet::new();
    for identifier in &identifiers {
        if result.pins.len() == max_pins {
            break;
        }
        let mut candidates = lookup(navigation, identifier);
        if candidates.is_empty() {
            continue;
        }
        // A Rust type with several `impl` blocks is one definition, not one
        // per block: the struct, enum or trait is what its name means.
        if candidates.iter().any(|r| !is_rust_impl(navigation, *r)) {
            candidates.retain(|r| !is_rust_impl(navigation, *r));
        }
        let leaf = leaf_of(identifier);
        let hinted = |reference: &DefinitionRef| {
            container_hint(navigation, *reference, question)
                || path_hint(navigation.path(*reference), leaf, question)
        };
        let non_test = candidates
            .iter()
            .filter(|r| !search::is_test_path(navigation.path(**r)))
            .count();
        if non_test >= COMMON_NAME_DEFINITIONS {
            // Nesting disambiguates on its own: `Upload` the model is the one
            // top-level `Upload`; `SiteSetting.Upload` and the plugin modules
            // are not what a bare `Upload` means.
            let top_level: Vec<DefinitionRef> = candidates
                .iter()
                .copied()
                .filter(|r| {
                    navigation.get(*r).qualified == leaf
                        && !search::is_test_path(navigation.path(*r))
                })
                .collect();
            if top_level.len() == 1 && !candidates.iter().any(&hinted) {
                let others: Vec<DefinitionRef> = candidates
                    .iter()
                    .copied()
                    .filter(|r| *r != top_level[0])
                    .collect();
                candidates = top_level;
                candidates.extend(others);
            } else {
                candidates.retain(|r| hinted(r));
            }
            if candidates.is_empty() {
                result.notes.push(format!(
                    "`{leaf}` is defined in {non_test} places; name its class or file to pin one."
                ));
                continue;
            }
        }
        candidates.sort_by_cached_key(|r| {
            let definition = navigation.get(*r);
            let path = navigation.path(*r);
            (
                !container_hint(navigation, *r, question),
                !path_hint(path, leaf, question),
                search::is_test_path(path),
                !definition.exported(),
                path.len(),
                path.to_owned(),
                definition.start_line,
            )
        });
        let Some(chosen) = candidates.first().copied() else {
            continue;
        };
        let definition = navigation.get(chosen);
        let path = navigation.path(chosen);
        let key = (path.to_owned(), definition.start_line, definition.end_line);
        if seen.contains(&key) {
            continue;
        }
        let lines = lines_by_path
            .entry(path)
            .or_insert_with(|| file_lines(corpus, path));
        let Some(text) = span_text(lines, definition.start_line, definition.end_line) else {
            continue;
        };
        seen.insert(key);
        result.pins.push(Pin::new(definition, path, text));
        let others: Vec<String> = candidates
            .iter()
            .skip(1)
            .filter(|r| !search::is_test_path(navigation.path(**r)))
            .take(ALSO_DEFINED)
            .map(|r| format!("{}:{}", navigation.path(*r), navigation.get(*r).start_line))
            .collect();
        if !others.is_empty() {
            let more = candidates.len().saturating_sub(1 + others.len());
            result.notes.push(format!(
                "`{}` is also defined in {}{}.",
                definition.name,
                others.join(", "),
                if more > 0 {
                    format!(" and {more} more")
                } else {
                    String::new()
                }
            ));
        }
    }
    result
}

/// The pin for one definition: its whole span as a chunk, when the snapshot
/// holds every line of it.
pub fn pin_for(
    navigation: &NavigationIndex,
    corpus: &[Chunk],
    reference: DefinitionRef,
) -> Option<Pin> {
    let definition = navigation.get(reference);
    let path = navigation.path(reference);
    let lines = file_lines(corpus, path);
    let text = span_text(&lines, definition.start_line, definition.end_line)?;
    Some(Pin::new(definition, path, text))
}

/// For "who calls X" and "tests for X": the name may be a plain word
/// (`authenticate`), so when the identifier rules found nothing, every word
/// of the question that the index defines is a candidate; the last one wins,
/// preferring a top-level, non-test definition.
pub fn named_target(question: &str, navigation: &NavigationIndex, corpus: &[Chunk]) -> Option<Pin> {
    let found = floor(question, navigation, corpus);
    if let Some(pin) = found.pins.into_iter().next() {
        return Some(pin);
    }
    let words: Vec<&str> = patterns()
        .token
        .find_iter(question)
        .map(|m| m.as_str())
        .filter(|w| w.len() >= 3 && !CALLERS_WORDS.contains(&w.to_ascii_lowercase().as_str()))
        .collect();
    // A plain word may name a class through its Rails spelling: "models with
    // belongs_to :upload" or "who uses uploads" mean `Upload`. Such a class
    // outranks a method that happens to share the word (`Foo.uploads`).
    type Rank = (bool, bool, bool, bool, usize);
    let mut best: Option<(Rank, usize, DefinitionRef)> = None;
    for (position, word) in words.iter().enumerate() {
        let lowered = word.to_ascii_lowercase();
        let class_name = crate::rails::camelize(&crate::rails::singularize(&lowered));
        let mut candidates: Vec<(bool, DefinitionRef)> = navigation
            .lookup(word)
            .iter()
            .map(|r| (false, *r))
            .collect();
        if class_name != *word {
            candidates.extend(navigation.lookup(&class_name).iter().map(|r| (true, *r)));
        }
        for (derived, r) in candidates {
            let d = navigation.get(r);
            let is_type = matches!(d.kind, DefinitionKind::Class | DefinitionKind::Type);
            if derived && !is_type {
                continue;
            }
            let key = (
                search::is_test_path(navigation.path(r)),
                !(is_type && d.container.is_none()),
                d.qualified != d.name,
                !d.exported(),
                navigation.path(r).len(),
            );
            // Later words win ties: "callers of X in Y" names X last.
            if best
                .as_ref()
                .is_none_or(|(k, p, _)| key < *k || (key == *k && position >= *p))
            {
                best = Some((key, position, r));
            }
        }
    }
    best.and_then(|(_, _, r)| pin_for(navigation, corpus, r))
}

/// Words of a callers or tests question that are never the target.
const CALLERS_WORDS: &[&str] = &[
    "who",
    "calls",
    "call",
    "called",
    "caller",
    "callers",
    "uses",
    "use",
    "used",
    "usage",
    "usages",
    "where",
    "what",
    "which",
    "all",
    "the",
    "every",
    "each",
    "places",
    "sites",
    "site",
    "from",
    "for",
    "and",
    "are",
    "that",
    "this",
    "with",
    "invokes",
    "invoked",
    "references",
    "referenced",
    "reference",
    "tests",
    "test",
    "specs",
    "spec",
    "find",
    "list",
    "show",
    "locate",
    "existing",
    "related",
    "relevant",
    "unit",
    "integration",
    "covering",
    "cover",
    "exercising",
    "function",
    "method",
    "class",
    "definition",
    "implementation",
    "code",
    "file",
    "files",
    "module",
    "internal",
    "non",
];

/// The last segment of a qualified name: `Upload` in `Discourse.Upload`,
/// `url` in `Upload#url` or `Upload::url`.
pub fn leaf_of(identifier: &str) -> &str {
    identifier
        .rsplit(['.', '#', ':'])
        .next()
        .unwrap_or(identifier)
}

fn lookup(navigation: &NavigationIndex, identifier: &str) -> Vec<DefinitionRef> {
    let qualified = identifier.replace("::", ".").replace('#', ".");
    if qualified.contains('.') {
        let found = navigation.lookup_qualified(&qualified);
        if !found.is_empty() {
            return found;
        }
    }
    let leaf = leaf_of(identifier);
    let found = navigation.lookup(leaf);
    if !found.is_empty() {
        return found.to_vec();
    }
    // A case slip inside a name (`getrequestMeta`) is a typo; a different
    // first letter is a different kind of name (`Upload` the model is not
    // `upload` the helper).
    let first = leaf.chars().next().map(|c| c.is_uppercase());
    navigation
        .lookup_insensitive(leaf)
        .into_iter()
        .filter(|r| {
            navigation
                .get(*r)
                .name
                .chars()
                .next()
                .map(|c| c.is_uppercase())
                == first
        })
        .collect()
}

/// The definition's container (or any qualifier segment) is a word of the question.
fn container_hint(navigation: &NavigationIndex, reference: DefinitionRef, question: &str) -> bool {
    let definition = navigation.get(reference);
    let Some((prefix, _)) = definition.qualified.rsplit_once('.') else {
        return false;
    };
    prefix
        .split('.')
        .any(|segment| segment.len() >= 2 && contains_word(question, segment))
}

/// A path segment (file stem or directory) is a word of the question. The
/// name itself does not count: `page.tsx` says nothing about which `Page`.
fn path_hint(path: &str, name: &str, question: &str) -> bool {
    let lower = question.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    path.split('/')
        .map(|segment| segment.rsplit_once('.').map_or(segment, |(stem, _)| stem))
        .map(|segment| segment.to_ascii_lowercase())
        .filter(|segment| {
            segment.len() >= 3
                && *segment != name
                && !matches!(
                    segment.as_str(),
                    "src" | "lib" | "app" | "index" | "main" | "mod"
                )
        })
        .any(|segment| contains_word(&lower, &segment))
}

fn file_lines<'a>(corpus: &'a [Chunk], path: &str) -> BTreeMap<usize, &'a str> {
    let mut lines = BTreeMap::new();
    for chunk in corpus.iter().filter(|chunk| chunk.path == path) {
        for (number, text) in search::chunk_lines(chunk).into_iter().flatten() {
            lines.entry(number).or_insert(text);
        }
    }
    lines
}

fn span_text(lines: &BTreeMap<usize, &str>, start: usize, end: usize) -> Option<String> {
    if start == 0 || end < start {
        return None;
    }
    (start..=end)
        .map(|line| lines.get(&line).copied())
        .collect::<Option<Vec<_>>>()
        .map(|lines| lines.join("\n"))
}

/// The shortlist with the pins at its head, within the shortlist limit.
pub fn pinned_shortlist(pins: &[Pin], shortlist: Vec<Chunk>) -> Vec<Chunk> {
    if pins.is_empty() {
        return shortlist;
    }
    let mut out: Vec<Chunk> = pins.iter().map(|pin| pin.chunk.clone()).collect();
    out.extend(
        shortlist
            .into_iter()
            .filter(|chunk| !pins.iter().any(|pin| pin.is(chunk))),
    );
    out.truncate(search::SHORTLIST_LIMIT.max(pins.len()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation::NavigationPreparer;
    use std::sync::Arc;

    #[test]
    fn identifiers_follow_the_shapes_agents_use() {
        let cases: &[(&str, &[&str])] = &[
            (
                "Flask.wsgi_app method definition and what it calls",
                &["Flask.wsgi_app"],
            ),
            (
                "renderToHTMLOrFlight function definition in app-render",
                &["renderToHTMLOrFlight"],
            ),
            (
                "Upload ActiveRecord model definition class Upload",
                &["Upload"],
            ),
            (
                "Upload ActiveRecord model that represents an uploaded file",
                &["Upload"],
            ),
            ("Post model where uploads are validated", &["Post"]),
            (
                "NextNodeServer subclass extending base Server",
                &["NextNodeServer"],
            ),
            (
                "Trace remote image dimension probing: locate the initial URL",
                &[],
            ),
            ("where is `Context` used in the router", &["Context"]),
            (
                "Javalin.java get() post() delete() method definitions",
                &["Javalin"],
            ),
            ("tests in app.py for the wsgi path", &[]),
            (
                "replacement expansion: Captures trait interpolate",
                &["Captures"],
            ),
            ("how does the router match dynamic segments", &[]),
            (
                "Foo::bar and Baz#qux in index.ts, e.g. the handler",
                &["Foo::bar", "Baz#qux"],
            ),
            (
                "getRequestMeta() and add_request_meta",
                &["getRequestMeta", "add_request_meta"],
            ),
        ];
        for (question, expected) in cases {
            assert_eq!(identifiers(question), *expected, "{question}");
        }
    }

    fn corpus(files: &[(&str, &str)]) -> (Vec<Chunk>, NavigationIndex) {
        let mut preparer = NavigationPreparer::default();
        let mut chunks = vec![];
        let mut facts = vec![];
        for (path, text) in files {
            chunks.extend(search::chunk_text(path, text));
            facts.push((*path, Arc::new(preparer.prepare(path, text))));
        }
        (chunks, NavigationIndex::new_shared(facts))
    }

    #[test]
    fn a_named_definition_is_pinned_whole_and_others_are_listed() {
        let (chunks, index) = corpus(&[
            (
                "src/server/next-server.ts",
                "import { BaseServer } from './base-server';\nexport default class NextNodeServer extends BaseServer<Options> {\n  handle() {\n    return 1;\n  }\n}\n",
            ),
            (
                "src/server/base-server.ts",
                "export class BaseServer {\n  handle() { return 0; }\n}\nexport function handle() {}\n",
            ),
            ("test/server.test.ts", "export function handle() {}\n"),
        ]);
        let found = floor(
            "NextNodeServer subclass extending base Server",
            &index,
            &chunks,
        );
        assert_eq!(found.pins.len(), 1);
        let pin = &found.pins[0];
        assert_eq!(
            (pin.path.as_str(), pin.start_line, pin.end_line),
            ("src/server/next-server.ts", 2, 6)
        );
        assert!(
            pin.chunk
                .text
                .starts_with("export default class NextNodeServer")
        );
        assert!(found.notes.is_empty());

        // `handle` is defined three times: the question's class picks the method.
        let found = floor("NextNodeServer `handle` method", &index, &chunks);
        assert_eq!(found.pins.len(), 2);
        assert!(
            found
                .pins
                .iter()
                .any(|p| p.qualified == "NextNodeServer.handle"),
            "{:?}",
            found.pins
        );
        assert_eq!(
            found.notes,
            [
                "`handle` is also defined in src/server/base-server.ts:4, src/server/base-server.ts:2 and 1 more."
            ]
        );

        // Without a hint the exported function wins over the method and the test.
        let found = floor("where is `handle` defined", &index, &chunks);
        assert_eq!(found.pins[0].qualified, "handle");
        assert_eq!(found.pins[0].path, "src/server/base-server.ts");
    }

    #[test]
    fn a_rust_type_with_many_impl_blocks_is_pinned_by_its_name() {
        let source = "pub struct Searcher {\n    x: u8,\n}\n\nimpl Searcher {\n    pub fn new() -> Self { Self { x: 0 } }\n}\n\nimpl std::fmt::Display for Searcher {\n    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { Ok(()) }\n}\n\nimpl std::fmt::Debug for Searcher {\n    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { Ok(()) }\n}\n\nimpl From<u8> for Searcher {\n    fn from(x: u8) -> Self { Self { x } }\n}\n\nimpl Default for Searcher {\n    fn default() -> Self { Self { x: 0 } }\n}\n";
        let (chunks, index) = corpus(&[("crates/searcher/src/searcher.rs", source)]);
        let floor_ = floor("how does the Searcher struct work", &index, &chunks);
        assert_eq!(floor_.pins.len(), 1, "{:?}", floor_.notes);
        assert_eq!((floor_.pins[0].start_line, floor_.pins[0].end_line), (1, 3));
        // Methods inside the impls are still found by their qualified names.
        let floor_ = floor("Searcher.new constructor", &index, &chunks);
        assert_eq!(floor_.pins[0].qualified, "Searcher.new");
    }

    #[test]
    fn explicit_rust_impls_keep_generic_ownership_and_original_lookup() {
        let source = "pub struct CaptureBuffer<T> { value: T }\n\
            impl<T> CaptureBuffer<T> {\n\
                pub fn into_value(self) -> T { self.value }\n\
            }\n\
            impl<T: std::fmt::Debug> std::fmt::Debug for CaptureBuffer<T> {\n\
                fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { write!(f, \"{:?}\", self.value) }\n\
            }\n\
            struct T;\n\
            struct OtherBuffer;\n\
            impl OtherBuffer { fn unrelated() {} }\n";
        let (chunks, index) = corpus(&[("src/buffer.rs", source)]);
        let names = vec!["CaptureBuffer".to_owned()];
        let ordinary = pins_for_names(&names, &index, &chunks);
        let expanded = pins_for_names_with_rust_impls(&names, &index, &chunks);
        assert_eq!(ordinary.pins.len(), 1);
        assert_eq!(expanded.pins.len(), 2);
        assert_eq!(expanded.pins[0].chunk, ordinary.pins[0].chunk);
        assert!(expanded.pins[1].chunk.text.contains("into_value"));
        assert!(!expanded.pins[1].chunk.text.contains("fmt("));
        assert!(!expanded.pins[1].chunk.text.contains("unrelated"));
        let argument = pins_for_names_with_rust_impls(&["T".into()], &index, &chunks);
        assert_eq!(
            argument.pins.len(),
            1,
            "a generic argument is not the owner"
        );
    }

    #[test]
    fn rust_impls_require_unambiguous_type_and_lexical_module() {
        let ambiguous = "mod first {\n\
            pub struct CaptureBuffer;\n\
            impl CaptureBuffer { fn first() {} }\n\
            }\n\
            mod second {\n\
            pub struct CaptureBuffer;\n\
            impl CaptureBuffer { fn second() {} }\n\
            }\n";
        let names = vec!["CaptureBuffer".into()];
        let (chunks, index) = corpus(&[("src/buffer.rs", ambiguous)]);
        assert_eq!(
            pins_for_names_with_rust_impls(&names, &index, &chunks)
                .pins
                .len(),
            1
        );

        let scoped = "mod first {\n\
            pub struct CaptureBuffer;\n\
            impl self::CaptureBuffer { fn own_method() {} }\n\
            }\n\
            mod second {\n\
            impl CaptureBuffer { fn sibling_method() {} }\n\
            }\n\
            impl first::CaptureBuffer { fn qualified_method() {} }\n";
        let (chunks, index) = corpus(&[("src/buffer.rs", scoped)]);
        let expanded = pins_for_names_with_rust_impls(&names, &index, &chunks);
        assert_eq!(expanded.pins.len(), 2);
        assert!(expanded.pins[1].chunk.text.contains("own_method"));
        assert!(!expanded.pins[1].chunk.text.contains("sibling_method"));
        assert!(!expanded.pins[1].chunk.text.contains("qualified_method"));
    }

    #[test]
    fn rust_impls_preserve_conditions_and_deduplicate_explicit_names() {
        let source = "struct CaptureBuffer;\n\
            #[cfg(feature = \"capture\")]\n\
            // The condition is part of this implementation's evidence.\n\
            impl CaptureBuffer { fn collect_bytes() {} }\n";
        let (chunks, index) = corpus(&[("src/buffer.rs", source)]);
        let expanded = pins_for_names_with_rust_impls(
            &["CaptureBuffer".into(), "CaptureBuffer".into()],
            &index,
            &chunks,
        );
        assert_eq!(expanded.pins.len(), 2);
        assert_eq!(expanded.pins[1].start_line, 2);
        assert!(expanded.pins[1].chunk.text.starts_with("#[cfg("));
        assert_eq!(
            search::chunk_lines(&expanded.pins[1].chunk)
                .unwrap()
                .count(),
            3
        );

        let multiline = "struct CaptureBuffer;\n#[cfg(\n    feature = \"capture\"\n)]\nimpl CaptureBuffer { fn collect_bytes() {} }\n";
        let (chunks, index) = corpus(&[("src/buffer.rs", multiline)]);
        assert_eq!(
            pins_for_names_with_rust_impls(&["CaptureBuffer".into()], &index, &chunks)
                .pins
                .len(),
            1
        );

        for separator in ["\n".to_owned(), "// attached comment\n".repeat(24)] {
            let detached = format!(
                "struct CaptureBuffer;\n#[cfg(feature = \"capture\")]\n{separator}impl CaptureBuffer {{ fn collect_bytes() {{}} }}\n"
            );
            let (chunks, index) = corpus(&[("src/buffer.rs", &detached)]);
            assert_eq!(
                pins_for_names_with_rust_impls(&["CaptureBuffer".into()], &index, &chunks)
                    .pins
                    .len(),
                1
            );
        }

        let conditional_duplicates = "#[cfg(unix)]\nstruct CaptureBuffer;\n\
            #[cfg(windows)]\nstruct CaptureBuffer;\n\
            impl CaptureBuffer { fn collect_bytes() {} }\n";
        let (chunks, index) = corpus(&[("src/buffer.rs", conditional_duplicates)]);
        assert_eq!(
            pins_for_names_with_rust_impls(&["CaptureBuffer".into()], &index, &chunks)
                .pins
                .len(),
            1
        );
    }

    #[test]
    fn rust_impls_abstain_for_aliases_traits_and_incomplete_source() {
        let source = "struct CaptureBuffer;\n\n\
            impl CaptureBuffer { fn collect_bytes() {} }\n\
            type AliasBuffer = CaptureBuffer;\n\
            trait CaptureTrait { fn collect_bytes(); }\n";
        let (chunks, index) = corpus(&[("src/buffer.rs", source)]);
        for name in ["AliasBuffer", "CaptureTrait"] {
            assert_eq!(
                pins_for_names_with_rust_impls(&[name.into()], &index, &chunks)
                    .pins
                    .len(),
                1
            );
        }
        let gapped = vec![
            Chunk {
                path: "src/buffer.rs".into(),
                start_line: 1,
                end_line: 1,
                text: "struct CaptureBuffer;".into(),
                lexical_score: 0.0,
            },
            Chunk {
                path: "src/buffer.rs".into(),
                start_line: 3,
                end_line: 3,
                text: "impl CaptureBuffer { fn collect_bytes() {} }".into(),
                lexical_score: 0.0,
            },
        ];
        assert_eq!(
            pins_for_names_with_rust_impls(&["CaptureBuffer".into()], &index, &gapped)
                .pins
                .len(),
            1
        );
        let mut conflicting = chunks.clone();
        conflicting.push(Chunk {
            path: "src/buffer.rs".into(),
            start_line: 2,
            end_line: 2,
            text: "mod different {".into(),
            lexical_score: 0.0,
        });
        assert_eq!(
            pins_for_names_with_rust_impls(&["CaptureBuffer".into()], &index, &conflicting)
                .pins
                .len(),
            1
        );
        let broken =
            "struct CaptureBuffer;\nimpl CaptureBuffer { fn collect_bytes() {} }\nmod broken {\n";
        let (chunks, index) = corpus(&[("src/buffer.rs", broken)]);
        assert_eq!(
            pins_for_names_with_rust_impls(&["CaptureBuffer".into()], &index, &chunks)
                .pins
                .len(),
            1
        );
    }

    #[test]
    fn rust_impl_additions_share_a_global_bound_and_character_budget() {
        let mut source = String::new();
        let names = vec![
            "FirstBuffer".into(),
            "SecondBuffer".into(),
            "ThirdBuffer".into(),
        ];
        for name in &names {
            source.push_str(&format!("struct {name};\n"));
            for method in ["one", "two", "three"] {
                source.push_str(&format!("impl {name} {{ fn {method}() {{}} }}\n"));
            }
        }
        let (chunks, index) = corpus(&[("src/buffer.rs", &source)]);
        let expanded = pins_for_names_with_rust_impls(&names, &index, &chunks);
        assert_eq!(
            expanded.pins.len(),
            7,
            "three original declarations plus four blocks"
        );
        assert!(
            expanded.pins[3..]
                .iter()
                .all(|p| !p.chunk.text.contains("three()"))
        );
        assert!(
            expanded.pins[..3]
                .iter()
                .all(|p| p.kind == DefinitionKind::Type)
        );

        let source = format!(
            "struct CaptureBuffer;\nimpl CaptureBuffer {{ fn huge() {{ let _ = \"{}\"; }} }}\nimpl CaptureBuffer {{ fn small() {{}} }}\n",
            "x".repeat(12_001)
        );
        let (chunks, index) = corpus(&[("src/buffer.rs", &source)]);
        let expanded = pins_for_names_with_rust_impls(&["CaptureBuffer".into()], &index, &chunks);
        assert_eq!(expanded.pins.len(), 2);
        assert!(expanded.pins[1].chunk.text.contains("small()"));
    }

    #[test]
    fn common_names_need_a_hint_and_pins_lead_the_shortlist() {
        let files: Vec<(String, String)> = ["home", "shop", "blog", "docs", "auth", "admin"]
            .iter()
            .map(|area| {
                (
                    format!("src/pages/{area}/page.tsx"),
                    "export default function Page() { return null; }\n".to_owned(),
                )
            })
            .collect();
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        let (chunks, index) = corpus(&refs);
        let floor_ = floor("the Page component", &index, &chunks);
        assert!(floor_.pins.is_empty());
        assert_eq!(
            floor_.notes,
            ["`Page` is defined in 6 places; name its class or file to pin one."]
        );
        // One top-level definition among nested ones needs no hint.
        let mut nested: Vec<(String, String)> = files.clone();
        nested.push((
            "src/models/page.tsx".into(),
            "export class Page {}\n".into(),
        ));
        for (_, text) in nested.iter_mut().take(6) {
            // Six methods named `Page` on other classes: the name is common.
            *text = "export class Admin { Page() { return 1; } }\n".to_owned();
        }
        let refs2: Vec<(&str, &str)> = nested
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        let (chunks2, index2) = corpus(&refs2);
        let found = floor("the Page class", &index2, &chunks2);
        assert_eq!(found.pins.len(), 1, "{:?}", found.notes);
        assert_eq!(found.pins[0].path, "src/models/page.tsx");
        let floor_ = floor("the Page component in admin", &index, &chunks);
        assert_eq!(floor_.pins.len(), 1);
        assert_eq!(floor_.pins[0].path, "src/pages/admin/page.tsx");
        let shortlist = pinned_shortlist(&floor_.pins, chunks.clone());
        assert!(floor_.pins[0].is(&shortlist[0]));
        assert_eq!(shortlist.len(), chunks.len());
    }
}
