//! Bounded evidence from the same source snapshot used for search.
//!
//! Declaration detection is deliberately lexical. Related definitions require
//! compatible source evidence; unknown qualification or ambiguity is omitted.
mod comment_support;
mod completion;
mod definition_support;
mod helpers;
mod related;
mod selective;
mod selective_python;
mod value_support;
use crate::navigation::{NavigationIndex, Relation};
use crate::search::{Chunk, FUNCTION_CHUNK_LINES, import_lines, tokenize};
use crate::stemmer::stemmer;
pub use helpers::PossibleHelper;
use regex::Regex;
pub use selective::select_lookup_candidates;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::OnceLock,
};

/// How long an optional step may take before it gives up and adds nothing.
/// Debug builds, which the tests run, parse far slower and share a busy
/// machine: they get longer, so no test depends on the machine's load.
pub(crate) fn step_budget(ms: u64) -> std::time::Duration {
    std::time::Duration::from_millis(if cfg!(debug_assertions) { 10_000 } else { ms })
}

pub const PACKET_MAX_BYTES: usize = 16_000;
/// Excerpts one question may show; a several-question call gets more.
/// Three, not five: on 169 replayed agent questions five did not move
/// coverage (Jev rarely accepts more than three candidates) while
/// keyword-ranked responses grew by half. Further candidates are named by
/// path instead.
pub const RESULT_LIMIT: usize = 3;
const RELATED_LIMIT: usize = 2;
const EXCERPT_LINES: usize = 60;
// Return a proven implementation whole: a window that stops short of the
// relevant line costs the agent a follow-up read, or a wrong answer if it
// trusts the window. Lower-ranked matches give this up first under the byte
// budget. Uncertain declarations can retain the bounded primary winning chunk
// without claiming a complete function. Larger spans use a focused source window.
const PRIMARY_IMPLEMENTATION_LINES: usize = 256;
const RELATED_LINES: usize = 32;
// On replayed agent questions, over a quarter of the expected code missing from
// a response began one or two lines after a shown definition, in the next short
// one: the predicate a parser calls, the sibling method the question names.
// Agents read on regardless, at a model turn each. A neighbour must be tied to
// the match, by a reference or by the question; larger ones are left to ranking.
const SIBLING_LINES: usize = 20;
const SIBLING_BUDGET: usize = 30;
/// Share of code words (comments aside) two same-named definitions must have
/// in common to be called copies: astro's two `getFirstForwardedValue` share
/// 94%, two printers' `finish` methods in ripgrep 80%.
const COPY_SIMILARITY: f64 = 0.9;
// Candidates the ranker rated just below its cutoff held as much of the missing
// code again, while most responses used a fraction of the budget and one or two
// of three slots. They are shown only in a spare slot of a small response, as a
// focused window, and labelled, because most of them are not what was asked for.
// The label states what they are and gives no instruction: agents that follow
// instructions literally turn "check this" into extra reads.
const RUNNER_UP_BELOW_BYTES: usize = 6_000;
// Bound lexical signature scanning; uncertain spans fall back to source context.
const SIGNATURE_LINES: usize = 128;
const MIN_TEXT_BYTES: usize = 180;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextPacket {
    pub results: Vec<ContextMatch>,
    pub related: Vec<RelatedDefinition>,
    /// Some source context or ranked matches were omitted to keep the packet bounded.
    pub truncated: bool,
    /// Whole matches or related definitions were dropped, as opposed to an
    /// included excerpt merely being partial.
    #[serde(skip)]
    pub omitted: bool,
    /// The matches `fit_to_budget` dropped whole, as it left them, each with
    /// the place it held before any was dropped: a prompt's answer shows
    /// again those that fit after all (`put_back`).
    #[serde(skip)]
    dropped: Vec<(usize, ContextMatch)>,
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextMatch {
    #[serde(flatten)]
    pub excerpt: SourceExcerpt,
    pub score: f64,
    /// Rated below the relevance cutoff; shown because the response had room.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub lower_confidence: bool,
    /// The definition of a name the question used, shown although the ranker
    /// did not accept it: a name match, not a relevance claim.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub exact_name: bool,
    /// Which of several questions this answers (`Q2`), when a call asked more
    /// than one. Set after building, from the winner that produced it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// The parts of a split prompt this is the best match for, by index: the
    /// last to go when the answer must shrink.
    #[serde(skip)]
    pub parts: Vec<usize>,
    /// The focused window that replaces a lower-ranked complete definition
    /// before any match is dropped to fit the budget.
    #[serde(skip)]
    compact: Option<SourceExcerpt>,
    /// The ranked chunks this excerpt came from, best first: a prompt's
    /// answer with room to spare shows more of them (`ContextPacket::grow`).
    #[serde(skip)]
    sources: Vec<Chunk>,
    /// The file's last line, when the snapshot holds every line of the file.
    #[serde(skip)]
    file_end: Option<usize>,
    /// Sent whole in an earlier answer of this session: rendered as a
    /// citable one-line stub instead of the source.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub seen: bool,
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelatedDefinition {
    #[serde(flatten)]
    pub excerpt: SourceExcerpt,
    pub relation: &'static str,
    pub ambiguous: bool,
    /// Number of compatible declaration locations after conservative matching.
    pub candidate_count: usize,
    pub referenced_from: Vec<SourceLocation>,
    /// For a caller, the definition in the primary results that it refers to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<SourceLocation>,
    /// Exact call lines for possible helpers, retained across fitting only.
    #[serde(skip)]
    anchor_proof: Vec<(SourceLocation, String)>,
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceLocation {
    pub path: String,
    pub line: usize,
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceExcerpt {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<SymbolHeader>,
    /// The excerpt is incomplete; a single very long line may be cut at a UTF-8 boundary.
    /// A whole file is never incomplete, even without a proven declaration boundary.
    pub truncated: bool,
    /// The excerpt is the entire file, so rereading it adds nothing.
    pub whole_file: bool,
    /// True only when the complete enclosing definition is proven and included.
    /// This says nothing about whether all surrounding dependencies were returned.
    pub definition_complete: bool,
    /// Proven complete definitions in the excerpt: the matched one and any short
    /// definitions that directly follow it. Zero unless `definition_complete`.
    pub definitions: usize,
    /// Line ranges inside `start_line..=end_line` that are not in `text`: a
    /// long definition shows its head and tail, a class its header and member
    /// signatures. Empty for an ordinary excerpt.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub omitted: Vec<(usize, usize)>,
    /// The abridged form is a member outline (class header plus one line per
    /// member) rather than the head and tail of one body.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub outline: bool,
    #[serde(skip)]
    focus_line: usize,
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolHeader {
    pub name: String,
    pub line: usize,
    pub text: String,
    pub detection: &'static str,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
struct Declaration {
    name: String,
    line: usize,
    end: usize,
    complete: bool,
}
struct Snapshot<'a> {
    lines: BTreeMap<usize, &'a str>,
    declarations: Vec<Declaration>,
    code: BTreeMap<usize, String>,
}
#[derive(Clone, Copy, PartialEq)]
enum Language {
    Braces,
    Python,
    Ruby,
    Other,
}
fn language(path: &str) -> Language {
    match path.rsplit('.').next().unwrap_or("") {
        "py" | "pyi" => Language::Python,
        "rb" => Language::Ruby,
        "rs" | "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "go" | "java" | "cs" | "c" | "h"
        | "cc" | "cpp" | "hpp" | "php" | "swift" | "kt" => Language::Braces,
        _ => Language::Other,
    }
}
struct Patterns {
    declaration: Regex,
    typed: Regex,
    candidate_declaration: Regex,
    candidate_typed: Regex,
    simple_return_type: Regex,
}
fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| {
        let declaration = Regex::new(r"^[ \t]*(?:(?:pub(?:\([^)]*\))?|async|unsafe|const|export|default|public|private|protected|static|final|override|abstract|internal|open|suspend)\s+)*(?:(?:fn|function\*?|def|fun)\s+([A-Za-z_][A-Za-z0-9_]*)|func\s+(?:\([^)]*\)\s*)?([A-Za-z_][A-Za-z0-9_]*)|(?:const|let|var)\s+([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(?:async\s+)?(?:\([^)]*\)|[A-Za-z_][A-Za-z0-9_]*)\s*=>)").unwrap();
        let typed = Regex::new(r"^[ \t]*(?:[A-Za-z_][A-Za-z0-9_.<>,?\[\]:*&]*[ \t]+)+([A-Za-z_][A-Za-z0-9_]*)[ \t]*\([^;]*\)[ \t]*(?:\{|throws\b)").unwrap();
        Patterns {
        candidate_declaration: Regex::new(&format!("(?m){}", declaration.as_str())).unwrap(),
        candidate_typed: Regex::new(&format!("(?m){}", typed.as_str())).unwrap(),
        declaration, typed,
        simple_return_type: Regex::new(r"^\s*[A-Za-z_$][A-Za-z0-9_$]*(?:\s*\.\s*[A-Za-z_$][A-Za-z0-9_$]*)*\s*$").unwrap(),
        }
    })
}

/// The names `text`, a chunk of the file at `path`, may define: a cheap
/// declaration-only filter. Comments and string literals can overmatch; the
/// snapshot lexer validates. Each name is a whole ASCII identifier.
///
/// The saved index records these names for every file, so a definition
/// lookup knows which files to read. A change to what this finds needs a new
/// cache format number.
pub(crate) fn candidate_names<'t>(path: &str, text: &'t str) -> impl Iterator<Item = &'t str> {
    let known = language(path) != Language::Other;
    let typed = matches!(
        path.rsplit('.').next(),
        Some("java" | "cs" | "c" | "h" | "cc" | "cpp" | "hpp")
    );
    let names = |captures: regex::Captures<'t>| {
        (1..captures.len())
            .filter_map(|group| captures.get(group))
            .map(|name| name.as_str())
            .collect::<Vec<_>>()
    };
    known
        .then(|| patterns().candidate_declaration.captures_iter(text))
        .into_iter()
        .flatten()
        .flat_map(names)
        .chain(
            (known && typed)
                .then(|| patterns().candidate_typed.captures_iter(text))
                .into_iter()
                .flatten()
                .flat_map(names),
        )
}

/// The names of the declarations a reading of the whole file finds: those
/// of the snapshot a definition lookup takes of it. The saved index records
/// them beside the candidates, as it does those.
pub(crate) fn declaration_names(path: &str, chunks: &[Chunk]) -> Vec<String> {
    let chunks: Vec<&Chunk> = chunks.iter().collect();
    Snapshot::new(path, &chunks)
        .declarations
        .into_iter()
        .map(|declaration| declaration.name)
        .collect()
}

/// Remove comments and string contents without changing line or byte positions.
/// Ignoring template interpolation is conservative: it can miss references, but
/// does not pretend text within a string is an actual declaration.
fn code_lines(lines: &BTreeMap<usize, &str>, path: &str) -> BTreeMap<usize, String> {
    let lang = language(path);
    let rust = path.ends_with(".rs");
    let mut output = BTreeMap::new();
    let mut block = 0usize;
    let mut quote: Option<(u8, bool)> = None;
    let mut raw_hashes: Option<usize> = None;
    let mut previous = None;
    for (&number, text) in lines {
        if previous.is_some_and(|n| number != n + 1) {
            block = 0;
            quote = None;
            raw_hashes = None;
        }
        previous = Some(number);
        let bytes = text.as_bytes();
        let mut clean = vec![b' '; bytes.len()];
        let mut i = 0;
        while i < bytes.len() {
            if let Some(hashes) = raw_hashes {
                if bytes[i] == b'"'
                    && bytes
                        .get(i + 1..i + 1 + hashes)
                        .is_some_and(|suffix| suffix.iter().all(|c| *c == b'#'))
                {
                    raw_hashes = None;
                    i += 1 + hashes;
                } else {
                    i += 1;
                }
                continue;
            }
            if let Some((q, triple)) = quote {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == q && (!triple || bytes.get(i..i + 3) == Some(&[q, q, q])) {
                    quote = None;
                    i += if triple { 3 } else { 1 };
                } else {
                    i += 1;
                }
                continue;
            }
            if block > 0 {
                if bytes.get(i..i + 2) == Some(b"/*") {
                    block += 1;
                    i += 2;
                } else if bytes.get(i..i + 2) == Some(b"*/") {
                    block -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if (matches!(lang, Language::Python | Language::Ruby) && bytes[i] == b'#')
                || (lang == Language::Braces && bytes.get(i..i + 2) == Some(b"//"))
            {
                break;
            }
            if lang == Language::Braces && bytes.get(i..i + 2) == Some(b"/*") {
                block = 1;
                i += 2;
                continue;
            }
            if rust && bytes[i] == b'r' {
                let hashes = bytes[i + 1..].iter().take_while(|b| **b == b'#').count();
                if bytes.get(i + 1 + hashes) == Some(&b'"') {
                    raw_hashes = Some(hashes);
                    i += 2 + hashes;
                    continue;
                }
            }
            if matches!(bytes[i], b'"' | b'\'' | b'`') {
                let q = bytes[i];
                // Rust lifetimes ('a, 'static) are not quoted character strings.
                let lifetime = q == b'\''
                    && rust
                    && bytes
                        .get(i + 1)
                        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
                    && bytes.get(i + 2) != Some(&b'\'');
                if lifetime {
                    clean[i] = bytes[i];
                    i += 1;
                    continue;
                }
                let triple = lang == Language::Python && bytes.get(i..i + 3) == Some(&[q, q, q]);
                quote = Some((q, triple));
                i += if triple { 3 } else { 1 };
                continue;
            }
            clean[i] = bytes[i];
            i += 1;
        }
        // Ordinary single/double quoted strings cannot span source lines in
        // Python; backtick strings and triple quoted strings can.
        if lang == Language::Python && quote.is_some_and(|(q, t)| q != b'`' && !t) {
            quote = None;
        }
        output.insert(
            number,
            String::from_utf8(clean).expect("whole UTF-8 characters preserved"),
        );
    }
    output
}
fn declarations(path: &str, code: &BTreeMap<usize, String>) -> Vec<Declaration> {
    let lang = language(path);
    if lang == Language::Other {
        return vec![];
    }
    let typed = matches!(
        path.rsplit('.').next(),
        Some("java" | "cs" | "c" | "h" | "cc" | "cpp" | "hpp")
    );
    let mut declarations = Vec::new();
    for (&line, text) in code {
        let captures = patterns()
            .declaration
            .captures(text)
            .or_else(|| typed.then(|| patterns().typed.captures(text)).flatten());
        let Some(name) = captures
            .as_ref()
            .and_then(|c| c.iter().skip(1).flatten().next())
        else {
            continue;
        };
        if name.as_str().len() > 128
            // Qualified/escaped/Unicode identifiers need language-specific
            // parsing. Do not turn their ASCII prefix into a fake symbol.
            || text[name.end()..].chars().next().is_some_and(|c| !c.is_ascii() || matches!(c, '.' | '#' | '$' | '?' | '!'))
            || matches!(name.as_str(), "if" | "while" | "for" | "switch" | "catch")
        {
            continue;
        }
        let (end, complete) = match lang {
            Language::Python => {
                let indent = text.len() - text.trim_start().len();
                let mut end = line;
                let mut nesting = 0usize;
                let mut signature_done = false;
                let mut contiguous = true;
                let mut previous = line;
                for (&n, next) in code.range(line..) {
                    if n > previous + 1 {
                        contiguous = false;
                        break;
                    }
                    previous = n;
                    if !signature_done {
                        if n - line >= SIGNATURE_LINES
                            || (n > line && patterns().declaration.is_match(next))
                        {
                            break;
                        }
                        for byte in next.bytes() {
                            match byte {
                                b'(' | b'[' | b'{' => nesting += 1,
                                b')' | b']' | b'}' => nesting = nesting.saturating_sub(1),
                                b':' if nesting == 0 => {
                                    signature_done = true;
                                    break;
                                }
                                _ => {}
                            }
                        }
                    } else if !next.trim().is_empty()
                        && next.len() - next.trim_start().len() <= indent
                    {
                        break;
                    }
                    end = n;
                }
                if signature_done && contiguous {
                    (end, true)
                } else {
                    (line, false)
                }
            }
            Language::Braces => {
                // Keep an unproven declaration anchored to its header only for
                // ownership. Excerpt expansion uses a bounded source fallback.
                let mut depth = 0usize;
                let mut parens = 0usize;
                let mut brackets = 0usize;
                let mut opened = false;
                let mut parameters_closed = false;
                let mut return_type = false;
                let mut return_annotation = Vec::new();
                let mut end = line;
                let mut complete = false;
                let mut previous = line;
                'body: for (&n, next) in code.range(line..) {
                    if n > previous + 1 || (!opened && n - line >= SIGNATURE_LINES) {
                        break;
                    }
                    previous = n;
                    if return_type && !opened {
                        return_annotation.push(b' ');
                    }
                    if n > line
                        && !opened
                        && (patterns().declaration.is_match(next)
                            || (typed && patterns().typed.is_match(next)))
                    {
                        break;
                    }
                    for byte in next.bytes() {
                        if !opened {
                            if return_type && byte != b'{' {
                                if return_annotation.len() >= 4096 {
                                    break 'body;
                                }
                                return_annotation.push(byte);
                            }
                            match byte {
                                b'(' => parens += 1,
                                b')' => {
                                    parens = parens.saturating_sub(1);
                                    parameters_closed |= parens == 0;
                                }
                                b':' if parameters_closed
                                    && parens == 0
                                    && matches!(path.rsplit('.').next(), Some("ts" | "tsx")) =>
                                {
                                    return_type = true;
                                }
                                b'[' => brackets += 1,
                                b']' => brackets = brackets.saturating_sub(1),
                                // A prototype ends here, before any subsequent
                                // implementation. Array type semicolons do not.
                                b';' if parens == 0 && brackets == 0 => {
                                    end = n;
                                    complete = true;
                                    break 'body;
                                }
                                b'}' if parens == 0 && brackets == 0 => break 'body,
                                b'{' if parens == 0 && brackets == 0 => {
                                    // Only simple TS names are unambiguous here.
                                    // Structural/conditional/generic types need
                                    // a parser; their braces are not body proof.
                                    if return_type
                                        && matches!(path.rsplit('.').next(), Some("ts" | "tsx"))
                                        && !simple_typescript_return_type(&return_annotation)
                                    {
                                        break 'body;
                                    }
                                    opened = true;
                                    depth = 1;
                                }
                                _ => {}
                            }
                        } else {
                            match byte {
                                b'{' => depth += 1,
                                b'}' => {
                                    depth -= 1;
                                    if depth == 0 {
                                        end = n;
                                        complete = true;
                                        break 'body;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                (end, complete)
            }
            // Ruby's nested do/end syntax requires a parser to infer parents.
            Language::Ruby | Language::Other => (line, false),
        };
        declarations.push(Declaration {
            name: name.as_str().into(),
            line,
            end,
            complete,
        });
    }
    declarations
}
fn simple_typescript_return_type(annotation: &[u8]) -> bool {
    let Ok(annotation) = std::str::from_utf8(annotation) else {
        return false;
    };
    // Type operators can precede a structural type: `keyof { ... }`.
    !matches!(
        annotation.trim(),
        "keyof" | "typeof" | "readonly" | "infer" | "asserts" | "new" | "abstract"
    ) && patterns().simple_return_type.is_match(annotation)
}
impl<'a> Snapshot<'a> {
    fn with_navigation(
        path: &str,
        chunks: &[&'a Chunk],
        navigation: Option<&NavigationIndex>,
    ) -> Self {
        let mut snapshot = Self::new(path, chunks);
        if let Some(index) = navigation.filter(|_| crate::navigation::supports(path)) {
            // Parser-proven boundaries replace lexical guesses for every kind
            // of parsed definition. Malformed syntax keeps the fallback.
            for definition in index.definitions(path) {
                if !definition.complete {
                    continue;
                }
                if !(definition.start_line..=definition.end_line)
                    .all(|line| snapshot.lines.contains_key(&line))
                {
                    continue;
                }
                snapshot.declarations.retain(|d| {
                    d.line != definition.start_line
                        && !(d.name == definition.name
                            && (definition.start_line..=definition.end_line).contains(&d.line))
                });
                snapshot.declarations.push(Declaration {
                    name: definition.name.clone(),
                    line: definition.start_line,
                    end: definition.end_line,
                    complete: true,
                });
            }
            snapshot.declarations.sort_by_key(|d| d.line);
        }
        snapshot
    }
    fn new(path: &str, chunks: &[&'a Chunk]) -> Self {
        let mut lines = BTreeMap::new();
        let mut conflicts = BTreeSet::new();
        for chunk in chunks {
            if chunk.start_line == 0 || chunk.end_line < chunk.start_line {
                continue;
            }
            let count = chunk.end_line - chunk.start_line + 1;
            if chunk.text.split('\n').count() != count {
                continue;
            }
            for (offset, text) in chunk.text.split('\n').enumerate() {
                let number = chunk.start_line + offset;
                if lines
                    .insert(number, text)
                    .is_some_and(|previous| previous != text)
                {
                    conflicts.insert(number);
                }
            }
        }
        for number in conflicts {
            lines.remove(&number);
        }
        let code = code_lines(&lines, path);
        let declarations = declarations(path, &code);
        Self {
            lines,
            declarations,
            code,
        }
    }
    /// The last line of the gapless run of known lines that contains `start`.
    /// A big parsed file is chunked by definition, so its lines have gaps; an
    /// excerpt never reads across one.
    fn contiguous_end(&self, start: usize) -> usize {
        let mut end = start;
        while self.lines.contains_key(&(end + 1)) {
            end += 1;
        }
        end
    }
    /// Chunks tile a file from line 1, so a gapless range ending at the last
    /// known line is the entire file.
    fn covers_whole_file(&self, start: usize, end: usize) -> bool {
        start == 1
            && self
                .lines
                .last_key_value()
                .is_some_and(|(last, _)| *last == end && self.lines.len() == end)
    }
    /// Decorators, attributes, and comments directly above a declaration belong
    /// to it: `@classmethod` changes what the function is, and an edit to the
    /// function usually touches its comment. A blank line, other code, or
    /// another declaration ends the attachment.
    fn attached_header_start(&self, declaration: usize) -> usize {
        const ATTACHED_LINES: usize = 24;
        let mut start = declaration;
        while start > 1 && declaration - start < ATTACHED_LINES {
            let line = start - 1;
            let (Some(raw), Some(code)) = (self.lines.get(&line), self.code.get(&line)) else {
                break;
            };
            let attached = !raw.trim().is_empty() && attachment(code);
            if !attached
                || self
                    .declarations
                    .iter()
                    .any(|d| d.line <= line && d.end >= line)
            {
                break;
            }
            start = line;
        }
        start
    }
    /// Whether a short neighbouring definition belongs with the shown lines
    /// `shown`: the shown code uses it or the question names it (both only for
    /// a `following` one), or it lies in the same ranked section and its code,
    /// not its comments, does a part of the question the shown lines do not.
    /// A section merges short definitions and the ranker judged all of it;
    /// comments repeat generic words ("status codes", "validation") that would
    /// tie any neighbour. A definition above that the shown code calls is
    /// already offered as a related definition.
    fn tied(
        &self,
        shown: (usize, usize),
        neighbour: &Declaration,
        header: usize,
        section: (usize, usize),
        asked: &Asked,
        following: bool,
    ) -> bool {
        let referenced = (shown.0..=shown.1).any(|n| {
            self.code.get(&n).is_some_and(|code| {
                code.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                    .any(|word| word == neighbour.name)
            })
        });
        let named = tokenize(&neighbour.name).iter().any(|part| {
            part.len() >= 4
                && asked.terms.iter().any(|term| {
                    term.len() >= 4
                        && (term.starts_with(part.as_str()) || part.starts_with(term.as_str()))
                })
        });
        let fresh = || {
            header >= section.0
                && neighbour.line <= section.1
                && !self
                    .code_evidence((header, neighbour.end), &asked.stems)
                    .is_subset(&self.evidence(shown, &asked.stems))
        };
        (following && (referenced || named)) || fresh()
    }
    /// The end of a short, proven definition that directly follows line `end`:
    /// only blank lines may separate them, and everything attached above the
    /// sibling comes with it.
    fn following_sibling(
        &self,
        (start, end): (usize, usize),
        section: (usize, usize),
        asked: &Asked,
    ) -> Option<usize> {
        let next = self.declarations.iter().find(|d| d.line > end)?;
        let header = self.attached_header_start(next.line);
        if !self.tied((start, end), next, header, section, asked, true) {
            return None;
        }
        let adjoins = (end + 1..header).all(|n| {
            self.lines
                .get(&n)
                .is_some_and(|line| line.trim().is_empty())
        });
        let present = (header..=next.end).all(|n| self.lines.contains_key(&n));
        (next.complete && adjoins && present && header > end && next.end - header < SIBLING_LINES)
            .then_some(next.end)
    }
    /// The first line of a short, proven definition that directly precedes
    /// line `start`: a lifecycle method that resets a counter sits right above
    /// the one that reads it. Only the section rule ties it: names that share a
    /// word run in chains up a file.
    fn preceding_sibling(
        &self,
        (start, end): (usize, usize),
        section: (usize, usize),
        asked: &Asked,
    ) -> Option<usize> {
        // The outermost definition that ends last before `start`.
        let previous = self
            .declarations
            .iter()
            .filter(|d| d.end < start)
            .max_by_key(|d| (d.end, std::cmp::Reverse(d.line)))?;
        let header = self.attached_header_start(previous.line);
        if !self.tied((start, end), previous, header, section, asked, false) {
            return None;
        }
        let adjoins = (previous.end + 1..start).all(|n| {
            self.lines
                .get(&n)
                .is_some_and(|line| line.trim().is_empty())
        });
        let present = (header..=previous.end).all(|n| self.lines.contains_key(&n));
        (previous.complete && adjoins && present && previous.end - header < SIBLING_LINES)
            .then_some(header)
    }
    /// The question's stems that lines `from..=to` contain.
    fn evidence(&self, (from, to): (usize, usize), stems: &HashSet<String>) -> HashSet<String> {
        if stems.is_empty() || from > to {
            return HashSet::new();
        }
        stems_in(self.lines.range(from..=to).map(|(_, line)| *line), stems)
    }
    /// The same, counting only code: comments and strings removed.
    fn code_evidence(
        &self,
        (from, to): (usize, usize),
        stems: &HashSet<String>,
    ) -> HashSet<String> {
        if stems.is_empty() || from > to {
            return HashSet::new();
        }
        stems_in(
            self.code.range(from..=to).map(|(_, line)| line.as_str()),
            stems,
        )
    }
    /// A doc comment often repeats the question better than the code it
    /// documents, and chunks begin at that comment. Only comments, blank lines
    /// and attributes or decorators (`#[inline]`, `@classmethod`) may separate
    /// the line from the declaration it introduces.
    fn documented_declaration(&self, line: usize, last: usize) -> Option<usize> {
        if self.containing(line).is_some() {
            return None;
        }
        let declaration = self
            .declarations
            .iter()
            .find(|d| d.line > line && d.line <= last)?;
        (line..declaration.line)
            .all(|n| self.code.get(&n).is_some_and(|code| attachment(code)))
            .then_some(declaration.line)
    }
    fn containing(&self, number: usize) -> Option<&Declaration> {
        self.declarations
            .iter()
            .filter(|d| d.line <= number && d.end >= number)
            .max_by_key(|d| d.line)
    }
}
fn stems_in<'a>(lines: impl Iterator<Item = &'a str>, stems: &HashSet<String>) -> HashSet<String> {
    lines
        .flat_map(tokenize)
        .map(|word| stemmer(&word))
        .filter(|stem| stems.contains(stem))
        .collect()
}
/// Code that belongs to the declaration below it: nothing (a comment or a
/// blank line), a decorator, or an attribute.
fn attachment(code: &str) -> bool {
    let code = code.trim();
    code.is_empty() || code.starts_with('@') || code.starts_with("#[")
}
fn prefix(text: &str, bytes: usize) -> &str {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
fn symbol_header(snapshot: &Snapshot<'_>, declaration: &Declaration) -> SymbolHeader {
    let text = snapshot.lines[&declaration.line];
    let header = prefix(text, 320);
    SymbolHeader {
        name: declaration.name.clone(),
        line: declaration.line,
        text: header.into(),
        detection: "lexical_declaration",
        truncated: header.len() < text.len(),
    }
}
fn excerpt(
    path: &str,
    snapshot: &Snapshot<'_>,
    focus: usize,
    range: (usize, usize),
    limit: usize,
    preserve_range: bool,
    // What the question asks, for choosing which neighbouring definitions belong.
    asked: &Asked,
) -> Option<SourceExcerpt> {
    snapshot.lines.get(&focus)?;
    let parent = snapshot.containing(focus);
    let first = *snapshot.lines.first_key_value()?.0;
    let last = *snapshot.lines.last_key_value()?.0;
    let bounded_parent = parent.filter(|d| d.complete);
    let low = parent.map_or(range.0.saturating_sub(8).max(first), |d| d.line);
    let mut high = bounded_parent.map_or(range.1.saturating_add(12).min(last), |d| d.end);
    if parent.is_some_and(|d| !d.complete)
        && let Some(next) = snapshot.declarations.iter().find(|d| d.line > focus)
    {
        high = high.min(next.line - 1);
    }
    let mut start = focus;
    let mut end = focus;
    // Do not discard evidence that survived ranking just because an earlier
    // line repeats more query words. The caller validates the winning interval.
    // Respect known declaration boundaries and keep byte fitting authoritative.
    if preserve_range
        && range.0 >= low
        && range.1 <= high
        && range.0 <= focus
        && focus <= range.1
        && range.1 - range.0 < limit
    {
        start = range.0;
        end = range.1;
    }
    // Grow around the useful source line, preferring following code 2:1.
    while end - start + 1 < limit {
        let before = start > low && snapshot.lines.contains_key(&(start - 1));
        let after = end < high && snapshot.lines.contains_key(&(end + 1));
        if !before && !after {
            break;
        }
        if before && (!after || (end - focus) >= (focus - start) * 2 + 2) {
            start -= 1;
        } else {
            end += 1;
        }
    }
    let symbol = parent.map(|d| symbol_header(snapshot, d));
    // Without a proven declaration boundary, source context must not
    // advertise a complete implementation (even when it reaches EOF).
    let mut unproven = start > low
        || end < high
        || (bounded_parent.is_none() && language(path) != Language::Other)
        || symbol.as_ref().is_some_and(|s| s.truncated);
    // A definition begins with what is attached to it, not with its keyword.
    if parent.is_some_and(|d| d.line == start) {
        start = snapshot.attached_header_start(start);
    }
    // Lexical bounds can reach past a gap in a definition-chunked file.
    let contiguous = snapshot.contiguous_end(start);
    if end > contiguous {
        end = contiguous;
        unproven = true;
    }
    let mut definitions = usize::from(!unproven && bounded_parent.is_some());
    if definitions == 1 {
        let mut added = 0;
        while let Some(sibling_end) = snapshot.following_sibling((start, end), range, asked) {
            let size = sibling_end - end;
            if added + size > SIBLING_BUDGET || end - start + 1 + size > limit {
                break;
            }
            end = sibling_end;
            added += size;
            definitions += 1;
        }
        if let Some(sibling_start) = snapshot.preceding_sibling((start, end), range, asked) {
            let size = start - sibling_start;
            if added + size <= SIBLING_BUDGET && end - start + 1 + size <= limit {
                start = sibling_start;
                definitions += 1;
            }
        }
    }
    let text = (start..=end)
        .map(|n| snapshot.lines[&n])
        .collect::<Vec<_>>()
        .join("\n");
    // Nothing is missing from a whole file, so it is not an incomplete
    // excerpt; that still proves no declaration boundary.
    let whole_file = snapshot.covers_whole_file(start, end);
    Some(SourceExcerpt {
        path: path.into(),
        start_line: start,
        end_line: end,
        text,
        symbol,
        truncated: unproven && !whole_file,
        whole_file,
        definition_complete: definitions > 0,
        definitions,
        focus_line: focus,
        omitted: vec![],
        outline: false,
    })
}
fn query_terms(question: &str) -> HashSet<String> {
    const STOP: &[&str] = &[
        "where",
        "what",
        "which",
        "how",
        "the",
        "and",
        "for",
        "from",
        "with",
        "does",
        "that",
        "this",
        "are",
        "implemented",
    ];
    tokenize(question)
        .into_iter()
        .filter(|t| t.len() > 2 && !STOP.contains(&t.as_str()))
        .take(32)
        .collect()
}
/// What a question asks: its words, for matching names, and their stems, for
/// weighing the evidence in a definition's lines.
struct Asked {
    terms: HashSet<String>,
    stems: HashSet<String>,
}
impl Asked {
    fn new(question: &str) -> Self {
        let terms = query_terms(question);
        let stems = terms.iter().map(|term| stemmer(term)).collect();
        Self { terms, stems }
    }
    /// Nothing asked: a supporting definition stays as small as it is.
    fn nothing() -> Self {
        Self {
            terms: HashSet::new(),
            stems: HashSet::new(),
        }
    }
}
/// Lines of a long definition's body shown before the omission marker.
const ABRIDGED_HEAD_LINES: usize = 120;
const ABRIDGED_HEAD_LINES_SECONDARY: usize = 60;
/// Head lines when the ranked evidence sits deeper in the body and is shown too.
const ABRIDGED_HEAD_LINES_WITH_WINDOW: usize = 30;
/// Lines shown after the marker, so the end of the body is visible.
const ABRIDGED_TAIL_LINES: usize = 10;
/// A class outline keeps this many header lines before its first member.
const OUTLINE_HEADER_LINES: usize = 12;
/// Members listed in an outline; a 2,000-line class with 100 methods would
/// otherwise take most of the response.
const OUTLINE_MEMBERS: usize = 60;

/// A complete definition longer than the whole-return limit, shown as its
/// signature, the start of its body and its end, or as a member outline when
/// the parser knows its members. `None` when a needed line is not in the
/// snapshot.
fn abridged_excerpt(
    path: &str,
    snapshot: &Snapshot<'_>,
    declaration: &Declaration,
    navigation: Option<&NavigationIndex>,
    primary: bool,
    // The ranked chunk inside the definition: the evidence stays visible.
    focus: (usize, usize),
) -> Option<SourceExcerpt> {
    let (start, end) = (declaration.line, declaration.end);
    let definitions = navigation.map_or(&[][..], |index| index.definitions(path));
    let owner = definitions
        .iter()
        .position(|d| d.start_line == start && d.end_line == end);
    let mut members: Vec<usize> = owner
        .map(|owner| {
            definitions
                .iter()
                .filter(|d| d.container == Some(owner))
                .map(|d| d.start_line)
                .filter(|line| *line > start && *line < end)
                .collect()
        })
        .unwrap_or_default();
    members.sort_unstable();
    members.dedup();
    let mut kept: Vec<usize> = Vec::new();
    let outline = !members.is_empty();
    if outline {
        let first_member = members[0];
        kept.extend(start..first_member.min(start + OUTLINE_HEADER_LINES));
        kept.extend(members.iter().copied().take(OUTLINE_MEMBERS));
        kept.push(end);
    } else {
        let mut head = if primary {
            ABRIDGED_HEAD_LINES
        } else {
            ABRIDGED_HEAD_LINES_SECONDARY
        };
        // Evidence deep in the body keeps its window; the head then shrinks
        // to the signature and what follows it.
        let window = (focus.0.max(start), focus.1.min(end));
        let separate = window.0 < window.1 && window.1 >= start + head;
        if separate {
            head = ABRIDGED_HEAD_LINES_WITH_WINDOW;
        }
        kept.extend(start..(start + head).min(end + 1));
        if separate {
            kept.extend(window.0..=window.1.min(window.0 + FUNCTION_CHUNK_LINES - 1));
        }
        kept.extend(
            (end + 1)
                .saturating_sub(ABRIDGED_TAIL_LINES)
                .max(start + head)..=end,
        );
    }
    kept.sort_unstable();
    kept.dedup();
    // Header and end must be present; a member whose line is missing is left out.
    let header_end = kept
        .iter()
        .take_while(|line| **line < start + OUTLINE_HEADER_LINES.max(1))
        .count()
        .max(1);
    for line in &kept[..header_end] {
        snapshot.lines.get(line)?;
    }
    if !outline {
        for line in &kept {
            snapshot.lines.get(line)?;
        }
    }
    snapshot.lines.get(&end)?;
    kept.retain(|line| snapshot.lines.contains_key(line));
    if kept.len() < 2 {
        return None;
    }
    let mut omitted = Vec::new();
    for pair in kept.windows(2) {
        if pair[1] > pair[0] + 1 {
            omitted.push((pair[0] + 1, pair[1] - 1));
        }
    }
    if omitted.is_empty() {
        return None;
    }
    let text = kept
        .iter()
        .map(|line| snapshot.lines[line])
        .collect::<Vec<_>>()
        .join("\n");
    Some(SourceExcerpt {
        path: path.into(),
        start_line: start,
        end_line: end,
        text,
        symbol: Some(symbol_header(snapshot, declaration)),
        truncated: false,
        whole_file: false,
        definition_complete: true,
        definitions: 1,
        focus_line: start,
        omitted,
        outline,
    })
}

fn focus_line(chunk: &Chunk, terms: &HashSet<String>, snapshot: &Snapshot<'_>) -> usize {
    let lines: Vec<&str> = chunk.text.split('\n').collect();
    // An import names what the question asks about without doing any of it.
    let imports = import_lines(&chunk.path, &lines);
    lines
        .iter()
        .enumerate()
        .max_by_key(|(offset, line)| {
            let matches = if imports[*offset] {
                0
            } else {
                tokenize(line)
                    .iter()
                    .filter(|term| terms.contains(*term))
                    .collect::<HashSet<_>>()
                    .len()
            };
            (
                matches,
                snapshot
                    .declarations
                    .iter()
                    .any(|d| d.line == chunk.start_line + offset),
                std::cmp::Reverse(*offset),
            )
        })
        .map_or(chunk.start_line, |(offset, _)| chunk.start_line + offset)
}
/// The definition to show from a ranked section that holds several: the one
/// whose lines hold most of the question, each part weighted by how few of the
/// section's definitions share it and doubled when the definition's name holds
/// it. Definitions under twenty lines share a section, and the line-by-line
/// focus counts raw word matches and prefers the earliest line, so a
/// constructor that mentions `phrase` once beat the `get_reason_phrase` lookup
/// the question described. `None` keeps `focus`.
fn section_focus(
    chunk: &Chunk,
    snapshot: &Snapshot<'_>,
    asked: &Asked,
    focus: usize,
) -> Option<usize> {
    if asked.stems.is_empty() {
        return None;
    }
    let section = (chunk.start_line, chunk.end_line);
    let inside: Vec<(&Declaration, usize)> = snapshot
        .declarations
        .iter()
        .filter(|d| d.complete && section.0 <= d.line && d.line <= section.1)
        .map(|d| (d, snapshot.attached_header_start(d.line)))
        .filter(|(_, header)| *header >= section.0)
        .collect();
    // Only the outermost: what a method defines inside it is part of it.
    let outer: Vec<(&Declaration, usize)> = inside
        .iter()
        .filter(|(d, _)| {
            !inside
                .iter()
                .any(|(o, _)| o.line < d.line && d.end <= o.end)
        })
        .copied()
        .collect();
    if outer.len() < 2 {
        return None;
    }
    let evidence: Vec<HashSet<String>> = outer
        .iter()
        .map(|(d, header)| snapshot.evidence((*header, d.end.min(section.1)), &asked.stems))
        .collect();
    let mut shared: HashMap<&str, usize> = HashMap::new();
    for stems in &evidence {
        for stem in stems {
            *shared.entry(stem.as_str()).or_default() += 1;
        }
    }
    let weight = |d: &Declaration, stems: &HashSet<String>| -> f64 {
        let name: HashSet<String> = tokenize(&d.name).iter().map(|w| stemmer(w)).collect();
        stems
            .iter()
            .map(|stem| if name.contains(stem) { 2.0 } else { 1.0 } / shared[stem.as_str()] as f64)
            .sum()
    };
    let (best, score) = outer
        .iter()
        .zip(&evidence)
        .map(|((d, header), stems)| (d, *header, weight(d, stems)))
        // At equal weight, the definition already focused, then the earlier.
        .max_by(|a, b| {
            let holds =
                |(d, header, _): &(&&Declaration, usize, f64)| *header <= focus && focus <= d.end;
            a.2.total_cmp(&b.2)
                .then(holds(a).cmp(&holds(b)))
                .then(b.0.line.cmp(&a.0.line))
        })
        .map(|(d, _, score)| (d, score))?;
    (score > 0.0).then_some(best.line)
}
fn overlaps(a: &SourceExcerpt, b: &SourceExcerpt) -> bool {
    a.path == b.path && a.start_line <= b.end_line && b.start_line <= a.end_line
}

impl SourceExcerpt {
    /// Covers `other` as well, when both are plain excerpts of one file whose
    /// union is contiguous source no longer than a primary implementation.
    fn widen(&mut self, other: &SourceExcerpt, snapshot: &Snapshot<'_>) {
        let start = self.start_line.min(other.start_line);
        let end = self.end_line.max(other.end_line);
        if self.path != other.path
            || !self.omitted.is_empty()
            || !other.omitted.is_empty()
            || (start, end) == (self.start_line, self.end_line)
            || end - start + 1 > PRIMARY_IMPLEMENTATION_LINES
            || snapshot.contiguous_end(start) < end
        {
            return;
        }
        self.text = (start..=end)
            .map(|n| snapshot.lines[&n])
            .collect::<Vec<_>>()
            .join("\n");
        self.start_line = start;
        self.end_line = end;
        self.whole_file = snapshot.covers_whole_file(start, end);
        self.truncated = (self.truncated || other.truncated) && !self.whole_file;
        self.definition_complete &= other.definition_complete;
        self.definitions = if self.definition_complete {
            self.definitions.max(other.definitions)
        } else {
            0
        };
    }

    fn shrink(&mut self) -> bool {
        if self.text.len() <= MIN_TEXT_BYTES {
            return false;
        }
        if let Some(&(from, to)) = self.omitted.first() {
            // An abridged definition gives up the end of its head, one line at
            // a time, and stops at its signature plus twenty lines.
            const KEPT_HEAD: usize = 21;
            let head = from - self.start_line;
            if head <= KEPT_HEAD {
                return false;
            }
            let lines: Vec<&str> = self.text.split('\n').collect();
            let mut kept: Vec<&str> = lines[..head - 1].to_vec();
            kept.extend_from_slice(&lines[head..]);
            self.text = kept.join("\n");
            self.omitted[0] = (from - 1, to);
            return true;
        }
        if self.start_line < self.end_line {
            // Preserve the useful line as the excerpt shrinks.
            if self.focus_line - self.start_line > self.end_line - self.focus_line {
                if let Some(newline) = self.text.find('\n') {
                    self.text.drain(..=newline);
                    self.start_line += 1;
                }
            } else if let Some(newline) = self.text.rfind('\n') {
                self.text.truncate(newline);
                self.end_line -= 1;
            }
        } else {
            let target = (self.text.len() * 3 / 4).max(MIN_TEXT_BYTES);
            self.text.truncate(prefix(&self.text, target).len());
        }
        self.truncated = true;
        self.whole_file = false;
        self.definition_complete = false;
        self.definitions = 0;
        true
    }
}
impl SourceExcerpt {
    /// Lines the excerpt spans.
    pub fn lines(&self) -> usize {
        self.end_line + 1 - self.start_line
    }

    /// Whether the excerpt's text holds line `number` of `path`.
    fn shows(&self, path: &str, number: usize) -> bool {
        self.path == path
            && (self.start_line..=self.end_line).contains(&number)
            && !self
                .omitted
                .iter()
                .any(|(from, to)| (*from..=*to).contains(&number))
    }

    fn shows_exact_line(&self, path: &str, number: usize, expected: &str) -> bool {
        if !self.shows(path, number) {
            return false;
        }
        let omitted_before = self
            .omitted
            .iter()
            .filter(|(_, to)| *to < number)
            .map(|(from, to)| to - from + 1)
            .sum::<usize>();
        (number - self.start_line)
            .checked_sub(omitted_before)
            .and_then(|offset| self.text.split('\n').nth(offset))
            == Some(expected)
    }

    /// An excerpt already sent whole in this session: its location, its first
    /// line (so it stays citable without the earlier answer) and how to get
    /// it again.
    fn render_seen(&self, tag: Option<&str>, out: &mut String) {
        let mut label = "shown in an earlier answer".to_owned();
        if let Some(tag) = tag {
            label.push_str(", ");
            label.push_str(tag);
        }
        out.push_str(&format!(
            "{}:{}-{} ({label})\n",
            self.path, self.start_line, self.end_line
        ));
        let (line, text) = match &self.symbol {
            Some(symbol) => (symbol.line, symbol.text.as_str()),
            None => (self.start_line, self.text.split('\n').next().unwrap_or("")),
        };
        let mut head = text.trim_end().to_owned();
        if head.len() > 160 {
            let mut end = 160;
            while !head.is_char_boundary(end) {
                end -= 1;
            }
            head.truncate(end);
            head.push('…');
        }
        out.push_str(&format!("{line}\t{head}\n"));
        match &self.symbol {
            Some(symbol) => out.push_str(&format!(
                "Not repeated. To see it again, search with symbols: \"{}\".\n",
                symbol.name
            )),
            None => out.push_str("Not repeated. To see it again, read that range.\n"),
        }
    }

    /// `path:start-end (label)` followed by the exact source in a fence that
    /// the source itself cannot close. Every line carries its file line number
    /// and a tab: models count lines unreliably, so an agent asked for a
    /// location would otherwise cite a line or two off.
    fn render(
        &self,
        lower_confidence: bool,
        exact_name: bool,
        tag: Option<&str>,
        out: &mut String,
    ) {
        let mut label = if self.whole_file {
            "whole file".to_owned()
        } else if self.definitions > 1 {
            format!("{} complete definitions", self.definitions)
        } else if self.definition_complete {
            "complete definition".to_owned()
        } else {
            "partial excerpt".to_owned()
        };
        if lower_confidence {
            label.push_str(", possible match");
        }
        if exact_name {
            label.push_str(", exact name match");
        }
        if let Some(tag) = tag {
            label.push_str(", ");
            label.push_str(tag);
        }
        if self.outline {
            label.push_str(", outline");
        } else if !self.omitted.is_empty() {
            label.push_str(", body abridged");
        }
        let longest_run = self
            .text
            .split(|c| c != '`')
            .map(str::len)
            .max()
            .unwrap_or(0);
        let fence = "`".repeat(longest_run.max(2) + 1);
        out.push_str(&format!(
            "{}:{}-{} ({label})\n{fence}\n",
            self.path, self.start_line, self.end_line
        ));
        let mut number = self.start_line;
        let mut omitted = self.omitted.iter().peekable();
        for line in self.text.split('\n') {
            while let Some((from, to)) = omitted.next_if(|(from, _)| *from <= number) {
                out.push_str(&format!(
                    "… {} lines omitted ({}:{from}-{to}) …\n",
                    to - from + 1,
                    self.path
                ));
                number = to + 1;
            }
            out.push_str(&format!("{number}\t{line}\n"));
            number += 1;
        }
        out.push_str(&fence);
        out.push('\n');
    }
}
impl ContextPacket {
    /// Complete state for opt-in diagnostics, including evidence retained for
    /// later growth/refill and the focus points ordinary responses omit.
    /// This is deliberately separate from `Serialize`: agent-facing JSON and
    /// byte-budget calculations keep their existing representation.
    pub fn diagnostic_snapshot(&self) -> serde_json::Value {
        let match_snapshot = |result: &ContextMatch| {
            let mut value = serde_json::json!(result);
            value["focusLine"] = serde_json::json!(result.excerpt.focus_line);
            value["parts"] = serde_json::json!(result.parts);
            value["compact"] = result
                .compact
                .as_ref()
                .map_or(serde_json::Value::Null, |excerpt| {
                    let mut value = serde_json::json!(excerpt);
                    value["focusLine"] = serde_json::json!(excerpt.focus_line);
                    value
                });
            value["sources"] = serde_json::json!(result.sources);
            value["fileEnd"] = serde_json::json!(result.file_end);
            value["seen"] = serde_json::json!(result.seen);
            value
        };
        serde_json::json!({
            "results": self.results.iter().map(&match_snapshot).collect::<Vec<_>>(),
            "related": self.related.iter().map(|related| {
                let mut value = serde_json::json!(related);
                value["focusLine"] = serde_json::json!(related.excerpt.focus_line);
                value
            }).collect::<Vec<_>>(),
            "truncated": self.truncated,
            "omitted": self.omitted,
            "dropped": self.dropped.iter().map(|(position, result)| {
                serde_json::json!({"position": position, "match": match_snapshot(result)})
            }).collect::<Vec<_>>(),
        })
    }

    /// Label each result with the questions it answers, from `tags_of` the
    /// excerpt (several when two questions led to the same code).
    /// Records which parts of a split prompt each match answers.
    pub fn mark_parts(&mut self, parts_of: impl Fn(&SourceExcerpt) -> Vec<usize>) {
        for result in &mut self.results {
            result.parts = parts_of(&result.excerpt);
        }
    }
    /// Whether the match at `index` is the only one answering some part.
    fn answers_alone(&self, index: usize) -> bool {
        self.results[index].parts.iter().any(|part| {
            self.results
                .iter()
                .enumerate()
                .all(|(other, result)| other == index || !result.parts.contains(part))
        })
    }
    pub fn tag_results(&mut self, tags_of: impl Fn(&SourceExcerpt) -> Vec<String>) {
        for result in &mut self.results {
            let mut tags = tags_of(&result.excerpt);
            tags.sort();
            tags.dedup();
            if !tags.is_empty() {
                result.tag = Some(tags.join("+"));
            }
        }
    }
    /// Compact agent-facing rendering: exact source without JSON escaping,
    /// scores, or serving metadata. Matches are in ranked order.
    pub fn render_text(&self) -> String {
        let mut out = self.copies_note();
        for result in &self.results {
            if !out.is_empty() {
                out.push('\n');
            }
            if result.seen {
                result.excerpt.render_seen(result.tag.as_deref(), &mut out);
                continue;
            }
            result.excerpt.render(
                result.lower_confidence,
                result.exact_name,
                result.tag.as_deref(),
                &mut out,
            );
        }
        for related in &self.related {
            let relation = match related.relation {
                "resolved_definition" => "Definition",
                "resolved_caller" => "Caller",
                "possible_rust_helper" => "Possible helper (receiver unresolved)",
                _ => "Possible definition",
            };
            let anchor = related.target.as_ref().map_or_else(
                || {
                    related
                        .referenced_from
                        .iter()
                        .map(|source| format!("{}:{}", source.path, source.line))
                        .collect::<Vec<_>>()
                        .join(", ")
                },
                |target| format!("{}:{}", target.path, target.line),
            );
            let verb = if related.target.is_some() {
                "of"
            } else {
                "referenced from"
            };
            out.push_str(&format!("\n{relation} {verb} {anchor}:\n"));
            related.excerpt.render(false, false, None, &mut out);
        }
        if self.omitted {
            out.push_str("\nLower-ranked evidence was omitted to fit the response limit.\n");
        }
        out
    }

    /// A line naming the shown definitions that are copies of one another:
    /// the same name, in different files, with mostly the same code. An agent
    /// that edits the first one it sees may edit the copy the request did not
    /// mean (astro's `getFirstForwardedValue` in two packages: once both were
    /// shown in full, the better-documented copy ranked first).
    fn copies_note(&self) -> String {
        let shown: Vec<&SourceExcerpt> = self
            .results
            .iter()
            .filter(|r| !r.seen && r.excerpt.definition_complete)
            .map(|r| &r.excerpt)
            .collect();
        // Comments are left out: a copy's doc comment may be written anew.
        let words = |excerpt: &SourceExcerpt| -> HashSet<String> {
            excerpt
                .text
                .lines()
                .filter(|line| {
                    let line = line.trim_start();
                    !(line.starts_with("//")
                        || line.starts_with("/*")
                        || line.starts_with('*')
                        || (line.starts_with('#') && !line.starts_with("#[")))
                })
                .flat_map(tokenize)
                .collect()
        };
        let mut lines = String::new();
        let mut named = HashSet::new();
        for (index, first) in shown.iter().enumerate() {
            let Some(name) = first.symbol.as_ref().map(|s| s.name.as_str()) else {
                continue;
            };
            if !named.insert(name) {
                continue;
            }
            let own = words(first);
            let copies: Vec<&&SourceExcerpt> = shown[index + 1..]
                .iter()
                .filter(|other| {
                    other.path != first.path
                        && other.symbol.as_ref().is_some_and(|s| s.name == name)
                        && {
                            let theirs = words(other);
                            let shared = own.intersection(&theirs).count() as f64;
                            shared / (own.len().max(theirs.len()).max(1) as f64) >= COPY_SIMILARITY
                        }
                })
                .collect();
            if copies.is_empty() {
                continue;
            }
            let places = std::iter::once(*first)
                .chain(copies.into_iter().copied())
                .map(|e| {
                    format!(
                        "{}:{}",
                        e.path,
                        e.symbol.as_ref().map_or(e.start_line, |s| s.line)
                    )
                })
                .collect::<Vec<_>>();
            lines.push_str(&format!(
                "`{name}` is defined in {} shown files with nearly the same code: {}.\n\n",
                places.len(),
                places.join(", ")
            ));
        }
        lines
    }

    fn prune_related(&mut self) {
        for related in &mut self.related {
            if let Some(target) = &related.target {
                if !self.results.iter().any(|result| {
                    result.excerpt.path == target.path
                        && (result.excerpt.start_line..=result.excerpt.end_line)
                            .contains(&target.line)
                }) {
                    self.truncated = true;
                    self.omitted = true;
                    related.referenced_from.clear();
                }
                continue;
            }
            let before = related.referenced_from.len();
            related.referenced_from.retain(|source| {
                self.results.iter().any(|result| {
                    result.excerpt.path == source.path
                        && (related.relation != "possible_rust_helper"
                            || (!result.seen
                                && !related.anchor_proof.is_empty()
                                && related.anchor_proof.iter().all(|(line, text)| {
                                    result.excerpt.shows_exact_line(&line.path, line.line, text)
                                })))
                        && (result.excerpt.start_line..=result.excerpt.end_line)
                            .contains(&source.line)
                })
            });
            let pruned = related.referenced_from.len() != before;
            self.truncated |= pruned;
            self.omitted |= pruned;
        }
        self.related
            .retain(|related| !related.referenced_from.is_empty());
    }

    /// Fit a serialized packet, including escaping and metadata, to a byte budget.
    /// Narrow lower-ranked complete definitions to their focused window, then
    /// drop lower-ranked matches, then related definitions, before shortening
    /// the primary evidence. Only shorten the primary when it cannot fit alone.
    /// Budgets below the empty packet size yield an empty
    /// packet; the caller must reserve at least 44 bytes for that JSON envelope.
    pub fn fit_to_budget(&mut self, max_bytes: usize) {
        while serde_json::to_vec(self)
            .expect("finite scores and strings")
            .len()
            > max_bytes
        {
            self.truncated = true;
            if let Some(result) = self
                .results
                .iter_mut()
                .skip(1)
                .rev()
                .find(|result| result.compact.is_some())
            {
                result.excerpt = result.compact.take().expect("checked above");
                self.prune_related();
            } else if self.results.len() > 1 {
                // A part's best match stays while another can go. When every
                // one is some part's best, the lowest goes, as for one question:
                // shrinking excerpts instead left a small answer's code a few
                // lines long.
                let spare = (1..self.results.len())
                    .rev()
                    .find(|&index| !self.answers_alone(index))
                    .unwrap_or(self.results.len() - 1);
                let place = self.place_of(spare);
                let dropped = self.results.remove(spare);
                self.dropped.push((place, dropped));
                self.omitted = true;
                self.prune_related();
            } else if self
                .related
                .iter()
                .any(|r| r.relation == "possible_rust_helper")
                && self.results.first().is_some_and(|r| r.compact.is_some())
            {
                let primary = &mut self.results[0];
                primary.excerpt = primary.compact.take().expect("checked above");
                self.omitted = true;
                self.prune_related();
            } else if self.related.pop().is_some() {
                // Related definitions are already ordered by query relevance.
                self.omitted = true;
            } else if let Some(primary) = self.results.first_mut() {
                if !primary.excerpt.shrink() {
                    let place = self.place_of(0);
                    self.dropped
                        .extend(self.results.pop().map(|dropped| (place, dropped)));
                    self.omitted = true;
                }
            } else {
                break;
            }
        }
    }

    /// The place the match now at `index` held before any was dropped.
    fn place_of(&self, index: usize) -> usize {
        let mut gone: Vec<usize> = self.dropped.iter().map(|(place, _)| *place).collect();
        gone.sort_unstable();
        gone.into_iter()
            .fold(index, |place, gone| place + usize::from(gone <= place))
    }

    /// Marks the dropped matches whose excerpt `sent` says an earlier answer
    /// showed, as the caller marks the shown ones: put back, such a match is
    /// a stub like them. Returns how many.
    pub fn mark_dropped_seen(&mut self, sent: impl Fn(&SourceExcerpt) -> bool) -> usize {
        let mut marked = 0;
        for (_, dropped) in &mut self.dropped {
            if sent(&dropped.excerpt) {
                dropped.seen = true;
                marked += 1;
            }
        }
        marked
    }

    /// The places of the dropped matches the ranker accepted, in the order
    /// they were merged. A runner-up was rated below the cutoff and a pin is
    /// a name match, not the ranker's choice: neither is put back.
    pub fn dropped_picks(&self) -> Vec<usize> {
        let mut places: Vec<usize> = self
            .dropped
            .iter()
            .filter(|(_, dropped)| !dropped.lower_confidence && !dropped.exact_name)
            .map(|(place, _)| *place)
            .collect();
        places.sort_unstable();
        places
    }

    /// Whether the dropped match of `place` would come back as a stub, three
    /// lines that show none of its code: an earlier answer sent it.
    pub fn dropped_as_stub(&self, place: usize) -> bool {
        self.dropped
            .iter()
            .any(|(held, dropped)| *held == place && dropped.seen)
    }

    /// Shows the dropped match of `place` again: as the fit left it (its
    /// focused window, if it was narrowed before it went), where it stood
    /// among the matches shown. False, and nothing changes, when no match of
    /// that place is dropped, or when an excerpt that grew since (`grow`) now
    /// holds some of its lines: no line is shown twice.
    pub fn put_back(&mut self, place: usize) -> bool {
        let Some(index) = self.dropped.iter().position(|(held, _)| *held == place) else {
            return false;
        };
        let excerpt = &self.dropped[index].1.excerpt;
        if self
            .results
            .iter()
            .any(|shown| overlaps(&shown.excerpt, excerpt))
        {
            return false;
        }
        let (_, back) = self.dropped.remove(index);
        let still_gone = self
            .dropped
            .iter()
            .filter(|(held, _)| *held < place)
            .count();
        self.results.insert(place - still_gone, back);
        true
    }

    /// The lines the match at `index` does not show of its `source`-th ranked
    /// chunk, in the order to add them: outward from the excerpt, two below
    /// for one above as `excerpt` grows a window; for an abridged definition,
    /// its omitted lines from the top. A line another match shows is left to
    /// it and ends a plain excerpt's growth on that side. `None` when the
    /// match came from no such chunk.
    pub fn spare_lines(&self, index: usize, source: usize) -> Option<Vec<(usize, String)>> {
        let result = self.results.get(index)?;
        let chunk = result.sources.get(source)?;
        let excerpt = &result.excerpt;
        let mut lines = Vec::new();
        let omitted: usize = excerpt.omitted.iter().map(|(from, to)| to + 1 - from).sum();
        // A stub shows no source, and text that is not one line per line
        // number cannot be added to.
        if result.seen
            || chunk.path != excerpt.path
            || excerpt.text.split('\n').count() + omitted != excerpt.lines()
        {
            return Some(lines);
        }
        let elsewhere = |number: usize| {
            self.results.iter().enumerate().any(|(other, result)| {
                other != index && !result.seen && result.excerpt.shows(&chunk.path, number)
            })
        };
        let line = |number: usize| {
            let text = chunk.text.split('\n').nth(number - chunk.start_line)?;
            Some((number, text.to_owned()))
        };
        if omitted > 0 {
            let inside =
                chunk.start_line.max(excerpt.start_line)..=chunk.end_line.min(excerpt.end_line);
            lines.extend(
                inside
                    .filter(|&number| {
                        !excerpt.shows(&chunk.path, number)
                            && !elsewhere(number)
                            && !self
                                .related
                                .iter()
                                .any(|related| related.excerpt.shows(&chunk.path, number))
                    })
                    .filter_map(line),
            );
            return Some(lines);
        }
        // Chunks tile a file: one that does not touch the excerpt would leave
        // a gap between them.
        if chunk.start_line > excerpt.end_line + 1 || chunk.end_line + 1 < excerpt.start_line {
            return Some(lines);
        }
        // One side's lines, nearest first, in steps of a line. A related
        // definition in the way is one step, all of it: `grow` then drops it
        // as shown twice. One the chunk does not hold whole ends the side.
        let side = |numbers: &mut dyn Iterator<Item = usize>, last: fn(&SourceExcerpt) -> usize| {
            let mut steps: Vec<Vec<usize>> = Vec::new();
            let mut crossing = Vec::new();
            for number in numbers {
                if elsewhere(number) {
                    break;
                }
                let related = self
                    .related
                    .iter()
                    .map(|related| &related.excerpt)
                    .find(|related| related.shows(&chunk.path, number));
                match related {
                    Some(related)
                        if related.start_line < chunk.start_line
                            || related.end_line > chunk.end_line =>
                    {
                        break;
                    }
                    Some(related) => {
                        crossing.push(number);
                        if number == last(related) {
                            steps.push(std::mem::take(&mut crossing));
                        }
                    }
                    None => steps.push(vec![number]),
                }
            }
            steps.into_iter()
        };
        let mut below = side(&mut (excerpt.end_line + 1..=chunk.end_line), |related| {
            related.end_line
        });
        let mut above = side(
            &mut (chunk.start_line..excerpt.start_line).rev(),
            |related| related.start_line,
        );
        let (mut next_below, mut next_above) = (below.next(), above.next());
        let mut turn = 0;
        loop {
            let take_below = next_below.is_some() && (turn % 3 != 2 || next_above.is_none());
            let next = if take_below {
                &mut next_below
            } else {
                &mut next_above
            };
            let Some(step) = next.take() else {
                break;
            };
            *next = if take_below {
                below.next()
            } else {
                above.next()
            };
            lines.extend(step.into_iter().filter_map(line));
            turn += 1;
        }
        Some(lines)
    }

    /// Adds `lines` (a start of `spare_lines`) to the match at `index`. A
    /// plain excerpt that grew is no longer one definition from its first
    /// line to its last, so it stops claiming to be; an abridged definition
    /// keeps its claim and omits less. A related definition the excerpt now
    /// holds whole is dropped. False while it holds one in part: those lines
    /// are then shown twice, which adding further lines can resolve.
    pub fn grow(&mut self, index: usize, lines: &[(usize, String)]) -> bool {
        let Self {
            results,
            related,
            truncated,
            ..
        } = self;
        let Some(result) = results.get_mut(index) else {
            return true;
        };
        let excerpt = &mut result.excerpt;
        if !lines.is_empty() {
            let abridged = !excerpt.omitted.is_empty();
            let mut kept: BTreeMap<usize, &str> = (excerpt.start_line..=excerpt.end_line)
                .filter(|number| {
                    !excerpt
                        .omitted
                        .iter()
                        .any(|(from, to)| (*from..=*to).contains(number))
                })
                .zip(excerpt.text.split('\n'))
                .collect();
            for (number, line) in lines {
                kept.entry(*number).or_insert(line.as_str());
            }
            let numbers: Vec<usize> = kept.keys().copied().collect();
            let text = kept.into_values().collect::<Vec<_>>().join("\n");
            excerpt.text = text;
            excerpt.start_line = numbers[0];
            excerpt.end_line = numbers[numbers.len() - 1];
            excerpt.omitted = numbers
                .windows(2)
                .filter(|pair| pair[1] > pair[0] + 1)
                .map(|pair| (pair[0] + 1, pair[1] - 1))
                .collect();
            if abridged {
                excerpt.outline &= !excerpt.omitted.is_empty();
            } else {
                excerpt.whole_file = excerpt.omitted.is_empty()
                    && excerpt.start_line == 1
                    && result.file_end == Some(excerpt.end_line);
                excerpt.truncated = !excerpt.whole_file;
                excerpt.definition_complete = false;
                excerpt.definitions = 0;
                *truncated |= excerpt.truncated;
            }
        }
        let excerpt = &results[index].excerpt;
        let held = |related: &RelatedDefinition| {
            let (path, lines) = (
                &related.excerpt.path,
                related.excerpt.start_line..=related.excerpt.end_line,
            );
            (
                lines.clone().all(|number| excerpt.shows(path, number)),
                lines.clone().any(|number| excerpt.shows(path, number)),
            )
        };
        related.retain(|related| !held(related).0);
        !related.iter().any(|related| held(related).1)
    }
}

/// Expand up to three ranked winners and attach at most two lexical definition
/// candidates. All evidence comes from `corpus`; no reads or model calls occur.
pub fn build_packet(corpus: &[Chunk], winners: &[(Chunk, f64)], question: &str) -> ContextPacket {
    build_packet_inner(corpus, winners, &[], &[], question, None)
}

/// Use syntax facts from the same captured workspace snapshot as `corpus`.
/// No filesystem reads or model calls occur during expansion.
pub fn build_packet_with_navigation(
    corpus: &[Chunk],
    winners: &[(Chunk, f64)],
    question: &str,
    navigation: &NavigationIndex,
) -> ContextPacket {
    build_packet_inner(corpus, winners, &[], &[], question, Some(navigation))
}

/// As `build_packet_with_runners_up`, also showing `pins`: definitions of
/// names the question used, labelled `exact name match` unless the ranker
/// accepted them itself. A pin alone is an answer.
pub fn build_packet_for_questions(
    corpus: &[Chunk],
    winners: &[(Chunk, f64)],
    pins: &[(Chunk, f64)],
    runners_up: &[(Chunk, f64)],
    question: &str,
    navigation: &NavigationIndex,
    max_results: usize,
) -> ContextPacket {
    build_packet_limited(
        corpus,
        winners,
        pins,
        runners_up,
        question,
        Some(navigation),
        max_results,
    )
}

#[cfg(test)]
pub fn build_packet_with_pins(
    corpus: &[Chunk],
    winners: &[(Chunk, f64)],
    pins: &[(Chunk, f64)],
    runners_up: &[(Chunk, f64)],
    question: &str,
    navigation: &NavigationIndex,
) -> ContextPacket {
    build_packet_inner(
        corpus,
        winners,
        pins,
        runners_up,
        question,
        Some(navigation),
    )
}

/// As `build_packet_with_navigation`, offering candidates rated just below the
/// relevance cutoff for slots the accepted winners leave free. They appear only
/// while the packet is small, and are labelled as possible matches.
#[cfg(test)]
pub fn build_packet_with_runners_up(
    corpus: &[Chunk],
    winners: &[(Chunk, f64)],
    runners_up: &[(Chunk, f64)],
    question: &str,
    navigation: &NavigationIndex,
) -> ContextPacket {
    build_packet_inner(corpus, winners, &[], runners_up, question, Some(navigation))
}

fn build_packet_inner(
    corpus: &[Chunk],
    winners: &[(Chunk, f64)],
    pins: &[(Chunk, f64)],
    runners_up: &[(Chunk, f64)],
    question: &str,
    navigation: Option<&NavigationIndex>,
) -> ContextPacket {
    build_packet_limited(
        corpus,
        winners,
        pins,
        runners_up,
        question,
        navigation,
        RESULT_LIMIT,
    )
}

/// As `build_packet_inner`, with the number of excerpts a call may show: a
/// call that asked several questions gets room for each of them.
#[allow(clippy::too_many_arguments)]
fn build_packet_limited(
    corpus: &[Chunk],
    winners: &[(Chunk, f64)],
    pins: &[(Chunk, f64)],
    runners_up: &[(Chunk, f64)],
    question: &str,
    navigation: Option<&NavigationIndex>,
    max_results: usize,
) -> ContextPacket {
    let mut packet = ContextPacket {
        results: vec![],
        related: vec![],
        truncated: false,
        omitted: false,
        dropped: vec![],
    };
    // Nothing accepted is an answer in itself; runners-up only accompany a
    // match. A pinned definition of a name the question used stands alone.
    if winners.is_empty() && pins.is_empty() {
        return packet;
    }
    let mut by_path: BTreeMap<&str, Vec<&Chunk>> = BTreeMap::new();
    for chunk in corpus {
        by_path.entry(&chunk.path).or_default().push(chunk);
    }
    let asked = Asked::new(question);
    let terms = &asked.terms;
    let mut snapshots = HashMap::new();
    // The ranker's first choice leads; the pins come before its second and
    // third, so the budget drops those first; runners-up come last.
    let pins = pins.iter().filter(|(pin, _)| {
        !winners.iter().any(|(winner, _)| {
            winner.path == pin.path
                && winner.start_line <= pin.end_line
                && pin.start_line <= winner.end_line
        })
    });
    let ranked = winners
        .iter()
        .take(1)
        .map(|winner| (winner, false, false))
        .chain(pins.map(|pin| (pin, false, true)))
        .chain(winners.iter().skip(1).map(|winner| (winner, false, false)))
        .chain(runners_up.iter().map(|runner_up| (runner_up, true, false)));
    for ((chunk, score), lower_confidence, exact_name) in ranked {
        if packet.results.len() == max_results {
            // Further accepted matches are named by path after the excerpts;
            // nothing was cut for size.
            packet.truncated |= !lower_confidence;
            break;
        }
        if lower_confidence
            && serde_json::to_vec(&packet)
                .map_or(true, |bytes| bytes.len() >= RUNNER_UP_BELOW_BYTES)
        {
            break;
        }
        let Some(chunks) = by_path.get(chunk.path.as_str()) else {
            packet.truncated = true;
            packet.omitted = true;
            continue;
        };
        let snapshot = snapshots
            .entry(chunk.path.as_str())
            .or_insert_with(|| Snapshot::with_navigation(&chunk.path, chunks, navigation));
        let candidate = Candidate {
            chunk,
            score: *score,
            lower_confidence,
            exact_name,
            snapshot,
            asked: &asked,
            navigation,
        };
        place_ranked(&mut packet, &candidate);
    }
    if let Some(navigation) = navigation {
        attach_navigation(&mut packet, &by_path, navigation, question);
    }
    let (references, name_order) = collect_references(&packet, &snapshots, navigation, terms);
    let mut matcher = related::Matcher::new();
    let wanted_names = references
        .values()
        .flatten()
        .filter_map(|reference| {
            matcher.definition_name(reference, &snapshots[reference.source.path.as_str()])
        })
        .collect::<HashSet<_>>();
    let mut definitions: BTreeMap<String, Vec<(String, Declaration)>> = BTreeMap::new();
    if !references.is_empty() {
        definitions = definitions_named(corpus, &wanted_names, &by_path, &mut snapshots);
    }
    add_lexical_definitions(
        &mut packet,
        name_order,
        &references,
        &definitions,
        &mut matcher,
        &snapshots,
    );
    packet.truncated |= packet.results.iter().any(|r| r.excerpt.truncated)
        || packet.related.iter().any(|r| r.excerpt.truncated);
    packet.fit_to_budget(PACKET_MAX_BYTES);
    packet
}

/// One ranked chunk on its way into the packet: the chunk, how it was ranked,
/// and the file snapshot and question it is read against.
struct Candidate<'a, 's> {
    chunk: &'s Chunk,
    score: f64,
    lower_confidence: bool,
    exact_name: bool,
    snapshot: &'s Snapshot<'a>,
    asked: &'s Asked,
    navigation: Option<&'s NavigationIndex>,
}

/// What `place_ranked` works out about a candidate before choosing its
/// excerpt: the focus line, its place in the packet and how much may show.
struct Placement {
    focus: usize,
    primary: bool,
    whole: usize,
    proven: bool,
    file_end: Option<usize>,
}

/// Adds one ranked chunk to the packet's results: as an abridged long
/// definition, or else as a window (`place_window`). A chunk that does not
/// match its file's snapshot is counted as omitted.
fn place_ranked(packet: &mut ContextPacket, candidate: &Candidate<'_, '_>) {
    let &Candidate {
        chunk,
        lower_confidence,
        exact_name,
        snapshot,
        navigation,
        ..
    } = candidate;
    // A caller-provided winner must actually match the source snapshot.
    if differs_from_snapshot(chunk, snapshot) {
        packet.truncated = true;
        packet.omitted = true;
        return;
    }
    let focus = ranked_focus(candidate);
    let primary = packet.results.is_empty();
    // Only a chunk the ranker accepted is worth showing more of: a pin is
    // its own definition and a runner-up was rated below the cutoff.
    let sources = if lower_confidence || exact_name {
        Vec::new()
    } else {
        vec![chunk.clone()]
    };
    let file_end = snapshot
        .lines
        .last_key_value()
        .map(|(last, _)| *last)
        .filter(|last| snapshot.lines.len() == *last);
    // A runner-up earns a focused window, not a long implementation.
    let whole = if lower_confidence {
        EXCERPT_LINES
    } else {
        PRIMARY_IMPLEMENTATION_LINES
    };
    let proven = snapshot.containing(focus).is_some_and(|declaration| {
        declaration.complete && declaration.end - declaration.line < whole
    });
    let placement = Placement {
        focus,
        primary,
        whole,
        proven,
        file_end,
    };
    if let Some(declaration) = long_definition(candidate, &placement)
        && let Some(context) = abridged_excerpt(
            &chunk.path,
            snapshot,
            declaration,
            navigation,
            primary,
            (chunk.start_line, chunk.end_line),
        )
    {
        if packet
            .results
            .iter()
            .any(|r| overlaps(&r.excerpt, &context))
        {
            return;
        }
        let compact = (!primary).then(|| focus_window(candidate, focus)).flatten();
        packet
            .results
            .push(ranked_match(candidate, context, compact, sources, file_end));
        return;
    }
    place_window(packet, candidate, &placement, sources);
}

/// Whether a ranked chunk's lines or text disagree with the snapshot of its
/// file, so that nothing of it can be shown.
fn differs_from_snapshot(chunk: &Chunk, snapshot: &Snapshot<'_>) -> bool {
    chunk.start_line == 0
        || chunk.end_line < chunk.start_line
        || chunk.text.split('\n').count() != chunk.end_line - chunk.start_line + 1
        || chunk
            .text
            .split('\n')
            .enumerate()
            .any(|(i, text)| snapshot.lines.get(&(chunk.start_line + i)) != Some(&text))
}

/// The line of a ranked chunk its excerpt is built around: the line that
/// best matches the question, moved to the definition it belongs to.
fn ranked_focus(candidate: &Candidate<'_, '_>) -> usize {
    let &Candidate {
        chunk,
        exact_name,
        snapshot,
        asked,
        ..
    } = candidate;
    let focus = focus_line(chunk, &asked.terms, snapshot);
    let focus = snapshot
        .documented_declaration(focus, chunk.end_line)
        .unwrap_or(focus);
    // A pin is its own definition; a ranked section may hold several.
    if exact_name {
        focus
    } else {
        section_focus(chunk, snapshot, asked, focus).unwrap_or(focus)
    }
}

/// The complete definition a first or pinned candidate sits in, when it is
/// too long to show whole.
fn long_definition<'s>(
    candidate: &Candidate<'_, 's>,
    placement: &Placement,
) -> Option<&'s Declaration> {
    let &Candidate {
        chunk,
        exact_name,
        snapshot,
        ..
    } = candidate;
    let &Placement {
        focus,
        primary,
        whole,
        ..
    } = placement;
    // A complete definition too long to show whole is abridged rather than
    // windowed: its signature, the start of its body and its end; for a
    // class, its header and one line per member. A pin is its own span.
    (primary || exact_name)
        .then(|| {
            if exact_name {
                snapshot
                    .declarations
                    .iter()
                    .find(|d| d.line == chunk.start_line && d.end == chunk.end_line)
            } else {
                snapshot.containing(focus)
            }
        })
        .flatten()
        .filter(|d| d.complete && d.end - d.line >= whole)
}

/// Adds a ranked chunk as a window of source around its focus line. A window
/// that overlaps an excerpt already shown widens that excerpt (accepted
/// matches only) instead of taking a slot.
fn place_window(
    packet: &mut ContextPacket,
    candidate: &Candidate<'_, '_>,
    placement: &Placement,
    sources: Vec<Chunk>,
) {
    let &Candidate {
        chunk,
        lower_confidence,
        exact_name,
        snapshot,
        asked,
        ..
    } = candidate;
    let &Placement {
        focus,
        primary,
        whole,
        proven,
        file_end,
    } = placement;
    let (limit, preserve_range) = if proven {
        (whole, false)
    } else if (primary || exact_name)
        && !lower_confidence
        && language(&chunk.path) != Language::Other
        && chunk.end_line - chunk.start_line < PRIMARY_IMPLEMENTATION_LINES
    {
        // A pinned chunk is the definition's own span: keep all of it.
        (
            EXCERPT_LINES.max(chunk.end_line - chunk.start_line + 1),
            true,
        )
    } else {
        (EXCERPT_LINES, false)
    };
    let Some(mut context) = excerpt(
        &chunk.path,
        snapshot,
        focus,
        (chunk.start_line, chunk.end_line),
        limit,
        preserve_range,
        asked,
    ) else {
        return;
    };
    // Keeping the primary ranked interval must not discard the focus
    // window it would receive in second place. Preserve both, bounded by
    // contiguous source and the existing implementation/response caps.
    // Exact-name pins retain their separate definition-only semantics.
    if primary
        && preserve_range
        && !exact_name
        && let Some(window) = focus_window(candidate, focus)
    {
        context.widen(&window, snapshot);
    }
    if let Some(shown) = packet
        .results
        .iter_mut()
        .find(|r| overlaps(&r.excerpt, &context))
    {
        // An accepted match beside a narrower excerpt widens it. Dropped,
        // the lines only it held were lost: httpx's `MultiDecoder.__init__`
        // went missing beside its `decode` while a weaker match took the slot.
        if !lower_confidence {
            shown.excerpt.widen(&context, snapshot);
            shown.sources.extend(sources);
        }
        return;
    }
    let compact = (!primary && proven)
        .then(|| focus_window(candidate, focus))
        .flatten()
        .filter(|window| {
            (window.start_line, window.end_line) != (context.start_line, context.end_line)
        });
    packet
        .results
        .push(ranked_match(candidate, context, compact, sources, file_end));
}

/// The plain window around a candidate's focus line: what the candidate
/// would be shown as when it has no claim to more room.
fn focus_window(candidate: &Candidate<'_, '_>, focus: usize) -> Option<SourceExcerpt> {
    let chunk = candidate.chunk;
    excerpt(
        &chunk.path,
        candidate.snapshot,
        focus,
        (chunk.start_line, chunk.end_line),
        EXCERPT_LINES,
        false,
        candidate.asked,
    )
}

/// The packet entry for a candidate shown as `context`.
fn ranked_match(
    candidate: &Candidate<'_, '_>,
    context: SourceExcerpt,
    compact: Option<SourceExcerpt>,
    sources: Vec<Chunk>,
    file_end: Option<usize>,
) -> ContextMatch {
    let score = candidate.score;
    ContextMatch {
        excerpt: context,
        score: if score.is_finite() { score } else { 0.0 },
        lower_confidence: candidate.lower_confidence,
        exact_name: candidate.exact_name,
        tag: None,
        parts: Vec::new(),
        compact,
        sources,
        file_end,
        seen: false,
    }
}

/// Gathers the names the shown excerpts refer to, with up to three places
/// each, and the order in which to look their definitions up.
fn collect_references(
    packet: &ContextPacket,
    snapshots: &HashMap<&str, Snapshot<'_>>,
    navigation: Option<&NavigationIndex>,
    terms: &HashSet<String>,
) -> (BTreeMap<String, Vec<related::Reference>>, Vec<String>) {
    // Prefer names that occur in the question, then their order of appearance
    // in the ranked evidence. Keep the amount of expansion work bounded.
    let mut references: BTreeMap<String, Vec<related::Reference>> = BTreeMap::new();
    let mut name_order = Vec::new();
    for result in &packet.results {
        if language(&result.excerpt.path) == Language::Other
            || navigation.is_some_and(|index| index.is_parsed(&result.excerpt.path))
        {
            continue;
        }
        let snapshot = &snapshots[result.excerpt.path.as_str()];
        for reference in related::references(snapshot, &result.excerpt) {
            if !references.contains_key(&reference.name) {
                if name_order.len() == 32 {
                    continue;
                }
                name_order.push(reference.name.clone());
            }
            let locations = references.entry(reference.name.clone()).or_default();
            if locations.len() < 3 {
                locations.push(reference);
            }
        }
    }
    name_order.sort_by_key(|name| {
        std::cmp::Reverse(tokenize(name).iter().filter(|t| terms.contains(*t)).count())
    });
    (references, name_order)
}

/// Finds, in every file of the corpus, the declarations whose name is one of
/// `wanted_names`, taking a snapshot of each file that may hold one.
fn definitions_named<'a>(
    corpus: &'a [Chunk],
    wanted_names: &HashSet<String>,
    by_path: &BTreeMap<&'a str, Vec<&'a Chunk>>,
    snapshots: &mut HashMap<&'a str, Snapshot<'a>>,
) -> BTreeMap<String, Vec<(String, Declaration)>> {
    let mut definitions: BTreeMap<String, Vec<(String, Declaration)>> = BTreeMap::new();
    // A snapshot's records list each file's candidate names and the names of
    // its declarations, so the files to look at are known without reading
    // any text. A name that is not a plain identifier is never among them.
    let plain = |name: &&str| {
        !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    };
    let defining: Option<HashMap<&str, bool>> = crate::search::chunks_defining_any(
        corpus,
        wanted_names.iter().map(String::as_str).filter(plain),
    )
    .map(|runs| {
        runs.iter()
            .map(|(run, declares)| (run[0].path.as_str(), *declares))
            .collect()
    });
    for (&path, chunks) in by_path {
        let defines = match &defining {
            // A file with a candidate but no declaration of a wanted name
            // has nothing to add, unless the snapshot already taken of it
            // knows declarations that a plain reading does not.
            Some(defining) => defining
                .get(path)
                .is_some_and(|declares| *declares || snapshots.contains_key(path)),
            // No records: read in passing. Only a file that may define a
            // wanted name keeps its text, in the snapshot taken of it below.
            None => crate::search::passing_texts(chunks.iter().copied())
                .iter()
                .any(|(_, text)| {
                    candidate_names(path, text).any(|name| wanted_names.contains(name))
                }),
        };
        if !defines {
            continue;
        }
        let snapshot = snapshots
            .entry(path)
            .or_insert_with(|| Snapshot::new(path, chunks));
        for declaration in &snapshot.declarations {
            if wanted_names.contains(&declaration.name) {
                definitions
                    .entry(declaration.name.clone())
                    .or_default()
                    .push((path.into(), declaration.clone()));
            }
        }
    }
    definitions
}

/// Adds to the packet's related definitions, name by name in `name_order`,
/// the definition each reference resolves to, until the limit is reached.
fn add_lexical_definitions(
    packet: &mut ContextPacket,
    name_order: Vec<String>,
    references: &BTreeMap<String, Vec<related::Reference>>,
    definitions: &BTreeMap<String, Vec<(String, Declaration)>>,
    matcher: &mut related::Matcher,
    snapshots: &HashMap<&str, Snapshot<'_>>,
) {
    for name in name_order {
        let mut selected: BTreeMap<(String, usize), (Declaration, Vec<SourceLocation>)> =
            BTreeMap::new();
        for reference in &references[&name] {
            let Some(target_name) =
                matcher.definition_name(reference, &snapshots[reference.source.path.as_str()])
            else {
                continue;
            };
            let Some(candidates) = definitions.get(&target_name) else {
                continue;
            };
            if let Some((path, declaration)) = matcher.select(reference, candidates, snapshots) {
                let (_, sources) = selected
                    .entry((path.clone(), declaration.line))
                    .or_insert_with(|| (declaration.clone(), vec![]));
                if !sources.iter().any(|source| {
                    source.path == reference.source.path && source.line == reference.source.line
                }) {
                    sources.push(reference.source.clone());
                }
            }
        }
        for ((path, _), (declaration, sources)) in selected {
            if packet.related.len() == RELATED_LIMIT {
                break;
            }
            let snapshot = &snapshots[path.as_str()];
            let Some(context) = excerpt(
                &path,
                snapshot,
                declaration.line,
                (declaration.line, declaration.end),
                RELATED_LINES,
                false,
                &Asked::nothing(),
            ) else {
                continue;
            };
            if packet
                .results
                .iter()
                .any(|r| overlaps(&r.excerpt, &context))
                || packet
                    .related
                    .iter()
                    .any(|r| overlaps(&r.excerpt, &context))
            {
                continue;
            }
            packet.related.push(RelatedDefinition {
                excerpt: context,
                relation: "lexical_definition",
                ambiguous: false,
                candidate_count: 1,
                referenced_from: sources,
                target: None,
                anchor_proof: vec![],
            });
        }
        if packet.related.len() == RELATED_LIMIT {
            break;
        }
    }
}

fn attach_navigation(
    packet: &mut ContextPacket,
    by_path: &BTreeMap<&str, Vec<&Chunk>>,
    navigation: &NavigationIndex,
    question: &str,
) {
    for result in &packet.results {
        if packet.related.len() >= RELATED_LIMIT {
            break;
        }
        for candidate in navigation.related(
            &result.excerpt.path,
            result.excerpt.start_line,
            result.excerpt.end_line,
            question,
            RELATED_LIMIT * 4,
        ) {
            if packet.related.len() >= RELATED_LIMIT {
                break;
            }
            let Some(chunks) = by_path.get(candidate.path.as_str()) else {
                continue;
            };
            let snapshot = Snapshot::with_navigation(&candidate.path, chunks, Some(navigation));
            if candidate.start_line == 0
                || candidate.end_line < candidate.start_line
                || !(candidate.start_line..=candidate.end_line)
                    .all(|line| snapshot.lines.contains_key(&line))
            {
                continue;
            }
            let caller = candidate.relation == Relation::Caller;
            let focus = if caller {
                candidate.reference_line
            } else {
                candidate.start_line
            };
            if !(candidate.start_line..=candidate.end_line).contains(&focus) {
                continue;
            }
            let start = if caller {
                focus.saturating_sub(8).max(candidate.start_line)
            } else {
                candidate.start_line
            };
            let end = candidate.end_line.min(start + RELATED_LINES - 1);
            // A definition-chunked file holds only its definitions' lines.
            if !(start..=end).all(|line| snapshot.lines.contains_key(&line)) {
                continue;
            }
            let complete = start == candidate.start_line
                && end == candidate.end_line
                && navigation
                    .definitions(&candidate.path)
                    .iter()
                    .any(|d| d.complete && d.start_line == start && d.end_line == end);
            let whole_file = snapshot.covers_whole_file(start, end);
            let context = SourceExcerpt {
                path: candidate.path.clone(),
                start_line: start,
                end_line: end,
                text: (start..=end)
                    .map(|line| snapshot.lines[&line])
                    .collect::<Vec<_>>()
                    .join("\n"),
                symbol: None,
                truncated: !complete && !whole_file,
                whole_file,
                definition_complete: complete,
                definitions: usize::from(complete),
                focus_line: focus,
                omitted: vec![],
                outline: false,
            };
            if packet
                .results
                .iter()
                .any(|r| overlaps(&r.excerpt, &context))
                || packet
                    .related
                    .iter()
                    .any(|r| overlaps(&r.excerpt, &context))
            {
                continue;
            }
            let anchor = if caller {
                candidate.target_line
            } else {
                candidate.reference_line
            };
            let anchor_path = if caller {
                &candidate.target_path
            } else {
                &candidate.reference_path
            };
            if anchor_path != &result.excerpt.path
                || !(result.excerpt.start_line..=result.excerpt.end_line).contains(&anchor)
            {
                continue;
            }
            packet.related.push(RelatedDefinition {
                excerpt: context,
                relation: if caller {
                    "resolved_caller"
                } else {
                    "resolved_definition"
                },
                ambiguous: false,
                candidate_count: 1,
                referenced_from: vec![SourceLocation {
                    path: candidate.reference_path,
                    line: candidate.reference_line,
                }],
                target: caller.then_some(SourceLocation {
                    path: candidate.target_path,
                    line: candidate.target_line,
                }),
                anchor_proof: vec![],
            });
        }
    }
}

#[cfg(test)]
#[path = "context_tests.rs"]
mod tests;
