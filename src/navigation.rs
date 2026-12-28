//! Cached syntax facts and conservative, snapshot-local JavaScript navigation.
//!
//! Parsing establishes syntax, not runtime types. Relationships require a local
//! binding or an explicit import whose target is unambiguous in this snapshot.
use crate::context::step_budget;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tree_sitter::{Node, ParseOptions, Parser};

const MAX_FACTS: usize = 32_768;
/// Files of a supported language are parsed up to this size. Bigger than the
/// lexical cap because a generated or bundled source file can hold the
/// definitions agents ask for most; see `search::file_byte_limit`.
pub const PARSED_FILE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefinitionKind {
    Function,
    Constant,
    Type,
    Class,
    Method,
    Module,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Definition {
    pub name: String,
    /// The name with its containers: `Server.handle`, `routes.list`. Equal to
    /// `name` for a top-level definition.
    pub qualified: String,
    /// Index of the enclosing class or object definition in the same file.
    pub container: Option<usize>,
    pub start_line: usize,
    pub end_line: usize,
    pub complete: bool,
    pub kind: DefinitionKind,
    exports: Vec<String>,
    start_byte: usize,
    end_byte: usize,
    namespace: Namespace,
}

impl Definition {
    pub fn exported(&self) -> bool {
        !self.exports.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Namespace {
    Value,
    Type,
    Both,
}
impl Namespace {
    fn accepts(self, other: Self) -> bool {
        self == Self::Both || other == Self::Both || self == other
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum BindingTarget {
    Definition(usize),
    Import(usize),
    Opaque,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reference {
    pub name: String,
    pub line: usize,
    pub is_call: bool,
    namespace: Namespace,
    target: BindingTarget,
    caller: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Import {
    pub local: String,
    pub imported: String,
    pub specifier: String,
    pub type_only: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ModuleConfig {
    pub base_url: Option<String>,
    pub paths: BTreeMap<String, Vec<String>>,
    pub extends: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FileFacts {
    pub definitions: Vec<Definition>,
    pub references: Vec<Reference>,
    pub imports: Vec<Import>,
    pub config: Option<ModuleConfig>,
    path: String,
    digest: Vec<u8>,
    lines: usize,
    bytes: usize,
    valid: bool,
    /// The file had syntax errors: definitions were kept, relationships were not.
    partial: bool,
    /// The language's visitor records definitions only (no bindings, imports
    /// or references): relationships come from the lexical fallback.
    definitions_only: bool,
}

/// One file's facts as an index keeps them: packed, and unpacked only when
/// something looks into the file. Most files are never looked into, and the
/// unpacked form is several times larger. With a saved index not even the
/// packed facts are held: they are read from it when first looked into.
pub struct PackedFacts {
    summary: Arc<[u8]>,
    facts: Packed,
    /// The facts, and the bytes counted as kept for them.
    unpacked: OnceLock<(FileFacts, usize)>,
}
#[derive(Clone)]
enum Packed {
    Held(Arc<[u8]>),
    /// In a saved index, under this path and content digest.
    Saved(Arc<SavedFacts>, Arc<str>, Arc<str>),
}

/// The packed facts saved for a path and a content digest; an error when
/// they are missing or damaged.
type ReadFacts = Box<dyn Fn(&str, &str) -> anyhow::Result<Vec<u8>> + Send + Sync>;

/// Reads packed facts out of one saved index and counts what is kept
/// unpacked of them.
pub(crate) struct SavedFacts {
    read: ReadFacts,
    /// Told that facts could not be read, so that the saved index is not
    /// used again.
    failed: Box<dyn Fn() + Send + Sync>,
    kept_bytes: std::sync::atomic::AtomicUsize,
}
impl SavedFacts {
    pub(crate) fn new(
        read: impl Fn(&str, &str) -> anyhow::Result<Vec<u8>> + Send + Sync + 'static,
        failed: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            read: Box::new(read),
            failed: Box::new(failed),
            kept_bytes: std::sync::atomic::AtomicUsize::new(0),
        })
    }
    /// A rough count of the bytes of unpacked facts that were read from the
    /// saved index and are still kept.
    pub(crate) fn kept_bytes(&self) -> usize {
        self.kept_bytes.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Unpacked facts take about this many times their packed size.
const UNPACKED_TIMES: usize = 4;

impl PackedFacts {
    pub fn pack(facts: &FileFacts) -> Self {
        Self {
            // Bytes that fail to unpack read as a file without facts.
            summary: postcard::to_allocvec(&facts.summary())
                .unwrap_or_default()
                .into(),
            facts: Packed::Held(postcard::to_allocvec(facts).unwrap_or_default().into()),
            unpacked: OnceLock::new(),
        }
    }
    /// From the two packed parts, as `saved` returns them.
    #[cfg(test)]
    pub(crate) fn from_saved(summary: Vec<u8>, facts: Vec<u8>) -> Self {
        Self {
            summary: summary.into(),
            facts: Packed::Held(facts.into()),
            unpacked: OnceLock::new(),
        }
    }
    /// With the packed facts left in a saved index, under `path` and the
    /// content `digest`, to be read from there when first looked into.
    pub(crate) fn left_in(
        saved: &Arc<SavedFacts>,
        summary: &[u8],
        path: &str,
        digest: &str,
    ) -> Self {
        Self {
            summary: summary.into(),
            facts: Packed::Saved(Arc::clone(saved), path.into(), digest.into()),
            unpacked: OnceLock::new(),
        }
    }
    /// The same facts, with nothing unpacked.
    pub(crate) fn forgotten(&self) -> Self {
        Self {
            summary: Arc::clone(&self.summary),
            facts: self.facts.clone(),
            unpacked: OnceLock::new(),
        }
    }
    /// The packed summary and the packed facts; the latter empty when they
    /// were left in a saved index.
    pub(crate) fn saved(&self) -> (&[u8], &[u8]) {
        match &self.facts {
            Packed::Held(facts) => (&self.summary, facts),
            Packed::Saved(..) => (&self.summary, &[]),
        }
    }
    pub(crate) fn summary(&self) -> FactsSummary {
        postcard::from_bytes(&self.summary).unwrap_or_default()
    }
    /// The facts, unpacked on first use and then kept. Facts that do not
    /// unpack, or are not well formed, read as a file without facts. Facts
    /// that cannot be read from a saved index do too, and that is reported.
    pub fn facts(&self) -> &FileFacts {
        let unpack = |bytes: &[u8]| {
            postcard::from_bytes::<FileFacts>(bytes)
                .ok()
                .filter(FileFacts::well_formed)
        };
        &self
            .unpacked
            .get_or_init(|| match &self.facts {
                Packed::Held(bytes) => (unpack(bytes).unwrap_or_default(), 0),
                Packed::Saved(saved, path, digest) => match (saved.read)(path, digest) {
                    // What comes back is what was saved: the reader checks
                    // it. Facts that do not unpack or are not well formed
                    // were saved so, and are those of a file without facts
                    // here as they are when held. Nothing is wrong with the
                    // saved index.
                    Ok(bytes) => match unpack(&bytes) {
                        Some(facts) => {
                            let kept = bytes.len() * UNPACKED_TIMES;
                            saved
                                .kept_bytes
                                .fetch_add(kept, std::sync::atomic::Ordering::Relaxed);
                            (facts, kept)
                        }
                        None => (FileFacts::default(), 0),
                    },
                    Err(_) => {
                        (saved.failed)();
                        (FileFacts::default(), 0)
                    }
                },
            })
            .0
    }
    /// The facts were taken from this text: see `FileFacts::matches_captured_source`.
    pub(crate) fn matches_captured_source(&self, bytes: usize, digest: &[u8; 32]) -> bool {
        let summary = self.summary();
        summary.bytes == bytes && summary.digest.as_slice() == digest
    }
}
impl Drop for PackedFacts {
    fn drop(&mut self) {
        if let (Packed::Saved(saved, ..), Some((_, kept))) = (&self.facts, self.unpacked.get()) {
            saved
                .kept_bytes
                .fetch_sub(*kept, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// What name lookups need from one file's facts, without the facts: enough
/// to say which files define or call a name. The facts themselves are only
/// needed for the files a question then looks into.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct FactsSummary {
    valid: bool,
    partial: bool,
    definitions_only: bool,
    /// Size and digest of the text the facts were taken from.
    bytes: usize,
    digest: Vec<u8>,
    /// The leaf name of each definition, in order.
    definitions: Vec<String>,
    /// Each call made from inside a definition, in order: the reference's
    /// number, and the name it binds to within the file (a definition's name,
    /// or the imported name).
    calls: Vec<(u32, String)>,
}

impl FileFacts {
    pub(crate) fn summary(&self) -> FactsSummary {
        FactsSummary {
            valid: self.valid,
            partial: self.partial,
            definitions_only: self.definitions_only,
            bytes: self.bytes,
            digest: self.digest.clone(),
            definitions: self
                .definitions
                .iter()
                .map(|definition| definition.name.clone())
                .collect(),
            calls: self
                .references
                .iter()
                .enumerate()
                .filter(|(_, reference)| reference.is_call && reference.caller.is_some())
                .filter_map(|(number, reference)| {
                    let name = match reference.target {
                        BindingTarget::Definition(id) => {
                            self.definitions.get(id).map(|d| d.name.as_str())
                        }
                        BindingTarget::Import(id) => {
                            self.imports.get(id).map(|i| i.imported.as_str())
                        }
                        BindingTarget::Opaque => None,
                    }?;
                    Some((u32::try_from(number).ok()?, name.to_owned()))
                })
                .collect(),
        }
    }

    /// Parsed, with definitions worth aligning chunks to.
    pub fn has_definitions(&self) -> bool {
        self.valid && !self.definitions.is_empty()
    }
    pub fn matches_source(&self, path: &str, text: &str) -> bool {
        self.matches_captured_source(path, text.len(), &Sha256::digest(text.as_bytes()).into())
            && self.lines == text.bytes().filter(|b| *b == b'\n').count() + 1
    }

    /// Reuse a digest computed from the exact captured text during discovery.
    /// The caller must pass the digest of BOM-stripped text, matching prepare().
    /// Cache-envelope integrity protects these derived facts; content identity
    /// still comes from fresh file bytes, never timestamps or cached digests.
    pub(crate) fn matches_captured_source(
        &self,
        path: &str,
        bytes: usize,
        digest: &[u8; 32],
    ) -> bool {
        self.path == path
            && self.bytes == bytes
            && self.digest.as_slice() == digest
            && self.well_formed()
    }

    /// Every count and position is within bounds: what a reader relies on.
    fn well_formed(&self) -> bool {
        let bytes = self.bytes;
        self.lines > 0
            && self.lines <= bytes.saturating_add(1)
            && self.definitions.len() <= MAX_FACTS
            && self.references.len() <= MAX_FACTS
            && self.imports.len() <= MAX_FACTS
            && (self.valid
                || (self.definitions.is_empty()
                    && self.references.is_empty()
                    && self.imports.is_empty()))
            && (!(self.partial || self.definitions_only) || self.references.is_empty())
            && self.definitions.iter().all(|d| {
                d.start_line > 0
                    && d.start_line <= d.end_line
                    && d.end_line <= self.lines
                    && d.start_byte <= d.end_byte
                    && d.end_byte <= self.bytes
                    // A name may be empty: JavaScript allows a method under
                    // the key "" (old selector engines have one).
                    && d.qualified.ends_with(d.name.as_str())
                    && d.container.is_none_or(|i| i < self.definitions.len())
            })
            && self.references.iter().all(|r| {
                r.line > 0
                    && r.line <= self.lines
                    && r.caller.is_none_or(|i| i < self.definitions.len())
                    && match r.target {
                        BindingTarget::Definition(i) => i < self.definitions.len(),
                        BindingTarget::Import(i) => i < self.imports.len(),
                        BindingTarget::Opaque => false,
                    }
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Language {
    JavaScript,
    TypeScript,
    Tsx,
    Python,
    Go,
    Rust,
    Ruby,
    Java,
    Kotlin,
}
impl Language {
    fn of(path: &str) -> Option<Self> {
        Some(match path.rsplit('.').next()? {
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "ts" | "mts" | "cts" => Self::TypeScript,
            "tsx" => Self::Tsx,
            "py" | "pyi" => Self::Python,
            "go" => Self::Go,
            "rs" => Self::Rust,
            "rb" | "rake" | "gemspec" => Self::Ruby,
            "java" => Self::Java,
            "kt" | "kts" => Self::Kotlin,
            _ => return None,
        })
    }
    /// The JavaScript family has scopes, imports and references; the others
    /// record definitions only.
    fn relationships(self) -> bool {
        matches!(self, Self::JavaScript | Self::TypeScript | Self::Tsx)
    }
    fn grammar(self) -> tree_sitter::Language {
        match self {
            Self::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::Ruby => tree_sitter_ruby::LANGUAGE.into(),
            Self::Java => tree_sitter_java::LANGUAGE.into(),
            Self::Kotlin => tree_sitter_kotlin_ng::LANGUAGE.into(),
        }
    }
}

/// A language whose definitions are parsed.
pub fn supports(path: &str) -> bool {
    Language::of(path).is_some()
}

/// Whole lines occupied only by syntax-proven comments. Strings, inline
/// comments beside code, incomplete trees and unsupported files abstain.
pub(crate) fn comment_only_lines(
    path: &str,
    text: &str,
) -> Option<std::collections::BTreeSet<usize>> {
    let language = Language::of(path)?;
    if text.len() > PARSED_FILE_BYTES {
        return None;
    }
    let mut parser = Parser::new();
    parser.set_language(&language.grammar()).ok()?;
    let began = Instant::now();
    let mut cancel = |_: &tree_sitter::ParseState| began.elapsed() > step_budget(40);
    let mut read = |offset: usize, _: tree_sitter::Point| &text.as_bytes()[offset..];
    let tree = parser.parse_with_options(
        &mut read,
        None,
        Some(ParseOptions::new().progress_callback(&mut cancel)),
    )?;
    if tree.root_node().has_error() {
        return None;
    }
    let lines: Vec<_> = text.split('\n').collect();
    let mut result = std::collections::BTreeSet::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if began.elapsed() > step_budget(50) {
            return None;
        }
        if matches!(node.kind(), "comment" | "line_comment" | "block_comment") {
            let a = node.start_position();
            let b = node.end_position();
            // Tree-sitter columns are byte offsets. A newline-terminated
            // comment may end at column zero on the following line.
            let end = if b.column == 0 && b.row > a.row {
                b.row - 1
            } else {
                b.row
            };
            if !lines.get(a.row)?.get(..a.column)?.trim().is_empty() {
                continue;
            }
            if b.column > 0 && !lines.get(b.row)?.get(b.column..)?.trim().is_empty() {
                continue;
            }
            result.extend(a.row + 1..=end + 1);
        } else {
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
    }
    Some(result)
}

/// Remove only parser-proven static import statements from a complete JS/TS
/// snippet. Preserve positions and everything outside the imports. An unknown
/// or partial snippet abstains; it cannot prove a declaration is an import.
pub(crate) fn mask_static_imports(path: &str, text: &str) -> Option<String> {
    let language = Language::of(path)?;
    if !language.relationships() || text.len() > 64 * 1024 {
        return None;
    }
    let mut parser = Parser::new();
    parser.set_language(&language.grammar()).ok()?;
    let started = Instant::now();
    let mut cancel = |_: &tree_sitter::ParseState| started.elapsed() > step_budget(10);
    let mut read = |offset: usize, _: tree_sitter::Point| &text.as_bytes()[offset..];
    let tree = parser.parse_with_options(
        &mut read,
        None,
        Some(ParseOptions::new().progress_callback(&mut cancel)),
    )?;
    if tree.root_node().has_error() {
        return None;
    }
    let mut output = text.as_bytes().to_vec();
    let mut cursor = tree.root_node().walk();
    for node in tree.root_node().named_children(&mut cursor) {
        if node.kind() == "import_statement" {
            for byte in &mut output[node.byte_range()] {
                if !matches!(*byte, b'\n' | b'\r') {
                    *byte = b' ';
                }
            }
        }
    }
    String::from_utf8(output).ok()
}

#[derive(Default)]
pub struct NavigationPreparer {
    parsers: HashMap<Language, Parser>,
}
impl NavigationPreparer {
    pub fn prepare(&mut self, path: &str, text: &str) -> FileFacts {
        let mut facts = FileFacts {
            path: path.into(),
            digest: Sha256::digest(text.as_bytes()).to_vec(),
            lines: text.bytes().filter(|b| *b == b'\n').count() + 1,
            bytes: text.len(),
            ..FileFacts::default()
        };
        if path.rsplit('/').next() == Some("tsconfig.json") {
            facts.config = parse_config(text);
            facts.valid = facts.config.is_some();
            return facts;
        }
        let Some(language) = Language::of(path).filter(|_| text.len() <= PARSED_FILE_BYTES) else {
            return facts;
        };
        let parser = self.parsers.entry(language).or_insert_with(|| {
            let mut parser = Parser::new();
            parser
                .set_language(&language.grammar())
                .expect("bundled parser ABI");
            parser
        });
        let started = Instant::now();
        // 250 ms per 256 KiB: a big file gets proportionally longer before the
        // parse is abandoned, so a slow machine does not silently lose it.
        let budget = step_budget(250 * text.len().div_ceil(256 * 1024).max(1) as u64);
        let mut cancel = |_: &tree_sitter::ParseState| started.elapsed() > budget;
        let mut read = |offset: usize, _: tree_sitter::Point| &text.as_bytes()[offset..];
        let Some(tree) = parser.parse_with_options(
            &mut read,
            None,
            Some(ParseOptions::new().progress_callback(&mut cancel)),
        ) else {
            parser.reset();
            return facts;
        };
        // A partial syntax tree can misidentify scopes. Keep the lexical fallback
        // for relationships in that case, but keep the definitions: a name and
        // its lines are still right wherever the definition's own span parsed.
        facts.partial = tree.root_node().has_error();
        if !language.relationships() {
            facts.definitions_only = true;
            let mut visitor = Definitions {
                text,
                language,
                facts,
                depth: 0,
            };
            visitor.visit(tree.root_node(), None);
            visitor.facts.valid = true;
            return visitor.facts;
        }
        let mut collector = Collector::new(text, facts);
        collector.visit(tree.root_node(), 0);
        collector.finish()
    }
}

/// Definitions of a language without the JavaScript scope machinery: one
/// walk that records functions, methods, classes, types, modules and
/// constants with their containers and qualified names.
struct Definitions<'a> {
    text: &'a str,
    language: Language,
    facts: FileFacts,
    depth: usize,
}
impl<'a> Definitions<'a> {
    fn text(&self, node: Node<'_>) -> &'a str {
        &self.text[node.byte_range()]
    }
    fn push(
        &mut self,
        name: &str,
        qualified: Option<String>,
        kind: DefinitionKind,
        container: Option<usize>,
        span: Node<'_>,
        exported: bool,
    ) -> usize {
        let qualified = qualified.unwrap_or_else(|| {
            match container.and_then(|i| self.facts.definitions.get(i)) {
                Some(owner) => format!("{}.{name}", owner.qualified),
                None => name.to_owned(),
            }
        });
        let id = self.facts.definitions.len();
        self.facts.definitions.push(Definition {
            name: name.to_owned(),
            qualified,
            container,
            start_line: span.start_position().row + 1,
            end_line: end_line(span),
            complete: !span.has_error(),
            kind,
            exports: if exported {
                vec![name.to_owned()]
            } else {
                vec![]
            },
            start_byte: span.start_byte(),
            end_byte: span.end_byte(),
            namespace: Namespace::Both,
        });
        id
    }
    fn children(&mut self, node: Node<'_>, container: Option<usize>) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.visit(child, container);
        }
    }
    fn visit(&mut self, node: Node<'_>, container: Option<usize>) {
        if self.depth >= 256 || self.facts.definitions.len() > MAX_FACTS {
            return;
        }
        self.depth += 1;
        match self.language {
            Language::Python => self.python(node, container),
            Language::Go => self.go(node, container),
            Language::Rust => self.rust(node, container),
            Language::Ruby => self.ruby(node, container),
            Language::Java => self.java(node, container),
            Language::Kotlin => self.kotlin(node, container),
            _ => {}
        }
        self.depth -= 1;
    }
    fn name_of(&self, node: Node<'_>) -> Option<&'a str> {
        node.child_by_field_name("name").map(|name| self.text(name))
    }
    fn python(&mut self, node: Node<'_>, container: Option<usize>) {
        match node.kind() {
            "function_definition" | "class_definition" => {
                let Some(name) = self.name_of(node) else {
                    return;
                };
                // Decorators belong to the definition.
                let span = node
                    .parent()
                    .filter(|p| p.kind() == "decorated_definition")
                    .unwrap_or(node);
                let is_class = node.kind() == "class_definition";
                let kind = if is_class {
                    DefinitionKind::Class
                } else {
                    callable(container)
                };
                let id = self.push(name, None, kind, container, span, !name.starts_with('_'));
                if let Some(body) = node.child_by_field_name("body") {
                    // Methods belong to their class; a nested function to no one.
                    self.children(body, is_class.then_some(id));
                }
            }
            _ => self.children(node, container),
        }
    }
    fn go(&mut self, node: Node<'_>, container: Option<usize>) {
        let exported = |name: &str| name.starts_with(|c: char| c.is_uppercase());
        match node.kind() {
            "function_declaration" => {
                if let Some(name) = self.name_of(node) {
                    self.push(
                        name,
                        None,
                        DefinitionKind::Function,
                        None,
                        node,
                        exported(name),
                    );
                }
            }
            "method_declaration" => {
                let Some(name) = self.name_of(node) else {
                    return;
                };
                // The receiver type qualifies the method: `Context.Next`.
                let receiver = node
                    .child_by_field_name("receiver")
                    .and_then(|list| list.named_child(0))
                    .and_then(|parameter| parameter.child_by_field_name("type"))
                    .map(|ty| {
                        self.text(innermost_type(ty))
                            .trim_start_matches('*')
                            .to_owned()
                    });
                let qualified = receiver.map(|receiver| format!("{receiver}.{name}"));
                self.push(
                    name,
                    qualified,
                    DefinitionKind::Method,
                    None,
                    node,
                    exported(name),
                );
            }
            "type_declaration" => {
                let specs: Vec<Node<'_>> = {
                    let mut cursor = node.walk();
                    node.named_children(&mut cursor)
                        .filter(|c| matches!(c.kind(), "type_spec" | "type_alias"))
                        .collect()
                };
                for spec in &specs {
                    let Some(name) = self.name_of(*spec) else {
                        continue;
                    };
                    let kind = match spec.child_by_field_name("type").map(|t| t.kind()) {
                        Some("struct_type") => DefinitionKind::Class,
                        _ => DefinitionKind::Type,
                    };
                    let span = if specs.len() == 1 { node } else { *spec };
                    self.push(name, None, kind, None, span, exported(name));
                }
            }
            // `const a, b = 1, 2`, `const ( … )` and `var ( … )` (whose specs
            // sit in a `var_spec_list`): every name is a definition, spanning
            // its own spec when the declaration groups several.
            "const_declaration" | "var_declaration" => {
                let mut cursor = node.walk();
                let mut specs = Vec::new();
                for child in node.named_children(&mut cursor) {
                    if child.kind() == "var_spec_list" {
                        let mut inner = child.walk();
                        specs.extend(
                            child
                                .named_children(&mut inner)
                                .filter(|c| c.kind() == "var_spec"),
                        );
                    } else if matches!(child.kind(), "const_spec" | "var_spec") {
                        specs.push(child);
                    }
                }
                let grouped = specs.len() > 1;
                for spec in specs {
                    let span = if grouped { spec } else { node };
                    let mut names = spec.walk();
                    let names: Vec<&'a str> = spec
                        .children_by_field_name("name", &mut names)
                        .filter(|n| n.kind() == "identifier")
                        .map(|n| self.text(n))
                        .collect();
                    for name in names {
                        self.push(
                            name,
                            None,
                            DefinitionKind::Constant,
                            None,
                            span,
                            exported(name),
                        );
                    }
                }
            }
            "source_file" => self.children(node, container),
            _ => {}
        }
    }
    fn rust(&mut self, node: Node<'_>, container: Option<usize>) {
        let public = |node: Node<'_>| {
            let mut cursor = node.walk();
            node.children(&mut cursor)
                .any(|c| c.kind() == "visibility_modifier")
        };
        match node.kind() {
            "function_item" | "function_signature_item" => {
                if let Some(name) = self.name_of(node) {
                    let kind = callable(container);
                    self.push(name, None, kind, container, node, public(node));
                }
            }
            "struct_item" | "enum_item" | "union_item" | "type_item" => {
                if let Some(name) = self.name_of(node) {
                    self.push(name, None, DefinitionKind::Type, None, node, public(node));
                }
            }
            "trait_item" => {
                if let Some(name) = self.name_of(node) {
                    let id = self.push(name, None, DefinitionKind::Type, None, node, public(node));
                    if let Some(body) = node.child_by_field_name("body") {
                        self.children(body, Some(id));
                    }
                }
            }
            "impl_item" => {
                // `impl<'a> Searcher<'a>` and `impl Matcher for Searcher` both
                // define members of `Searcher`.
                let name = node
                    .child_by_field_name("type")
                    .map(|ty| self.text(innermost_type(ty)).to_owned());
                if let Some(name) = name {
                    let id = self.push(&name, None, DefinitionKind::Class, None, node, true);
                    if let Some(body) = node.child_by_field_name("body") {
                        self.children(body, Some(id));
                    }
                }
            }
            "mod_item" => {
                if let Some(name) = self.name_of(node) {
                    self.push(name, None, DefinitionKind::Module, None, node, public(node));
                    if let Some(body) = node.child_by_field_name("body") {
                        self.children(body, None);
                    }
                }
            }
            "const_item" | "static_item" => {
                if let Some(name) = self.name_of(node) {
                    self.push(
                        name,
                        None,
                        DefinitionKind::Constant,
                        None,
                        node,
                        public(node),
                    );
                }
            }
            "macro_definition" => {
                if let Some(name) = self.name_of(node) {
                    self.push(name, None, DefinitionKind::Function, None, node, true);
                }
            }
            "source_file" => self.children(node, container),
            _ => {}
        }
    }
    fn ruby(&mut self, node: Node<'_>, container: Option<usize>) {
        match node.kind() {
            "class" | "module" => {
                let Some(name) = node.child_by_field_name("name") else {
                    return;
                };
                // `class Foo::Bar` defines `Bar` inside `Foo`.
                let full = self.text(name).replace("::", ".");
                let leaf = full.rsplit('.').next().unwrap_or(&full).to_owned();
                let qualified = match container.and_then(|i| self.facts.definitions.get(i)) {
                    Some(owner) => format!("{}.{full}", owner.qualified),
                    None => full,
                };
                let kind = if node.kind() == "class" {
                    DefinitionKind::Class
                } else {
                    DefinitionKind::Module
                };
                let id = self.push(&leaf, Some(qualified), kind, container, node, true);
                if let Some(body) = node.child_by_field_name("body") {
                    self.children(body, Some(id));
                }
            }
            "method" | "singleton_method" => {
                if let Some(name) = self.name_of(node) {
                    let kind = callable(container);
                    self.push(name, None, kind, container, node, true);
                }
            }
            _ => self.children(node, container),
        }
    }
    fn kotlin(&mut self, node: Node<'_>, container: Option<usize>) {
        // Keywords and modifiers are unnamed children; annotations live in
        // `modifiers`, which the declaration's span already covers.
        let words = |node: Node<'_>| -> Vec<&'a str> {
            let mut cursor = node.walk();
            let mut words: Vec<&'a str> = node
                .children(&mut cursor)
                .filter(|c| !c.is_named())
                .map(|c| self.text(c))
                .collect();
            let mut cursor = node.walk();
            if let Some(m) = node.children(&mut cursor).find(|c| c.kind() == "modifiers") {
                let mut cursor = m.walk();
                words.extend(m.children(&mut cursor).map(|c| self.text(c)));
            }
            words
        };
        // Kotlin is public unless it says otherwise.
        let exported = |words: &[&str]| {
            !words
                .iter()
                .any(|w| matches!(*w, "private" | "internal" | "protected"))
        };
        let first_identifier = |node: Node<'_>| -> Option<&'a str> {
            let mut cursor = node.walk();
            node.children(&mut cursor)
                .find(|c| c.kind() == "identifier")
                .map(|c| self.text(c))
        };
        match node.kind() {
            "class_declaration" | "object_declaration" => {
                let Some(name) = self.name_of(node) else {
                    return;
                };
                let words = words(node);
                let kind = if words.contains(&"interface") {
                    DefinitionKind::Type
                } else {
                    DefinitionKind::Class
                };
                let id = self.push(name, None, kind, container, node, exported(&words));
                let mut cursor = node.walk();
                let bodies: Vec<Node<'_>> = node
                    .children(&mut cursor)
                    .filter(|c| matches!(c.kind(), "class_body" | "enum_class_body"))
                    .collect();
                for body in bodies {
                    self.children(body, Some(id));
                }
            }
            // `companion object` members are addressed through the class.
            "companion_object" => {
                let mut cursor = node.walk();
                let bodies: Vec<Node<'_>> = node
                    .children(&mut cursor)
                    .filter(|c| c.kind() == "class_body")
                    .collect();
                for body in bodies {
                    self.children(body, container);
                }
            }
            "function_declaration" => {
                if let Some(name) = self.name_of(node) {
                    let kind = callable(container);
                    let exported = exported(&words(node));
                    self.push(name, None, kind, container, node, exported);
                }
            }
            "secondary_constructor" => {
                if let Some(owner) = container.and_then(|i| self.facts.definitions.get(i)) {
                    let name = owner.name.clone();
                    let exported = exported(&words(node));
                    self.push(
                        &name,
                        None,
                        DefinitionKind::Method,
                        container,
                        node,
                        exported,
                    );
                }
            }
            // Properties are the named values agents ask for
            // (`JavalinConfig.routes`, `const val DEFAULT_PORT`, the `var`
            // settings of a config class); locals are never reached.
            "property_declaration" => {
                let words = words(node);
                if !words.contains(&"val") && !words.contains(&"var") {
                    return;
                }
                let mut cursor = node.walk();
                let names: Vec<&'a str> = node
                    .children(&mut cursor)
                    .filter(|c| c.kind() == "variable_declaration")
                    .filter_map(first_identifier)
                    .collect();
                for name in names {
                    self.push(
                        name,
                        None,
                        DefinitionKind::Constant,
                        container,
                        node,
                        exported(&words),
                    );
                }
            }
            "enum_entry" => {
                if let Some(name) = first_identifier(node) {
                    self.push(name, None, DefinitionKind::Constant, container, node, true);
                }
            }
            "type_alias" => {
                if let Some(name) = node.child_by_field_name("type").map(|n| self.text(n)) {
                    let exported = exported(&words(node));
                    self.push(name, None, DefinitionKind::Type, container, node, exported);
                }
            }
            // Function bodies are not visited; statement and member wrappers
            // pass through.
            "function_body" | "block" => {}
            _ => self.children(node, container),
        }
    }
    fn java(&mut self, node: Node<'_>, container: Option<usize>) {
        // Annotations sit inside the declaration's `modifiers` child, so a
        // declaration's own span already covers them.
        let modifiers = |node: Node<'_>| -> Vec<&'a str> {
            let mut cursor = node.walk();
            node.children(&mut cursor)
                .find(|c| c.kind() == "modifiers")
                .map(|m| {
                    let mut cursor = m.walk();
                    m.children(&mut cursor)
                        .filter(|c| !c.is_named())
                        .map(|c| self.text(c))
                        .collect()
                })
                .unwrap_or_default()
        };
        // Interface members are public without saying so.
        let in_interface = |node: Node<'_>| {
            node.parent()
                .is_some_and(|p| matches!(p.kind(), "interface_body" | "annotation_type_body"))
        };
        match node.kind() {
            "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration"
            | "annotation_type_declaration" => {
                let Some(name) = self.name_of(node) else {
                    return;
                };
                let kind = if node.kind() == "interface_declaration" {
                    DefinitionKind::Type
                } else {
                    DefinitionKind::Class
                };
                let exported = modifiers(node).contains(&"public") || in_interface(node);
                let id = self.push(name, None, kind, container, node, exported);
                if let Some(body) = node.child_by_field_name("body") {
                    self.children(body, Some(id));
                }
            }
            "method_declaration"
            | "constructor_declaration"
            | "compact_constructor_declaration" => {
                if let Some(name) = self.name_of(node) {
                    let exported = modifiers(node).contains(&"public") || in_interface(node);
                    let kind = callable(container);
                    self.push(name, None, kind, container, node, exported);
                }
            }
            // `static final` fields and interface constants are the named
            // values agents ask for; instance fields are not definitions.
            "field_declaration" | "constant_declaration" => {
                let mods = modifiers(node);
                let constant = node.kind() == "constant_declaration"
                    || (mods.contains(&"static") && mods.contains(&"final"));
                if !constant {
                    return;
                }
                let exported = mods.contains(&"public") || in_interface(node);
                let mut cursor = node.walk();
                let declarators: Vec<Node<'_>> = node
                    .children_by_field_name("declarator", &mut cursor)
                    .collect();
                for declarator in declarators {
                    if let Some(name) = self.name_of(declarator) {
                        self.push(
                            name,
                            None,
                            DefinitionKind::Constant,
                            container,
                            node,
                            exported,
                        );
                    }
                }
            }
            "enum_constant" => {
                if let Some(name) = self.name_of(node) {
                    self.push(name, None, DefinitionKind::Constant, container, node, true);
                }
            }
            // Method bodies are not visited, so local and anonymous classes
            // stay out of the index; wrappers such as `enum_body_declarations`
            // pass through.
            _ => self.children(node, container),
        }
    }
}

#[derive(Clone)]
struct Scope {
    parent: Option<usize>,
    function: bool,
}
struct Binding {
    name: String,
    scope: usize,
    namespace: Namespace,
    target: BindingTarget,
}
struct Pending {
    name: String,
    scope: usize,
    line: usize,
    namespace: Namespace,
    is_call: bool,
    caller: Option<usize>,
}
struct Collector<'a> {
    text: &'a str,
    facts: FileFacts,
    scopes: Vec<Scope>,
    bindings: Vec<Binding>,
    pending: Vec<Pending>,
    depth: usize,
    overflow: bool,
    current_caller: Option<usize>,
    /// The class or object definition whose body is being visited.
    current_container: Option<usize>,
}
impl<'a> Collector<'a> {
    fn new(text: &'a str, facts: FileFacts) -> Self {
        Self {
            text,
            facts,
            scopes: vec![Scope {
                parent: None,
                function: true,
            }],
            bindings: vec![],
            pending: vec![],
            depth: 0,
            overflow: false,
            current_caller: None,
            current_container: None,
        }
    }
    fn text(&self, node: Node<'_>) -> &'a str {
        &self.text[node.byte_range()]
    }
    fn scope(&mut self, parent: usize, function: bool) -> usize {
        self.scopes.push(Scope {
            parent: Some(parent),
            function,
        });
        self.scopes.len() - 1
    }
    fn bind(&mut self, name: &str, scope: usize, namespace: Namespace, target: BindingTarget) {
        self.bindings.push(Binding {
            name: name.into(),
            scope,
            namespace,
            target,
        });
    }
    fn pattern(&mut self, node: Node<'_>, scope: usize) {
        if self.depth >= 256 {
            self.overflow = true;
            return;
        }
        self.depth += 1;
        self.pattern_inner(node, scope);
        self.depth -= 1;
    }
    fn pattern_inner(&mut self, node: Node<'_>, scope: usize) {
        match node.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => self.bind(
                self.text(node),
                scope,
                Namespace::Value,
                BindingTarget::Opaque,
            ),
            "type_identifier" => self.bind(
                self.text(node),
                scope,
                Namespace::Type,
                BindingTarget::Opaque,
            ),
            "type_annotation" => {}
            "pair_pattern" => {
                if let Some(value) = node.child_by_field_name("value") {
                    self.pattern(value, scope);
                }
            }
            "assignment_pattern" | "object_assignment_pattern" => {
                if let Some(left) = node.child_by_field_name("left") {
                    self.pattern(left, scope);
                }
            }
            "required_parameter" | "optional_parameter" => {
                if let Some(pattern) = node
                    .child_by_field_name("pattern")
                    .or_else(|| node.child_by_field_name("name"))
                {
                    self.pattern(pattern, scope);
                }
            }
            _ => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.pattern(child, scope);
                }
            }
        }
    }
    fn parameter_types(&mut self, node: Node<'_>, scope: usize) {
        if self.depth >= 256 {
            self.overflow = true;
            return;
        }
        if node.kind() == "type_annotation" {
            self.visit(node, scope);
            return;
        }
        self.depth += 1;
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.parameter_types(child, scope);
        }
        self.depth -= 1;
    }
    fn definition(
        &mut self,
        name: Node<'_>,
        node: Node<'_>,
        kind: DefinitionKind,
        scope: usize,
        namespace: Namespace,
    ) -> usize {
        self.definition_named(self.text(name), node, kind, scope, namespace, true)
    }
    /// Record a definition. `bind` makes the name a scope binding, which is
    /// right for declarations and wrong for members (a method is a property of
    /// its class, not a name in scope).
    fn definition_named(
        &mut self,
        name: &str,
        node: Node<'_>,
        kind: DefinitionKind,
        scope: usize,
        namespace: Namespace,
        bind: bool,
    ) -> usize {
        let mut span = node;
        if let Some(parent) = node.parent()
            && matches!(
                parent.kind(),
                "lexical_declaration" | "variable_declaration"
            )
        {
            span = parent;
        }
        let mut exports = vec![];
        if let Some(parent) = span.parent().filter(|p| p.kind() == "export_statement") {
            let prefix = &self.text[parent.start_byte()..span.start_byte()];
            exports.push(if prefix.split_whitespace().any(|w| w == "default") {
                "default".into()
            } else {
                name.into()
            });
            span = parent;
        }
        // The bundled TS grammar accepts a bare `export` followed by a newline
        // as an identifier expression plus a declaration, without an ERROR node.
        // This keyword cannot be an identifier expression in JS/TS. Recognize
        // only that exact adjacent syntax; a semicolon or any other token stops
        // the correction. Original byte/line locations remain authoritative.
        let export_prefix = span.prev_named_sibling().filter(|previous| {
            exports.is_empty()
                && span
                    .parent()
                    .is_some_and(|parent| parent.kind() == "program")
                && previous.kind() == "expression_statement"
                && self.text(*previous) == "export"
                && self.text[previous.end_byte()..span.start_byte()]
                    .chars()
                    .all(char::is_whitespace)
        });
        if export_prefix.is_some() {
            exports.push(name.into());
        }
        let start = export_prefix.unwrap_or(span);
        let id = self.facts.definitions.len();
        let container = self.current_container;
        let qualified = match container.and_then(|i| self.facts.definitions.get(i)) {
            Some(owner) => format!("{}.{name}", owner.qualified),
            None => name.into(),
        };
        self.facts.definitions.push(Definition {
            name: name.into(),
            qualified,
            container,
            start_line: start.start_position().row + 1,
            end_line: end_line(span),
            complete: !span.has_error(),
            kind,
            exports,
            start_byte: start.start_byte(),
            end_byte: span.end_byte(),
            namespace,
        });
        if bind {
            self.bind(name, scope, namespace, BindingTarget::Definition(id));
        }
        id
    }
    /// The name of a class member or object property, when it is a plain name.
    fn member_name(&self, node: Node<'_>) -> Option<&'a str> {
        let name = node
            .child_by_field_name("name")
            .or_else(|| node.child_by_field_name("key"))?;
        match name.kind() {
            "property_identifier" | "private_property_identifier" | "identifier" => {
                Some(self.text(name))
            }
            // A plain quoted key: the text between the quotes, borrowed.
            "string" => {
                let text = self.text(name);
                string_value(text).map(|_| &text[1..text.len() - 1])
            }
            _ => None,
        }
    }
    /// Visit a class body or object literal with `owner` as the container of
    /// the members defined directly inside it.
    fn visit_members(&mut self, node: Node<'_>, scope: usize, owner: Option<usize>) {
        let previous = self.current_container;
        self.current_container = owner;
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.visit(child, scope);
        }
        self.current_container = previous;
    }
    fn visit(&mut self, node: Node<'_>, scope: usize) {
        if self.depth >= 256 {
            self.overflow = true;
            return;
        }
        self.depth += 1;
        self.visit_inner(node, scope);
        self.depth -= 1;
    }
    fn visit_inner(&mut self, node: Node<'_>, scope: usize) {
        if self.facts.definitions.len() > MAX_FACTS
            || self.pending.len() > MAX_FACTS
            || self.bindings.len() > MAX_FACTS
        {
            return;
        }
        match node.kind() {
            "comment" | "string" | "regex" | "import_attribute" => return,
            "import_statement" => {
                self.imports(node, scope);
                return;
            }
            "function_declaration"
            | "generator_function_declaration"
            | "function_expression"
            | "generator_function"
            | "arrow_function"
            | "method_definition" => {
                let parent = node.parent();
                let is_value_of = |kind: &str| {
                    parent.is_some_and(|parent| {
                        parent.kind() == kind && parent.child_by_field_name("value") == Some(node)
                    })
                };
                let owner = if matches!(
                    node.kind(),
                    "function_declaration" | "generator_function_declaration"
                ) {
                    match node.child_by_field_name("name") {
                        Some(name) => Some(self.definition(
                            name,
                            node,
                            DefinitionKind::Function,
                            scope,
                            Namespace::Value,
                        )),
                        // `export default function () {}` has no name of its own.
                        None if parent.is_some_and(|p| p.kind() == "export_statement") => {
                            Some(self.definition_named(
                                "default",
                                node,
                                DefinitionKind::Function,
                                scope,
                                Namespace::Value,
                                false,
                            ))
                        }
                        None => None,
                    }
                } else if matches!(node.kind(), "function_expression" | "arrow_function")
                    && parent.is_some_and(|p| {
                        p.kind() == "export_statement"
                            && p.child_by_field_name("value") == Some(node)
                    })
                {
                    // `export default function () {}` / `export default () => {}`.
                    Some(self.definition_named(
                        "default",
                        node,
                        DefinitionKind::Function,
                        scope,
                        Namespace::Value,
                        false,
                    ))
                } else if node.kind() == "method_definition"
                    && parent.is_some_and(|p| matches!(p.kind(), "class_body" | "object"))
                {
                    // Members are properties of their container, not names in scope.
                    let kind = if parent.is_some_and(|p| p.kind() == "class_body") {
                        DefinitionKind::Method
                    } else {
                        DefinitionKind::Function
                    };
                    self.member_name(node).map(|name| {
                        self.definition_named(name, node, kind, scope, Namespace::Value, false)
                    })
                } else if is_value_of("variable_declarator") {
                    self.facts
                        .definitions
                        .last()
                        .filter(|d| {
                            d.kind == DefinitionKind::Function
                                && d.start_byte <= node.start_byte()
                                && d.end_byte >= node.end_byte()
                        })
                        .map(|_| self.facts.definitions.len() - 1)
                } else if is_value_of("pair") {
                    // `{ list: () => {} }` inside an object literal.
                    let pair = parent.unwrap();
                    self.member_name(pair).map(|name| {
                        self.definition_named(
                            name,
                            pair,
                            DefinitionKind::Function,
                            scope,
                            Namespace::Value,
                            false,
                        )
                    })
                } else if is_value_of("public_field_definition") || is_value_of("field_definition")
                {
                    // `handle = () => {}` as a class property.
                    let field = parent.unwrap();
                    self.member_name(field).map(|name| {
                        self.definition_named(
                            name,
                            field,
                            DefinitionKind::Method,
                            scope,
                            Namespace::Value,
                            false,
                        )
                    })
                } else {
                    None
                };
                let previous_caller = self.current_caller;
                self.current_caller = owner;
                // Names defined inside a body belong to the function, not to the
                // class or object around it.
                let previous_container = self.current_container.take();
                let inner = self.scope(scope, true);
                if !matches!(
                    node.kind(),
                    "function_declaration" | "generator_function_declaration" | "arrow_function"
                ) && let Some(name) = node
                    .child_by_field_name("name")
                    .filter(|n| n.kind() == "identifier")
                {
                    self.bind(
                        self.text(name),
                        inner,
                        Namespace::Value,
                        BindingTarget::Opaque,
                    );
                }
                for field in ["parameters", "parameter", "type_parameters"] {
                    if let Some(parameters) = node.child_by_field_name(field) {
                        self.pattern(parameters, inner);
                    }
                }
                if let Some(parameters) = node.child_by_field_name("parameters") {
                    self.parameter_types(parameters, inner);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit(body, inner);
                }
                if let Some(return_type) = node.child_by_field_name("return_type") {
                    self.visit(return_type, inner);
                }
                self.current_caller = previous_caller;
                self.current_container = previous_container;
                return;
            }
            "statement_block" | "class_body" | "catch_clause" | "for_statement"
            | "for_in_statement" => {
                let inner = self.scope(scope, false);
                if node.kind() == "catch_clause"
                    && let Some(parameter) = node.child_by_field_name("parameter")
                {
                    self.pattern(parameter, inner);
                }
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.visit(child, inner);
                }
                return;
            }
            "variable_declarator" => {
                let Some(name) = node.child_by_field_name("name") else {
                    return;
                };
                let parent = node.parent();
                let is_const =
                    parent.is_some_and(|p| self.text(p).trim_start().starts_with("const "));
                let mut binding_scope = scope;
                if parent.is_some_and(|p| p.kind() == "variable_declaration") {
                    while !self.scopes[binding_scope].function {
                        binding_scope = self.scopes[binding_scope].parent.unwrap_or(0);
                    }
                }
                let mut owner = None;
                if name.kind() == "identifier" && is_const {
                    let kind = if node.child_by_field_name("value").is_some_and(|n| {
                        matches!(
                            n.kind(),
                            "arrow_function" | "function_expression" | "generator_function"
                        )
                    }) {
                        DefinitionKind::Function
                    } else {
                        DefinitionKind::Constant
                    };
                    owner =
                        Some(self.definition(name, node, kind, binding_scope, Namespace::Value));
                } else {
                    self.pattern(name, binding_scope);
                }
                if let Some(value) = node.child_by_field_name("value") {
                    if value.kind() == "object" && owner.is_some() {
                        // `const routes = { list() {} }`: members qualify as `routes.list`.
                        self.visit_members(value, scope, owner);
                    } else {
                        self.visit(value, scope);
                    }
                }
                if let Some(annotation) = node.child_by_field_name("type") {
                    self.visit(annotation, scope);
                }
                return;
            }
            "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration"
            | "type_alias_declaration"
            | "enum_declaration" => {
                let kind = if matches!(
                    node.kind(),
                    "class_declaration" | "abstract_class_declaration"
                ) {
                    DefinitionKind::Class
                } else {
                    DefinitionKind::Type
                };
                let namespace = if matches!(
                    node.kind(),
                    "interface_declaration" | "type_alias_declaration"
                ) {
                    Namespace::Type
                } else {
                    Namespace::Both
                };
                let owner = node
                    .child_by_field_name("name")
                    .map(|name| self.definition(name, node, kind, scope, namespace));
                let inner = self.scope(scope, false);
                if let Some(parameters) = node.child_by_field_name("type_parameters") {
                    self.pattern(parameters, inner);
                }
                let previous_container = self.current_container;
                self.current_container = owner.filter(|_| kind == DefinitionKind::Class);
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if Some(child) != node.child_by_field_name("name")
                        && Some(child) != node.child_by_field_name("type_parameters")
                    {
                        self.visit(child, inner);
                    }
                }
                self.current_container = previous_container;
                return;
            }
            "identifier" | "type_identifier" | "shorthand_property_identifier" => {
                if reference_identifier(node) {
                    let namespace = if node.kind() == "type_identifier" {
                        Namespace::Type
                    } else {
                        Namespace::Value
                    };
                    let is_call = node.parent().is_some_and(|p| {
                        p.kind() == "call_expression"
                            && p.child_by_field_name("function") == Some(node)
                    });
                    self.pending.push(Pending {
                        name: self.text(node).into(),
                        scope,
                        line: node.start_position().row + 1,
                        namespace,
                        is_call,
                        caller: self.current_caller,
                    });
                }
                return;
            }
            // Namespace declarations and ambient declarations require additional
            // merge rules; never let their internal names become global bindings.
            "internal_module" | "module" | "ambient_declaration" => return,
            _ => {}
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.visit(child, scope);
        }
    }
    fn imports(&mut self, node: Node<'_>, scope: usize) {
        let Some(source) = node.child_by_field_name("source") else {
            return;
        };
        let Some(specifier) = string_value(self.text(source)) else {
            return;
        };
        let type_only = self.text(node).trim_start().starts_with("import type ");
        let mut cursor = node.walk();
        for clause in node
            .named_children(&mut cursor)
            .filter(|n| n.kind() == "import_clause")
        {
            let mut children = clause.walk();
            for child in clause.named_children(&mut children) {
                match child.kind() {
                    "identifier" => {
                        self.add_import(self.text(child), "default", &specifier, type_only, scope)
                    }
                    "namespace_import" => {
                        let mut nested = child.walk();
                        for name in child
                            .named_children(&mut nested)
                            .filter(|n| n.kind() == "identifier")
                        {
                            self.bind(
                                self.text(name),
                                scope,
                                Namespace::Both,
                                BindingTarget::Opaque,
                            );
                        }
                    }
                    "named_imports" => {
                        let mut nested = child.walk();
                        for item in child
                            .named_children(&mut nested)
                            .filter(|n| n.kind() == "import_specifier")
                        {
                            let Some(name) = item
                                .child_by_field_name("name")
                                .filter(|n| n.kind() == "identifier")
                            else {
                                continue;
                            };
                            let alias = item.child_by_field_name("alias").unwrap_or(name);
                            let only =
                                type_only || self.text(item).trim_start().starts_with("type ");
                            self.add_import(
                                self.text(alias),
                                self.text(name),
                                &specifier,
                                only,
                                scope,
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    fn add_import(
        &mut self,
        local: &str,
        imported: &str,
        specifier: &str,
        type_only: bool,
        scope: usize,
    ) {
        let index = self.facts.imports.len();
        self.facts.imports.push(Import {
            local: local.into(),
            imported: imported.into(),
            specifier: specifier.into(),
            type_only,
        });
        self.bind(
            local,
            scope,
            if type_only {
                Namespace::Type
            } else {
                Namespace::Both
            },
            BindingTarget::Import(index),
        );
    }
    fn finish(mut self) -> FileFacts {
        if self.overflow
            || self.facts.definitions.len() > MAX_FACTS
            || self.pending.len() > MAX_FACTS
            || self.bindings.len() > MAX_FACTS
        {
            self.facts.definitions.clear();
            self.facts.imports.clear();
            return self.facts;
        }
        if self.facts.partial {
            // Scopes in a tree with errors are not trustworthy; keep only the
            // definitions, whose own spans say whether they parsed.
            self.facts.imports.clear();
            self.facts.valid = true;
            return self.facts;
        }
        let mut bindings: HashMap<(usize, &str), Vec<&Binding>> = HashMap::new();
        for binding in &self.bindings {
            bindings
                .entry((binding.scope, binding.name.as_str()))
                .or_default()
                .push(binding);
        }
        for pending in &self.pending {
            let mut scope = Some(pending.scope);
            let mut target = None;
            while let Some(id) = scope {
                if let Some(candidates) = bindings.get(&(id, pending.name.as_str())) {
                    let mut matching = candidates
                        .iter()
                        .filter(|b| b.namespace.accepts(pending.namespace));
                    if let Some(first) = matching.next() {
                        if matching.next().is_none() {
                            target = Some(first.target.clone());
                        }
                        break;
                    }
                }
                scope = self.scopes[id].parent;
            }
            let Some(target) = target.filter(|t| !matches!(t, BindingTarget::Opaque)) else {
                continue;
            };
            self.facts.references.push(Reference {
                name: pending.name.clone(),
                line: pending.line,
                is_call: pending.is_call,
                namespace: pending.namespace,
                target,
                caller: pending.caller,
            });
        }
        self.facts.valid = true;
        self.facts
    }
}

fn end_line(node: Node<'_>) -> usize {
    node.end_position().row + usize::from(node.end_position().column > 0)
}
fn string_value(text: &str) -> Option<String> {
    let quote = text.as_bytes().first()?;
    if !matches!(quote, b'\'' | b'"') || text.as_bytes().last() != Some(quote) || text.len() < 2 {
        return None;
    }
    let value = &text[1..text.len() - 1];
    (!value.contains(['\\', '\n', '\r', '\0'])).then(|| value.to_owned())
}
fn reference_identifier(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    match parent.kind() {
        "import_specifier"
        | "import_clause"
        | "namespace_import"
        | "export_specifier"
        | "labeled_statement"
        | "break_statement"
        | "continue_statement"
        | "jsx_opening_element"
        | "jsx_closing_element"
        | "jsx_self_closing_element" => false,
        "pair" | "pair_pattern" => parent.child_by_field_name("key") != Some(node),
        "member_expression" => parent.child_by_field_name("property") != Some(node),
        "nested_type_identifier" => false,
        "property_signature" | "method_signature" | "public_field_definition" => {
            parent.child_by_field_name("name") != Some(node)
        }
        _ => true,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Relation {
    Definition,
    Caller,
}
#[derive(Clone, Debug)]
pub struct Related {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub name: String,
    pub kind: DefinitionKind,
    pub relation: Relation,
    pub reference_path: String,
    pub reference_line: usize,
    pub target_path: String,
    pub target_line: usize,
}
#[derive(Clone)]
struct Edge {
    source_file: usize,
    reference: usize,
    target_file: usize,
    definition: usize,
}
/// A definition found by name: the file and its position in that file's facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DefinitionRef {
    pub file: usize,
    pub definition: usize,
}

/// What the index holds, for the coverage line of an answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexCoverage {
    /// Parsed files by extension, in extension order.
    pub extensions: std::collections::BTreeMap<String, usize>,
    /// Files of a supported language that parsed (fully or with errors).
    pub parsed_files: usize,
    /// Parsed files whose tree had errors: definitions only, no relationships.
    pub partial_files: usize,
    pub definitions: usize,
}

/// What is known of a file without unpacking its facts.
#[derive(Clone, Copy, Default)]
struct FileState {
    valid: bool,
    partial: bool,
    definitions_only: bool,
}

/// Values by name, packed: entered into a map while an index is built, then
/// only read. A map of strings and vectors took several times the room.
struct Names<T> {
    /// Every name end to end, in the order they were first entered.
    text: String,
    /// Where each name ends in `text`.
    ends: Vec<u32>,
    /// The names' numbers in the byte order of the names, to find one.
    sorted: Vec<u32>,
    /// Where each name's values start in `values`, and where the last end.
    starts: Vec<u32>,
    values: Vec<T>,
}
/// Names as they are entered: each with its place in the order of entry.
type Entered<T> = HashMap<String, (u32, Vec<T>)>;
impl<T> Names<T> {
    fn new(entered: Entered<T>) -> Self {
        let mut entered: Vec<(String, (u32, Vec<T>))> = entered.into_iter().collect();
        entered.sort_unstable_by_key(|(_, (place, _))| *place);
        let mut names = Self {
            text: String::new(),
            ends: Vec::with_capacity(entered.len()),
            sorted: (0..entered.len() as u32).collect(),
            starts: Vec::with_capacity(entered.len() + 1),
            values: Vec::with_capacity(entered.iter().map(|(_, (_, values))| values.len()).sum()),
        };
        for (name, (_, values)) in entered {
            names.text.push_str(&name);
            names.ends.push(names.text.len() as u32);
            names.starts.push(names.values.len() as u32);
            names.values.extend(values);
        }
        names.starts.push(names.values.len() as u32);
        names.text.shrink_to_fit();
        let mut sorted = std::mem::take(&mut names.sorted);
        sorted.sort_unstable_by_key(|&number| names.name(number as usize));
        names.sorted = sorted;
        names
    }
    fn len(&self) -> usize {
        self.ends.len()
    }
    fn name(&self, number: usize) -> &str {
        let start = number.checked_sub(1).map_or(0, |before| self.ends[before]);
        &self.text[start as usize..self.ends[number] as usize]
    }
    fn number(&self, name: &str) -> Option<usize> {
        self.sorted
            .binary_search_by(|&number| self.name(number as usize).cmp(name))
            .ok()
            .map(|at| self.sorted[at] as usize)
    }
    fn values(&self, number: usize) -> &[T] {
        &self.values[self.starts[number] as usize..self.starts[number + 1] as usize]
    }
    fn get(&self, name: &str) -> &[T] {
        self.number(name).map_or(&[], |number| self.values(number))
    }
}

pub struct NavigationIndex {
    files: Vec<(String, Arc<PackedFacts>)>,
    states: Vec<FileState>,
    paths: HashMap<String, usize>,
    /// For a name, each call that binds to it: (file, reference in the file).
    incoming: Names<(u32, u32)>,
    /// Definitions by leaf name, in path order.
    by_name: Names<DefinitionRef>,
    /// The numbers of the leaf names in the order of their ASCII-lowercased
    /// form, then of entry: for a case-insensitive fallback.
    by_lower: Vec<u32>,
    coverage: IndexCoverage,
}
impl NavigationIndex {
    pub fn new<'a>(files: impl IntoIterator<Item = (&'a str, &'a FileFacts)>) -> Self {
        Self::new_packed(
            files
                .into_iter()
                .map(|(path, facts)| (path, Arc::new(PackedFacts::pack(facts)))),
        )
    }
    pub fn new_shared<'a>(files: impl IntoIterator<Item = (&'a str, Arc<FileFacts>)>) -> Self {
        Self::new_packed(
            files
                .into_iter()
                .map(|(path, facts)| (path, Arc::new(PackedFacts::pack(&facts)))),
        )
    }
    /// From facts kept packed: only their summaries are unpacked here.
    pub fn new_packed<'a>(files: impl IntoIterator<Item = (&'a str, Arc<PackedFacts>)>) -> Self {
        let mut files = files
            .into_iter()
            .map(|(path, facts)| (path.to_owned(), facts))
            .collect::<Vec<_>>();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let paths = files
            .iter()
            .enumerate()
            .map(|(i, (p, _))| (p.clone(), i))
            .collect();
        let mut index = Self {
            incoming: Names::new(HashMap::new()),
            states: vec![FileState::default(); files.len()],
            files,
            paths,
            by_name: Names::new(HashMap::new()),
            by_lower: Vec::new(),
            coverage: IndexCoverage::default(),
        };
        let mut by_name: Entered<DefinitionRef> = HashMap::new();
        let mut incoming: Entered<(u32, u32)> = HashMap::new();
        // Postings only: cross-file resolution happens for the selected evidence,
        // not for every reference whenever a CLI process starts. They are
        // built from each file's summary alone.
        let summaries: Vec<FactsSummary> = index
            .files
            .iter()
            .map(|(_, facts)| facts.summary())
            .collect();
        for (file, summary) in summaries.iter().enumerate() {
            index.note(file, summary, &mut by_name, &mut incoming);
        }
        // Built once and then only read: packed, with no room for growth.
        index.by_name = Names::new(by_name);
        index.incoming = Names::new(incoming);
        let names = &index.by_name;
        let lowered = |number: u32| {
            names
                .name(number as usize)
                .bytes()
                .map(|byte| byte.to_ascii_lowercase())
        };
        let mut by_lower: Vec<u32> = (0..names.len() as u32).collect();
        by_lower.sort_unstable_by(|&a, &b| lowered(a).cmp(lowered(b)).then(a.cmp(&b)));
        index.by_lower = by_lower;
        index
    }
    /// Enter one file into the lookups by name. Files are entered in order.
    fn note(
        &mut self,
        file: usize,
        summary: &FactsSummary,
        by_name: &mut Entered<DefinitionRef>,
        incoming: &mut Entered<(u32, u32)>,
    ) {
        self.states[file] = FileState {
            valid: summary.valid,
            partial: summary.partial,
            definitions_only: summary.definitions_only,
        };
        if !summary.valid {
            return;
        }
        let path = &self.files[file].0;
        if supports(path) {
            self.coverage.parsed_files += 1;
            self.coverage.partial_files += usize::from(summary.partial);
            if let Some(extension) = path.rsplit('.').next() {
                *self
                    .coverage
                    .extensions
                    .entry(extension.to_owned())
                    .or_default() += 1;
            }
        }
        for (definition, name) in summary.definitions.iter().enumerate() {
            self.coverage.definitions += 1;
            let entry = DefinitionRef { file, definition };
            match by_name.get_mut(name) {
                Some((_, refs)) => refs.push(entry),
                None => {
                    let place = by_name.len() as u32;
                    by_name.insert(name.clone(), (place, vec![entry]));
                }
            }
        }
        for (reference, name) in &summary.calls {
            let reference = *reference as usize;
            // Files and references are counted in far fewer than 2^32.
            let entry = (file as u32, reference as u32);
            match incoming.get_mut(name) {
                Some((_, postings)) => postings.push(entry),
                None => {
                    let place = incoming.len() as u32;
                    incoming.insert(name.clone(), (place, vec![entry]));
                }
            }
        }
    }
    /// One file's facts, unpacked if they were not yet.
    fn facts(&self, file: usize) -> &FileFacts {
        self.files[file].1.facts()
    }
    /// Every definition of every parsed file, with its path. This unpacks
    /// the facts of every file.
    pub fn all_definitions(&self) -> impl Iterator<Item = (&str, &Definition)> {
        self.files.iter().flat_map(|(path, facts)| {
            facts
                .facts()
                .definitions
                .iter()
                .map(move |definition| (path.as_str(), definition))
        })
    }
    pub fn definitions(&self, path: &str) -> &[Definition] {
        self.paths
            .get(path)
            .map_or(&[], |file| self.facts(*file).definitions.as_slice())
    }
    /// Fully parsed: relationships in this file are precise. A file with syntax
    /// errors has definitions but keeps the lexical fallback for relationships.
    pub fn is_parsed(&self, path: &str) -> bool {
        supports(path)
            && self.paths.get(path).is_some_and(|file| {
                let facts = self.states[*file];
                facts.valid && !facts.partial && !facts.definitions_only
            })
    }
    /// Complete syntax/definition boundaries, including languages whose
    /// relationships are still lexical. This does not prove call resolution.
    pub fn has_complete_syntax(&self, path: &str) -> bool {
        supports(path)
            && self.paths.get(path).is_some_and(|file| {
                let facts = self.states[*file];
                facts.valid && !facts.partial
            })
    }
    pub fn coverage(&self) -> &IndexCoverage {
        &self.coverage
    }
    pub fn path(&self, reference: DefinitionRef) -> &str {
        &self.files[reference.file].0
    }
    pub fn get(&self, reference: DefinitionRef) -> &Definition {
        // A reference comes from this index, so its definition is there
        // unless the file's saved facts could not be unpacked.
        static MISSING: OnceLock<Definition> = OnceLock::new();
        self.facts(reference.file)
            .definitions
            .get(reference.definition)
            .unwrap_or_else(|| {
                MISSING.get_or_init(|| Definition {
                    name: String::new(),
                    qualified: String::new(),
                    container: None,
                    start_line: 0,
                    end_line: 0,
                    complete: false,
                    kind: DefinitionKind::Function,
                    exports: Vec::new(),
                    start_byte: 0,
                    end_byte: 0,
                    namespace: Namespace::Value,
                })
            })
    }
    /// Every definition with this exact leaf name, in path order.
    pub fn lookup(&self, name: &str) -> &[DefinitionRef] {
        self.by_name.get(name)
    }
    /// Definitions whose qualified name is `qualified` or ends with `.qualified`:
    /// `Server.handle` finds `NextNodeServer.handle`, never `handle` alone.
    pub fn lookup_qualified(&self, qualified: &str) -> Vec<DefinitionRef> {
        let (_, leaf) = qualified.rsplit_once('.').unwrap_or(("", qualified));
        if leaf == qualified {
            return self.lookup(leaf).to_vec();
        }
        self.lookup(leaf)
            .iter()
            .copied()
            .filter(|reference| {
                let full = &self.get(*reference).qualified;
                full == qualified
                    || full
                        .strip_suffix(qualified)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            })
            .collect()
    }
    /// Definitions whose leaf name matches ignoring ASCII case, when no exact
    /// match exists. Names that differ only by case are all returned.
    pub fn lookup_insensitive(&self, name: &str) -> Vec<DefinitionRef> {
        let lower = name.to_ascii_lowercase();
        let lowered = |number: u32| {
            self.by_name
                .name(number as usize)
                .bytes()
                .map(|byte| byte.to_ascii_lowercase())
        };
        // Every name that lowers to `lower`, in the order they were entered.
        let from = self
            .by_lower
            .partition_point(|&number| lowered(number).cmp(lower.bytes()).is_lt());
        let alike = self.by_lower[from..]
            .iter()
            .copied()
            .take_while(|&number| lowered(number).eq(lower.bytes()));
        // The name that is all lower case already comes first.
        let exact = self.by_name.number(&lower);
        exact
            .into_iter()
            .chain(
                alike
                    .map(|number| number as usize)
                    .filter(|number| Some(*number) != exact),
            )
            .flat_map(|number| self.by_name.values(number).iter().copied())
            .collect()
    }
    pub fn definition(&self, path: &str, line: usize) -> Option<&Definition> {
        let file = *self.paths.get(path)?;
        self.facts(file)
            .definitions
            .iter()
            .filter(|d| d.start_line <= line && line <= d.end_line)
            .min_by_key(|d| d.end_line - d.start_line)
    }
    fn resolve(&self, file: usize, reference: &Reference) -> Option<(usize, usize)> {
        match reference.target {
            BindingTarget::Definition(definition) => self
                .facts(file)
                .definitions
                .get(definition)
                .map(|_| (file, definition)),
            BindingTarget::Import(import) => {
                let import = self.facts(file).imports.get(import)?;
                if import.type_only && reference.namespace == Namespace::Value {
                    return None;
                }
                let target = self.module(file, &import.specifier)?;
                if !self.facts(target).valid {
                    return None;
                }
                let mut definitions =
                    self.facts(target)
                        .definitions
                        .iter()
                        .enumerate()
                        .filter(|(_, d)| {
                            d.exports.contains(&import.imported)
                                && d.namespace.accepts(reference.namespace)
                        });
                let (definition, _) = definitions.next()?;
                definitions.next().is_none().then_some((target, definition))
            }
            BindingTarget::Opaque => None,
        }
    }
    fn module(&self, file: usize, specifier: &str) -> Option<usize> {
        let directory = parent(&self.files[file].0);
        let bases = if specifier.starts_with("./") || specifier.starts_with("../") {
            vec![normalize(directory, specifier)?]
        } else {
            let (config_path, config) = self.nearest_config(directory)?;
            // An unknown inherited baseUrl changes every paths target. Only an
            // explicit own baseUrl makes own mappings independent of extends.
            if config.extends && config.base_url.is_none() {
                return None;
            }
            let root = normalize(
                parent(config_path),
                config.base_url.as_deref().unwrap_or("."),
            )?;
            let mut matched = config
                .paths
                .iter()
                .filter_map(|(pattern, targets)| {
                    pattern_match(pattern, specifier).map(|capture| (pattern, targets, capture))
                })
                .collect::<Vec<_>>();
            matched.sort_by_key(|(pattern, _, _)| {
                std::cmp::Reverse((
                    usize::from(!pattern.contains('*')),
                    pattern.split('*').next().unwrap_or("").len(),
                ))
            });
            if let Some((pattern, targets, capture)) = matched.first() {
                if matched.get(1).is_some_and(|(other, _, _)| {
                    other.contains('*') == pattern.contains('*')
                        && other.split('*').next().unwrap_or("").len()
                            == pattern.split('*').next().unwrap_or("").len()
                        && other != pattern
                }) {
                    return None;
                }
                targets
                    .iter()
                    .map(|target| {
                        if target.matches('*').count() > 1 {
                            None
                        } else {
                            normalize(&root, &target.replace('*', capture))
                        }
                    })
                    .collect::<Option<Vec<_>>>()?
            } else if config.base_url.is_some() {
                vec![normalize(&root, specifier)?]
            } else {
                return None;
            }
        };
        let candidates = bases
            .into_iter()
            .flat_map(|base| module_candidates(&base))
            .filter_map(|p| self.paths.get(&p).copied())
            .filter(|i| supports(&self.files[*i].0))
            .collect::<BTreeSet<_>>();
        (candidates.len() == 1).then(|| *candidates.first().unwrap())
    }
    fn nearest_config(&self, directory: &str) -> Option<(&str, &ModuleConfig)> {
        let mut directory = directory;
        loop {
            let path = if directory.is_empty() {
                "tsconfig.json".into()
            } else {
                format!("{directory}/tsconfig.json")
            };
            if let Some(i) = self.paths.get(&path) {
                return self
                    .facts(*i)
                    .config
                    .as_ref()
                    .map(|config| (self.files[*i].0.as_str(), config));
            }
            if directory.is_empty() {
                return None;
            }
            directory = parent(directory);
        }
    }
    pub fn related(
        &self,
        path: &str,
        start_line: usize,
        end_line: usize,
        question: &str,
        limit: usize,
    ) -> Vec<Related> {
        let Some(&file) = self.paths.get(path) else {
            return vec![];
        };
        let mut candidates = vec![];
        let mut seen = BTreeSet::new();
        for (id, reference) in self.facts(file).references.iter().enumerate() {
            if !(start_line..=end_line).contains(&reference.line) {
                continue;
            }
            let Some((target_file, target_definition)) = self.resolve(file, reference) else {
                continue;
            };
            let definition = &self.facts(target_file).definitions[target_definition];
            if target_file == file
                && definition.start_line <= end_line
                && definition.end_line >= start_line
            {
                continue;
            }
            if !seen.insert((target_file, target_definition)) {
                continue;
            }
            candidates.push(self.related_edge(
                &Edge {
                    source_file: file,
                    reference: id,
                    target_file,
                    definition: target_definition,
                },
                Relation::Definition,
            ));
        }
        // Only true call expressions become callers; a mention, type annotation,
        // or method receiver is not evidence of invoking the winning function.
        let mut remaining = 2048usize;
        for (id, definition) in self
            .facts(file)
            .definitions
            .iter()
            .enumerate()
            .filter(|(_, d)| {
                d.kind == DefinitionKind::Function
                    && d.start_line <= end_line
                    && d.end_line >= start_line
            })
        {
            let names = std::iter::once(&definition.name)
                .chain(definition.exports.iter())
                .collect::<BTreeSet<_>>();
            for (source_file, reference_id) in names
                .into_iter()
                .flat_map(|name| self.incoming.get(name.as_str()))
                .map(|&(file, reference)| (file as usize, reference as usize))
            {
                if remaining == 0 {
                    break;
                }
                remaining -= 1;
                // Absent only if this file's saved facts could not be unpacked.
                let Some(reference) = self.facts(source_file).references.get(reference_id) else {
                    continue;
                };
                if self.resolve(source_file, reference) != Some((file, id)) {
                    continue;
                }
                let Some(caller) = reference.caller else {
                    continue;
                };
                let caller_definition = &self.facts(source_file).definitions[caller];
                if source_file == file
                    && caller_definition.start_line <= end_line
                    && caller_definition.end_line >= start_line
                {
                    continue;
                }
                if !seen.insert((source_file, caller)) {
                    continue;
                }
                candidates.push(self.related_edge(
                    &Edge {
                        source_file,
                        reference: reference_id,
                        target_file: file,
                        definition: id,
                    },
                    Relation::Caller,
                ));
            }
        }
        let terms = question
            .to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|s| s.len() > 2)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let named_symbols = question
            .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$')
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect::<BTreeSet<_>>();
        candidates.sort_by_cached_key(|r| {
            let name = r.name.to_ascii_lowercase();
            let path = r.path.to_ascii_lowercase();
            let name_relevance = terms
                .iter()
                .filter(|term| name.contains(term.as_str()))
                .count();
            let path_relevance = terms
                .iter()
                .filter(|term| path.contains(term.as_str()))
                .count();
            let evidence_class = if r.relation == Relation::Caller {
                1
            } else if r.kind == DefinitionKind::Type {
                2
            } else {
                0
            };
            (
                // An explicitly named symbol wins. Otherwise, first explain
                // the implementation's runtime dependencies, then its callers,
                // then static annotations. A caller with a descriptive name
                // must not crowd out the code this implementation actually uses.
                std::cmp::Reverse(named_symbols.contains(&name)),
                evidence_class,
                std::cmp::Reverse(name_relevance),
                std::cmp::Reverse(path_relevance),
                usize::from(r.relation == Relation::Caller),
                r.path.clone(),
                r.start_line,
            )
        });
        candidates.truncate(limit.min(8));
        candidates
    }
    fn related_edge(&self, edge: &Edge, relation: Relation) -> Related {
        let source = (
            &self.files[edge.source_file].0,
            self.facts(edge.source_file),
        );
        let reference = &source.1.references[edge.reference];
        let target = (
            &self.files[edge.target_file].0,
            self.facts(edge.target_file),
        );
        let target_definition = &target.1.definitions[edge.definition];
        let (path, definition) = if relation == Relation::Definition {
            (target.0, target_definition)
        } else {
            (source.0, &source.1.definitions[reference.caller.unwrap()])
        };
        Related {
            path: path.clone(),
            start_line: definition.start_line,
            end_line: definition.end_line,
            name: definition.name.clone(),
            kind: definition.kind,
            relation,
            reference_path: source.0.clone(),
            reference_line: reference.line,
            target_path: target.0.clone(),
            target_line: target_definition.start_line,
        }
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}
fn normalize(base: &str, path: &str) -> Option<String> {
    if path.starts_with('/') || path.contains(['\\', ':', '\0']) {
        return None;
    }
    let mut parts = base
        .split('/')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    Some(parts.join("/"))
}
fn pattern_match(pattern: &str, specifier: &str) -> Option<String> {
    if pattern.matches('*').count() > 1 {
        return None;
    }
    if let Some((prefix, suffix)) = pattern.split_once('*') {
        specifier
            .strip_prefix(prefix)?
            .strip_suffix(suffix)
            .map(str::to_owned)
    } else {
        (pattern == specifier).then(String::new)
    }
}
fn module_candidates(base: &str) -> Vec<String> {
    if base.ends_with(".js") {
        let stem = base.strip_suffix(".js").unwrap();
        return ["ts", "tsx", "js", "jsx"]
            .map(|ext| format!("{stem}.{ext}"))
            .to_vec();
    }
    if base.ends_with(".mjs") || base.ends_with(".cjs") {
        let stem = &base[..base.len() - 4];
        let ext = if base.ends_with(".mjs") { "mts" } else { "cts" };
        return vec![format!("{stem}.{ext}"), base.into()];
    }
    if supports(base) {
        return vec![base.into()];
    }
    if base
        .rsplit('/')
        .next()
        .is_some_and(|name| name.contains('.'))
    {
        return vec![];
    }
    ["ts", "tsx", "js", "jsx"]
        .into_iter()
        .flat_map(|ext| [format!("{base}.{ext}"), format!("{base}/index.{ext}")])
        .collect()
}
fn parse_config(text: &str) -> Option<ModuleConfig> {
    // JSONC comments and trailing commas are common in tsconfig. Preserve string
    // contents, remove only lexical comments/commas outside strings.
    let bytes = text.as_bytes();
    let mut output = bytes.to_vec();
    let mut i = 0;
    let mut string = false;
    while i < bytes.len() {
        if string {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                string = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            string = true;
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                output[i] = b' ';
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            output[i] = b' ';
            output[i + 1] = b' ';
            i += 2;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i..].starts_with(b"*/") {
                    output[i] = b' ';
                    output[i + 1] = b' ';
                    i += 2;
                    closed = true;
                    break;
                }
                if bytes[i] != b'\n' {
                    output[i] = b' ';
                }
                i += 1;
            }
            if !closed {
                return None;
            }
            continue;
        }
        i += 1;
    }
    let mut string = false;
    let mut i = 0;
    while i < output.len() {
        if string {
            if output[i] == b'\\' {
                i += 2;
                continue;
            }
            if output[i] == b'"' {
                string = false;
            }
        } else if output[i] == b'"' {
            string = true;
        } else if output[i] == b','
            && output[i + 1..]
                .iter()
                .find(|b| !b.is_ascii_whitespace())
                .is_some_and(|b| matches!(b, b'}' | b']'))
        {
            output[i] = b' ';
        }
        i += 1;
    }
    let value: serde_json::Value = serde_json::from_slice(&output).ok()?;
    let options = value.get("compilerOptions");
    let mut config = ModuleConfig {
        base_url: options
            .and_then(|o| o.get("baseUrl"))
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        extends: value.get("extends").is_some(),
        ..ModuleConfig::default()
    };
    if let Some(paths) = options.and_then(|o| o.get("paths")) {
        for (name, targets) in paths.as_object()? {
            config.paths.insert(
                name.clone(),
                targets
                    .as_array()?
                    .iter()
                    .map(|v| v.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()?,
            );
        }
    }
    Some(config)
}

/// A function inside a type is its method; anywhere else it stands alone.
fn callable(container: Option<usize>) -> DefinitionKind {
    if container.is_some() {
        DefinitionKind::Method
    } else {
        DefinitionKind::Function
    }
}

/// The named type under wrappers: `*Context` in a Go receiver, the
/// `Searcher` of `impl<'a> Searcher<'a>`.
fn innermost_type(mut ty: Node<'_>) -> Node<'_> {
    while let Some(inner) = ty.child_by_field_name("type") {
        ty = inner;
    }
    ty
}

#[cfg(test)]
#[path = "navigation_tests.rs"]
mod tests;
