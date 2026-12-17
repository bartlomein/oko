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
        // A caller-provided winner must actually match the source snapshot.
        if chunk.start_line == 0
            || chunk.end_line < chunk.start_line
            || chunk.text.split('\n').count() != chunk.end_line - chunk.start_line + 1
            || chunk
                .text
                .split('\n')
                .enumerate()
                .any(|(i, text)| snapshot.lines.get(&(chunk.start_line + i)) != Some(&text))
        {
            packet.truncated = true;
            packet.omitted = true;
            continue;
        }
        let focus = focus_line(chunk, terms, snapshot);
        let focus = snapshot
            .documented_declaration(focus, chunk.end_line)
            .unwrap_or(focus);
        // A pin is its own definition; a ranked section may hold several.
        let focus = if exact_name {
            focus
        } else {
            section_focus(chunk, snapshot, &asked, focus).unwrap_or(focus)
        };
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
        // A complete definition too long to show whole is abridged rather than
        // windowed: its signature, the start of its body and its end; for a
        // class, its header and one line per member. A pin is its own span.
        let long_definition = (primary || exact_name)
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
            .filter(|d| d.complete && d.end - d.line >= whole);
        if let Some(declaration) = long_definition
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
                continue;
            }
            let compact = (!primary)
                .then(|| {
                    excerpt(
                        &chunk.path,
                        snapshot,
                        focus,
                        (chunk.start_line, chunk.end_line),
                        EXCERPT_LINES,
                        false,
                        &asked,
                    )
                })
                .flatten();
            packet.results.push(ContextMatch {
                excerpt: context,
                score: if score.is_finite() { *score } else { 0.0 },
                lower_confidence,
                exact_name,
                tag: None,
                parts: Vec::new(),
                compact,
                sources,
                file_end,
                seen: false,
            });
            continue;
        }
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
            &asked,
        ) else {
            continue;
        };
        // Keeping the primary ranked interval must not discard the focus
        // window it would receive in second place. Preserve both, bounded by
        // contiguous source and the existing implementation/response caps.
        // Exact-name pins retain their separate definition-only semantics.
        if primary
            && preserve_range
            && !exact_name
            && let Some(window) = excerpt(
                &chunk.path,
                snapshot,
                focus,
                (chunk.start_line, chunk.end_line),
                EXCERPT_LINES,
                false,
                &asked,
            )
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
            continue;
        }
        let compact = (!primary && proven)
            .then(|| {
                excerpt(
                    &chunk.path,
                    snapshot,
                    focus,
                    (chunk.start_line, chunk.end_line),
                    EXCERPT_LINES,
                    false,
                    &asked,
                )
            })
            .flatten()
            .filter(|window| {
                (window.start_line, window.end_line) != (context.start_line, context.end_line)
            });
        packet.results.push(ContextMatch {
            excerpt: context,
            score: if score.is_finite() { *score } else { 0.0 },
            lower_confidence,
            exact_name,
            tag: None,
            parts: Vec::new(),
            compact,
            sources,
            file_end,
            seen: false,
        });
    }
    if let Some(navigation) = navigation {
        attach_navigation(&mut packet, &by_path, navigation, question);
    }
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
        for (&path, chunks) in &by_path {
            let typed = matches!(
                path.rsplit('.').next(),
                Some("java" | "cs" | "c" | "h" | "cc" | "cpp" | "hpp")
            );
            // Cheap declaration-only prefilter. Comments and string literals
            // can overmatch here; the full snapshot lexer validates candidates.
            let has_definition = |chunk: &&Chunk| {
                let named = |capture: regex::Captures<'_>| {
                    capture
                        .iter()
                        .skip(1)
                        .flatten()
                        .any(|name| wanted_names.contains(name.as_str()))
                };
                patterns()
                    .candidate_declaration
                    .captures_iter(&chunk.text)
                    .any(named)
                    || (typed
                        && patterns()
                            .candidate_typed
                            .captures_iter(&chunk.text)
                            .any(named))
            };
            if language(path) == Language::Other || !chunks.iter().any(has_definition) {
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
    }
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
            if let Some((path, declaration)) = matcher.select(reference, candidates, &snapshots) {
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
    packet.truncated |= packet.results.iter().any(|r| r.excerpt.truncated)
        || packet.related.iter().any(|r| r.excerpt.truncated);
    packet.fit_to_budget(PACKET_MAX_BYTES);
    packet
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
mod tests {
    use super::*;
    use crate::search::chunk_text;

    fn packet(path: &str, source: &str, question: &str) -> ContextPacket {
        let corpus = chunk_text(path, source);
        build_packet(&corpus, &[(corpus[0].clone(), 0.9)], question)
    }
    #[test]
    fn promoting_ranked_chunk_preserves_callback_focus_window() {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/converter/converter.js"
        ))
        .replace("\r\n", "\n");
        let lines: Vec<_> = source.lines().collect();
        let chunk = |a: usize, b: usize| Chunk {
            path: "tools/converter.js".into(),
            start_line: a,
            end_line: b,
            text: lines[a - 1..b].join("\n"),
            lexical_score: 0.0,
        };
        let unrelated = Chunk {
            path: "other.js".into(),
            start_line: 1,
            end_line: 1,
            text: "const other = 42;".into(),
            lexical_score: 0.0,
        };
        let corpus = vec![
            chunk(1, 52),
            chunk(53, 118),
            chunk(119, lines.len()),
            unrelated.clone(),
        ];
        let mut preparer = crate::navigation::NavigationPreparer::default();
        let facts = preparer.prepare("tools/converter.js", &source);
        let nav = NavigationIndex::new([("tools/converter.js", &facts)]);
        let question = "Looking at the mp-alipay package, the triggerEvent calls from our components have turned into guarded props.onXxx callbacks. I want to tweak how that conversion works but can't find it. Where does the build rewrite those calls?";
        for winners in [
            vec![(chunk(53, 118), 0.99), (unrelated.clone(), 0.98)],
            vec![(unrelated.clone(), 0.99), (chunk(53, 118), 0.98)],
        ] {
            let packet = build_packet_with_navigation(&corpus, &winners, question, &nav);
            let shown = &packet
                .results
                .iter()
                .find(|r| r.excerpt.path == "tools/converter.js")
                .unwrap()
                .excerpt;
            assert!(
                shown.start_line <= 117 && shown.end_line >= 121,
                "{}-{}",
                shown.start_line,
                shown.end_line
            );
            assert!(shown.text.contains("return `${method}&&${method}(`"));
            assert_eq!(
                shown.text,
                lines[shown.start_line - 1..shown.end_line].join("\n")
            );
            // Expansion is bounded; it does not swallow the remaining file.
            assert!(
                shown.end_line <= 130,
                "{}-{}",
                shown.start_line,
                shown.end_line
            );
            assert!(shown.lines() <= PRIMARY_IMPLEMENTATION_LINES);
            let mut fitted = packet.clone();
            fitted.fit_to_budget(3000);
            assert!(serde_json::to_vec(&fitted).unwrap().len() <= 3000);
            if winners[0].0.path == "tools/converter.js" {
                assert!(
                    fitted
                        .results
                        .iter()
                        .any(|r| r.excerpt.shows("tools/converter.js", 117))
                );
            }
        }
    }

    #[test]
    fn promoting_complete_function_does_not_pull_unrelated_neighbor() {
        let source =
            "function wanted() {\n  return 7;\n}\n\nfunction unrelated() {\n  return 99;\n}";
        let corpus = chunk_text("functions.js", source);
        let mut preparer = crate::navigation::NavigationPreparer::default();
        let facts = preparer.prepare("functions.js", source);
        let nav = NavigationIndex::new([("functions.js", &facts)]);
        let packet =
            build_packet_with_navigation(&corpus, &[(corpus[0].clone(), 0.99)], "wanted", &nav);
        let shown = &packet.results[0].excerpt;
        assert!(shown.text.contains("return 7"));
        assert!(!shown.text.contains("return 99"));
        assert!(shown.definition_complete);
    }

    #[test]
    fn diagnostic_snapshot_retains_private_fitting_state_without_changing_response() {
        let mut packet = packet("worker.rs", "fn work() {\n    perform();\n}\n", "work");
        let result = &mut packet.results[0];
        result.excerpt.focus_line = 2;
        result.parts = vec![0, 2];
        result.compact = Some(result.excerpt.clone());
        result.file_end = Some(3);
        result.seen = true;
        let sources = result.sources.clone();
        packet.dropped = vec![(4, result.clone())];
        packet.omitted = true;
        packet.related.push(RelatedDefinition {
            excerpt: result.excerpt.clone(),
            relation: "resolved_definition",
            ambiguous: false,
            candidate_count: 1,
            referenced_from: vec![SourceLocation {
                path: "worker.rs".into(),
                line: 2,
            }],
            target: None,
            anchor_proof: vec![],
        });
        let response_before = serde_json::to_value(&packet).unwrap();
        let text_before = packet.render_text();
        let snapshot = packet.diagnostic_snapshot();
        assert_eq!(snapshot["results"][0]["focusLine"], 2);
        assert_eq!(snapshot["results"][0]["parts"], serde_json::json!([0, 2]));
        assert_eq!(snapshot["results"][0]["compact"]["focusLine"], 2);
        assert_eq!(
            snapshot["results"][0]["sources"],
            serde_json::json!(sources)
        );
        assert_eq!(snapshot["results"][0]["fileEnd"], 3);
        assert_eq!(snapshot["results"][0]["seen"], true);
        assert_eq!(snapshot["dropped"][0]["position"], 4);
        assert_eq!(snapshot["dropped"][0]["match"], snapshot["results"][0]);
        assert_eq!(snapshot["related"][0]["focusLine"], 2);
        assert_eq!(snapshot["omitted"], true);
        assert!(response_before.get("dropped").is_none());
        assert!(response_before.get("omitted").is_none());
        for key in ["focusLine", "parts", "compact", "sources", "fileEnd"] {
            assert!(response_before["results"][0].get(key).is_none());
        }
        assert_eq!(serde_json::to_value(&packet).unwrap(), response_before);
        assert_eq!(packet.render_text(), text_before);
    }
    #[test]
    fn expands_with_exact_source_lines_and_deduplicates_overlapping_winners() {
        let source = format!(
            "fn process_video() {{\n{}\n}}\n",
            (0..160)
                .map(|n| format!("    step_{n}();"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let corpus = chunk_text("worker.rs", &source);
        let winners = vec![(corpus[1].clone(), 0.9), (corpus[1].clone(), 0.8)];
        let packet = build_packet(&corpus, &winners, "step_140");
        assert_eq!(packet.results.len(), 1);
        let result = &packet.results[0].excerpt;
        assert_eq!(result.symbol.as_ref().unwrap().name, "process_video");
        assert_eq!(result.symbol.as_ref().unwrap().line, 1);
        assert_eq!(
            result.text,
            source
                .lines()
                .skip(result.start_line - 1)
                .take(result.end_line - result.start_line + 1)
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    #[test]
    fn fitting_keeps_each_parts_best_match_and_drops_another_first() {
        let file = |name: &str| {
            let source = format!(
                "fn {name}() {{\n{}\n}}\n",
                (0..30)
                    .map(|n| format!("    step_{name}_{n}();"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            chunk_text(&format!("{name}.rs"), &source)
        };
        let corpus: Vec<Chunk> = ["alpha", "beta", "gamma"]
            .iter()
            .flat_map(|name| file(name))
            .collect();
        let winners: Vec<(Chunk, f64)> = corpus.iter().map(|chunk| (chunk.clone(), 0.9)).collect();
        let mut packet = build_packet(&corpus, &winners, "alpha beta gamma steps");
        assert_eq!(packet.results.len(), 3);
        // `gamma`, last, is a part's best match; `beta` is no part's best.
        packet.mark_parts(|excerpt| match excerpt.path.as_str() {
            "gamma.rs" => vec![2],
            "alpha.rs" => vec![1],
            _ => Vec::new(),
        });
        let two = serde_json::to_vec(&packet).unwrap().len() * 3 / 4;
        packet.fit_to_budget(two);
        let kept: Vec<&str> = packet
            .results
            .iter()
            .map(|r| r.excerpt.path.as_str())
            .collect();
        assert_eq!(kept, ["alpha.rs", "gamma.rs"]);
    }
    #[test]
    fn fitting_never_shrinks_a_parts_best_match_to_make_room_for_another() {
        let file = |name: &str| {
            let source = format!(
                "fn {name}() {{\n{}\n}}\n",
                (0..30)
                    .map(|n| format!("    step_{name}_{n}();"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            chunk_text(&format!("{name}.rs"), &source)
        };
        let corpus: Vec<Chunk> = ["alpha", "beta"]
            .iter()
            .flat_map(|name| file(name))
            .collect();
        let winners: Vec<(Chunk, f64)> = corpus.iter().map(|chunk| (chunk.clone(), 0.9)).collect();
        let mut packet = build_packet(&corpus, &winners, "alpha beta steps");
        packet.mark_parts(|excerpt| vec![usize::from(excerpt.path == "beta.rs")]);
        let lines = packet.results[0].excerpt.lines();
        let one = serde_json::to_vec(&packet).unwrap().len() * 2 / 3;
        packet.fit_to_budget(one);
        assert_eq!(packet.results.len(), 1);
        assert_eq!(packet.results[0].excerpt.lines(), lines);
    }
    #[test]
    fn an_accepted_match_overlapping_a_shown_excerpt_widens_it() {
        let source = "class ZstdDecoder(ContentDecoder):\n    def flush(self) -> bytes:\n        if not self.seen_data:\n            return b\"\"\n        return bytes(self.decompressor.flush())\n\n\nclass MultiDecoder(ContentDecoder):\n    \"\"\"\n    Handle the case where multiple encodings have been applied.\n    \"\"\"\n\n    def __init__(self, children: typing.Sequence[ContentDecoder]) -> None:\n        # Note that we reverse the order for decoding.\n        self.children = list(reversed(children))\n\n    def decode(self, data: bytes) -> bytes:\n        for child in self.children:\n            data = child.decode(data)\n        return data\n\n    def flush(self) -> bytes:\n        data = b\"\"\n        for child in self.children:\n            data = child.decode(data) + child.flush()\n        return data\n";
        let corpus = chunk_text("decoders.py", source);
        let lines: Vec<&str> = source.lines().collect();
        // Sections as the ranker judged them: merged short definitions.
        let section = |start: usize, end: usize| Chunk {
            start_line: start,
            end_line: end,
            text: lines[start - 1..end].join("\n"),
            ..corpus[0].clone()
        };
        let winners = vec![(section(17, 26), 0.8), (section(1, 16), 0.77)];
        let packet = build_packet(
            &corpus,
            &winners,
            "how multiple decoders are combined and why decoding runs in reverse order",
        );
        let reversed = 15;
        assert!(
            packet
                .results
                .iter()
                .any(|r| r.excerpt.start_line <= reversed && reversed <= r.excerpt.end_line),
            "{:?}",
            packet
                .results
                .iter()
                .map(|r| (r.excerpt.start_line, r.excerpt.end_line))
                .collect::<Vec<_>>()
        );
        for result in &packet.results {
            let excerpt = &result.excerpt;
            assert_eq!(
                excerpt.text,
                lines[excerpt.start_line - 1..excerpt.end_line].join("\n")
            );
        }
    }
    #[test]
    fn long_signatures_include_the_body_and_stop_at_its_end() {
        for (path, header, parameter, suffix) in [
            (
                "worker.rs",
                "pub fn transform<T>(",
                "    input: [u8; 4],",
                ") where T: Clone {",
            ),
            (
                "worker.ts",
                "export function transform(",
                "    input: number,",
                ") {",
            ),
            ("worker.go", "func transform(", "    input int,", ") {"),
        ] {
            let source = format!(
                "{header}\n{}\n{suffix}\n    produce_output();\n}}\nfn unrelated() {{}}",
                [parameter; 16].join("\n")
            );
            let result = packet(path, &source, "transform");
            let excerpt = &result.results[0].excerpt;
            assert_eq!(excerpt.start_line, 1, "{path}");
            assert_eq!(excerpt.end_line, 20, "{path}");
            assert!(excerpt.text.contains("produce_output();"), "{path}");
            assert!(!excerpt.text.contains("unrelated"), "{path}");
            assert_eq!(excerpt.symbol.as_ref().unwrap().name, "transform");
            assert!(!excerpt.truncated, "{path}");
        }
    }
    #[test]
    fn incomplete_body_returns_context_without_claiming_complete_ownership() {
        let source = "fn transform() {\n    produce_output();\n    another_step();";
        for question in ["transform", "produce_output"] {
            let result = packet("worker.rs", source, question);
            let excerpt = &result.results[0].excerpt;
            assert!(excerpt.text.contains("produce_output();"));
            // The whole file is present, so nothing is missing to reread,
            // but an unclosed body is never a proven definition.
            assert!(excerpt.whole_file);
            assert!(!excerpt.truncated);
            assert!(!excerpt.definition_complete);
            if question == "produce_output" {
                assert!(excerpt.symbol.is_none());
            }
        }
    }
    #[test]
    fn whole_file_without_a_declaration_is_not_reported_as_incomplete() {
        let source = "export const RETRY_BACKOFF = {\n  strategy: 'exponential',\n  initialDelayMilliseconds: 5_000,\n} as const;";
        let result = packet("retry.constant.ts", source, "retry backoff initial delay");
        let excerpt = &result.results[0].excerpt;
        assert_eq!((excerpt.start_line, excerpt.end_line), (1, 4));
        assert!(excerpt.whole_file);
        assert!(!excerpt.truncated);
        assert!(!excerpt.definition_complete);
        assert!(!result.truncated && !result.omitted);
        assert_eq!(
            result.render_text(),
            format!(
                "retry.constant.ts:1-4 (whole file)\n```\n{}\n```\n",
                source
                    .lines()
                    .enumerate()
                    .map(|(index, line)| format!("{}\t{line}", index + 1))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        );
    }
    #[test]
    fn rendered_text_labels_completeness_and_survives_embedded_fences() {
        let source = format!(
            "fn transform() {{\n    // ```\n{}\n}}\nfn unrelated() {{}}",
            ["    step();"; 3].join("\n")
        );
        let text = packet("worker.rs", &source, "transform").render_text();
        assert!(
            text.starts_with("worker.rs:1-6 (complete definition)\n````\n1\tfn transform() {"),
            "{text}"
        );
        assert!(text.ends_with("6\t}\n````\n"), "{text}");
        assert!(!text.contains("score"));
        let long = format!("fn transform() {{\n{}\n}}", ["    step();"; 400].join("\n"));
        let packet = packet("worker.rs", &long, "transform");
        // Too long to show whole, but complete: abridged rather than windowed.
        assert!(!packet.results[0].excerpt.truncated);
        assert_eq!(packet.results[0].excerpt.omitted, [(121, 392)]);
        assert!(
            packet
                .render_text()
                .contains("(complete definition, body abridged)\n")
        );
    }
    #[test]
    fn lower_ranked_definitions_are_whole_and_narrow_before_any_match_is_dropped() {
        let function = |name: &str, marker: &str| {
            let mut lines = vec![format!("fn {name}() {{")];
            lines.extend((0..100).map(|line| format!("    step_{line}();")));
            lines[5] = format!("    {marker}_start();");
            lines[95] = format!("    {marker}_late_decision();");
            lines.push("}".into());
            lines.join("\n")
        };
        let first = function("probe", "probe");
        let second = function("validate", "validate");
        let mut corpus = chunk_text("probe.rs", &first);
        corpus.extend(chunk_text("validate.rs", &second));
        let winners: Vec<_> = ["probe.rs", "validate.rs"]
            .iter()
            .map(|path| {
                let chunk = corpus.iter().find(|chunk| chunk.path == *path).unwrap();
                (chunk.clone(), 0.9)
            })
            .collect();
        let packet = build_packet(&corpus, &winners, "validate start");
        let lower = &packet.results[1].excerpt;
        assert_eq!((lower.start_line, lower.end_line), (1, 102));
        assert!(lower.definition_complete && !lower.truncated);
        assert!(lower.text.contains("validate_late_decision"));
        assert!(!packet.truncated && !packet.omitted);

        // Too small for both definitions, large enough for a focused window.
        let mut fitted = packet.clone();
        fitted.fit_to_budget(serde_json::to_vec(&packet).unwrap().len() - 600);
        assert_eq!(fitted.results.len(), 2, "narrowed instead of dropped");
        assert_eq!(fitted.results[0].excerpt.text, first);
        let narrowed = &fitted.results[1].excerpt;
        assert_eq!(narrowed.end_line - narrowed.start_line + 1, EXCERPT_LINES);
        assert!(narrowed.truncated && !narrowed.definition_complete);
        assert!(narrowed.text.contains("validate_start"));
        assert!(fitted.truncated && !fitted.omitted);
        assert!(
            fitted
                .render_text()
                .contains("validate.rs:1-60 (partial excerpt)")
        );

        // The previous policy still applies once narrowing is exhausted.
        fitted.fit_to_budget(serde_json::to_vec(&fitted).unwrap().len() - 600);
        assert_eq!(fitted.results.len(), 1);
        assert_eq!(fitted.results[0].excerpt.text, first);
        assert!(fitted.omitted);
    }
    #[test]
    fn excerpts_begin_with_the_decorators_and_comments_attached_to_a_definition() {
        // The winner is the chunk holding `needle`, wherever it is in the file.
        let packet = |path: &str, source: &str, needle: &str| {
            let corpus = chunk_text(path, source);
            let winner = corpus
                .iter()
                .find(|chunk| chunk.text.contains(needle))
                .unwrap()
                .clone();
            build_packet(&corpus, &[(winner, 0.9)], needle)
        };
        let python = "def first():\n    return 1\n\n@cache\n@validate(strict=True)\ndef get_reason_phrase(value):\n    try:\n        return codes(value).phrase\n    except ValueError:\n        return \"\"\n\n@cache\ndef other():\n    return 2";
        let result = packet("status.py", python, "get_reason_phrase");
        let excerpt = &result.results[0].excerpt;
        assert_eq!(excerpt.start_line, 4, "{}", excerpt.text);
        assert!(
            excerpt
                .text
                .starts_with("@cache\n@validate(strict=True)\ndef get_reason_phrase")
        );
        assert!(
            !excerpt.text.contains("return 1"),
            "the previous function is not attached"
        );
        assert!(
            !excerpt.text.contains("def other"),
            "nor is the next one's decorator"
        );

        let rust = "fn before() {}\n\n/// Parses the header.\n#[inline]\npub fn first_forwarded_value() -> u32 {\n    1\n}";
        let result = packet("request.rs", rust, "first_forwarded_value");
        let excerpt = &result.results[0].excerpt;
        assert_eq!(
            (excerpt.start_line, excerpt.end_line),
            (3, 7),
            "{}",
            excerpt.text
        );
        assert!(excerpt.definition_complete && !excerpt.truncated);

        // A blank line ends the attachment: that comment describes something else.
        let detached =
            "// Section heading\n\nfn first_forwarded_value() -> u32 {\n    1\n}\nfn after() {}";
        let result = packet("plain.rs", detached, "first_forwarded_value");
        assert_eq!(result.results[0].excerpt.start_line, 3);
    }
    #[test]
    fn a_short_following_definition_comes_along_only_when_tied_to_the_match() {
        let pick = |source: &str, needle: &str, question: &str| {
            let corpus = chunk_text("src/interpolate.rs", source);
            let winner = corpus
                .iter()
                .find(|chunk| chunk.text.contains(needle))
                .unwrap()
                .clone();
            build_packet(&corpus, &[(winner, 0.9)], question)
        };
        // The shown function calls it.
        let called = "fn find_cap_ref(bytes: &[u8]) -> usize {\n    bytes.iter().take_while(|b| is_valid_cap_letter(b)).count()\n}\n\n/// Whether the byte may appear in a capture name.\n#[inline]\nfn is_valid_cap_letter(b: &u8) -> bool {\n    b.is_ascii_alphanumeric()\n}\n\nfn unrelated() {}";
        let packet = pick(called, "fn find_cap_ref", "find capture reference");
        let excerpt = &packet.results[0].excerpt;
        assert_eq!((excerpt.start_line, excerpt.end_line), (1, 9));
        assert_eq!(excerpt.definitions, 2);
        assert!(excerpt.definition_complete && !excerpt.truncated);
        assert!(
            packet
                .render_text()
                .starts_with("src/interpolate.rs:1-9 (2 complete definitions)\n")
        );
        assert!(
            !excerpt.text.contains("fn unrelated"),
            "nothing ties it to the match"
        );

        // The question asks about it by name.
        let asked = "class MultiDecoder:\n    def __init__(self, children):\n        self.children = list(reversed(children))\n\n    def decode(self, data):\n        return data\n\n    def flush(self):\n        return b\"\"";
        let corpus = chunk_text("httpx/_decoders.py", asked);
        let winner = corpus
            .iter()
            .find(|chunk| chunk.text.contains("def __init__"))
            .unwrap()
            .clone();
        let packet = build_packet(
            &corpus,
            &[(winner, 0.9)],
            "how the decoder chain is applied",
        );
        let excerpt = &packet.results[0].excerpt;
        assert!(
            excerpt.text.contains("def decode(self, data):"),
            "{}",
            excerpt.text
        );
        assert!(!excerpt.text.contains("def flush"), "{}", excerpt.text);

        // Neither: the match stays as small as it is.
        let alone = "fn find_cap_ref() -> usize {\n    1\n}\n\nfn unrelated() -> usize {\n    2\n}";
        let excerpt = &pick(alone, "fn find_cap_ref", "find capture reference").results[0].excerpt;
        assert_eq!(
            (excerpt.start_line, excerpt.end_line, excerpt.definitions),
            (1, 3, 1)
        );

        // Code between them, or a long neighbour, is left to ranking.
        let apart = "fn find_cap_ref() -> bool {\n    is_valid()\n}\nconst LIMIT: usize = 3;\nfn is_valid() -> bool {\n    true\n}";
        assert_eq!(
            pick(apart, "fn find_cap_ref", "find").results[0]
                .excerpt
                .end_line,
            3
        );
        let long = format!(
            "fn find_cap_ref() -> bool {{\n    is_valid()\n}}\n\nfn is_valid() -> bool {{\n{}    true\n}}",
            "    step();\n".repeat(SIBLING_LINES)
        );
        assert_eq!(
            pick(&long, "fn find_cap_ref", "find").results[0]
                .excerpt
                .end_line,
            3
        );
    }
    #[test]
    fn long_definitions_are_abridged_and_long_classes_are_outlined() {
        // A 300-line function: head, marker, tail.
        let mut function = String::from("export function big(a: number) {\n");
        for i in 0..297 {
            function.push_str(&format!("  step{i}();\n"));
        }
        function.push_str("  return a;\n}\n");
        // A class whose 4 methods span 400 lines.
        let mut class = String::from(
            "/** Serves requests. */\nexport default class NextNodeServer extends BaseServer {\n  private field = 1;\n",
        );
        for m in 0..4 {
            class.push_str(&format!("  method{m}() {{\n"));
            for i in 0..97 {
                class.push_str(&format!("    line{i}();\n"));
            }
            class.push_str("  }\n");
        }
        class.push_str("}\n");
        let mut corpus = chunk_text("big.ts", &function);
        corpus.extend(chunk_text("server.ts", &class));
        let mut preparer = crate::navigation::NavigationPreparer::default();
        let navigation = NavigationIndex::new_shared([
            (
                "big.ts",
                std::sync::Arc::new(preparer.prepare("big.ts", &function)),
            ),
            (
                "server.ts",
                std::sync::Arc::new(preparer.prepare("server.ts", &class)),
            ),
        ]);
        let first = |path: &str| corpus.iter().find(|c| c.path == path).unwrap().clone();

        let packet = build_packet_with_navigation(
            &corpus,
            &[(first("big.ts"), 0.9)],
            "big step",
            &navigation,
        );
        let excerpt = &packet.results[0].excerpt;
        assert_eq!((excerpt.start_line, excerpt.end_line), (1, 300));
        assert!(excerpt.definition_complete && !excerpt.outline);
        assert_eq!(excerpt.omitted, [(121, 290)]);
        let text = packet.render_text();
        assert!(
            text.starts_with("big.ts:1-300 (complete definition, body abridged)\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "120\t  step118();\n… 170 lines omitted (big.ts:121-290) …\n291\t  step289();\n"
            ),
            "{text}"
        );
        assert!(text.contains("300\t}\n"), "{text}");

        let class_lines = class.trim_end().to_owned();
        let pinned = (
            Chunk {
                path: "server.ts".into(),
                start_line: 2,
                end_line: 400,
                text: class_lines
                    .split('\n')
                    .skip(1)
                    .collect::<Vec<_>>()
                    .join("\n"),
                lexical_score: 0.0,
            },
            0.0,
        );
        let packet =
            build_packet_with_pins(&corpus, &[], &[pinned], &[], "NextNodeServer", &navigation);
        let excerpt = &packet.results[0].excerpt;
        assert!(excerpt.outline, "{}", packet.render_text());
        assert_eq!((excerpt.start_line, excerpt.end_line), (2, 400));
        let text = packet.render_text();
        assert!(
            text.starts_with("server.ts:2-400 (complete definition, exact name match, outline)\n"),
            "{text}"
        );
        for (line, signature) in [
            (4, "  method0() {"),
            (103, "  method1() {"),
            (202, "  method2() {"),
            (301, "  method3() {"),
            (400, "}"),
        ] {
            assert!(
                text.contains(&format!("{line}\t{signature}\n")),
                "{line}: {text}"
            );
        }
        assert!(
            text.contains("… 98 lines omitted (server.ts:5-102) …\n"),
            "{text}"
        );

        // Shrinking gives up head lines but never the signature plus twenty.
        let mut abridged = build_packet_with_navigation(
            &corpus,
            &[(first("big.ts"), 0.9)],
            "big step",
            &navigation,
        )
        .results
        .remove(0)
        .excerpt;
        let mut steps = 0;
        while abridged.shrink() {
            steps += 1;
        }
        assert_eq!(abridged.omitted, [(22, 290)]);
        assert_eq!(steps, 99);
        assert!(abridged.definition_complete);
    }

    /// Four short definitions, as one ranked section holds them.
    const SECTION: &str = "fn load_map() {\n    draw_clouds();\n}\n\nfn refresh_token() {\n    renew_session();\n}\n\nfn paint_sky() {\n    mix_blue();\n}\n\nfn close_door() {\n    turn_key();\n}\n";

    fn section(corpus: &[Chunk], source: &str) -> Chunk {
        Chunk {
            start_line: 1,
            end_line: source.lines().count(),
            text: source.trim_end().to_owned(),
            ..corpus[0].clone()
        }
    }

    #[test]
    fn a_match_can_grow_into_the_rest_of_its_ranked_chunk() {
        let lines: Vec<&str> = SECTION.lines().collect();
        let corpus = chunk_text("lib.rs", SECTION);
        let mut packet = build_packet(
            &corpus,
            &[(section(&corpus, SECTION), 0.9)],
            "refresh token",
        );
        let excerpt = &packet.results[0].excerpt;
        assert_eq!((excerpt.start_line, excerpt.end_line), (5, 7));
        assert!(excerpt.definition_complete);
        // Outward from the excerpt, two lines below for each line above.
        let spare = packet.spare_lines(0, 0).unwrap();
        let order: Vec<usize> = spare.iter().map(|(number, _)| *number).collect();
        assert_eq!(order, [8, 9, 4, 10, 11, 3, 12, 13, 2, 14, 15, 1]);
        assert!(spare.iter().all(|(number, text)| text == lines[number - 1]));
        assert!(packet.spare_lines(0, 1).is_none() && packet.spare_lines(1, 0).is_none());

        // Part of the chunk: exact lines, no longer called one definition.
        let mut part = packet.clone();
        assert!(part.grow(0, &spare[..3]));
        let excerpt = &part.results[0].excerpt;
        assert_eq!((excerpt.start_line, excerpt.end_line), (4, 9));
        assert_eq!(excerpt.text, lines[3..9].join("\n"));
        assert!(excerpt.truncated && !excerpt.definition_complete && !excerpt.whole_file);
        assert!(excerpt.omitted.is_empty() && excerpt.definitions == 0);
        assert!(part.truncated);
        let text = part.render_text();
        assert!(
            text.starts_with("lib.rs:4-9 (partial excerpt)\n```\n4\t\n5\tfn refresh_token() {\n"),
            "{text}"
        );
        assert!(text.ends_with("9\tfn paint_sky() {\n```\n"), "{text}");
        // What is left continues from the grown excerpt.
        let rest: Vec<usize> = part
            .spare_lines(0, 0)
            .unwrap()
            .iter()
            .map(|(number, _)| *number)
            .collect();
        assert_eq!(rest, [10, 11, 3, 12, 13, 2, 14, 15, 1]);

        // All of it: here the whole file, and said so.
        assert!(packet.grow(0, &spare));
        let excerpt = &packet.results[0].excerpt;
        assert_eq!((excerpt.start_line, excerpt.end_line), (1, 15));
        assert_eq!(excerpt.text, lines.join("\n"));
        assert!(excerpt.whole_file && !excerpt.truncated && !excerpt.definition_complete);
        assert!(
            packet
                .render_text()
                .starts_with("lib.rs:1-15 (whole file)\n")
        );
        assert!(packet.spare_lines(0, 0).unwrap().is_empty());
        // Adding nothing changes nothing.
        let before = serde_json::to_string(&part).unwrap();
        assert!(part.grow(0, &[]));
        assert_eq!(serde_json::to_string(&part).unwrap(), before);
    }

    #[test]
    fn growing_leaves_other_matches_their_lines_and_takes_in_a_related_definition_whole() {
        // A second match further down the same chunk keeps its own lines.
        let corpus = chunk_text("lib.rs", SECTION);
        let door = corpus
            .iter()
            .find(|chunk| chunk.text.contains("close_door"))
            .unwrap()
            .clone();
        let packet = build_packet(
            &corpus,
            &[(section(&corpus, SECTION), 0.9), (door, 0.8)],
            "refresh token",
        );
        let shown: Vec<(usize, usize)> = packet
            .results
            .iter()
            .map(|r| (r.excerpt.start_line, r.excerpt.end_line))
            .collect();
        assert_eq!(shown, [(5, 7), (13, 15)]);
        let order: Vec<usize> = packet
            .spare_lines(0, 0)
            .unwrap()
            .iter()
            .map(|(number, _)| *number)
            .collect();
        assert_eq!(order, [8, 9, 4, 10, 11, 3, 12, 2, 1]);

        // The definition the match calls sits above it in the same chunk.
        let source = "fn renew_session() {\n    stamp();\n}\n\nfn refresh_token() {\n    renew_session();\n}\n";
        let corpus = chunk_text("lib.rs", source);
        let packet = build_packet(&corpus, &[(section(&corpus, source), 0.9)], "refresh token");
        let related: Vec<(usize, usize)> = packet
            .related
            .iter()
            .map(|r| (r.excerpt.start_line, r.excerpt.end_line))
            .collect();
        assert_eq!(related, [(1, 3)]);
        let spare = packet.spare_lines(0, 0).unwrap();
        let order: Vec<usize> = spare.iter().map(|(number, _)| *number).collect();
        assert_eq!(order, [4, 3, 2, 1]);
        // Short of it: nothing repeated.
        let mut grown = packet.clone();
        assert!(grown.grow(0, &spare[..1]));
        assert_eq!(grown.related.len(), 1);
        // Part of it: its lines would be shown twice.
        let mut grown = packet.clone();
        assert!(!grown.grow(0, &spare[..2]));
        assert_eq!(grown.related.len(), 1);
        // All of it: shown once, in the excerpt.
        let mut grown = packet.clone();
        assert!(grown.grow(0, &spare));
        assert!(grown.related.is_empty());
        let text = grown.render_text();
        assert!(text.starts_with("lib.rs:1-7 (whole file)\n"), "{text}");
        assert_eq!(text.matches("fn renew_session() {").count(), 1, "{text}");

        // A chunk that holds only its last line stops short of it.
        let lines: Vec<&str> = source.lines().collect();
        let lower = Chunk {
            start_line: 3,
            end_line: 7,
            text: lines[2..].join("\n"),
            ..corpus[0].clone()
        };
        let packet = build_packet(&corpus, &[(lower, 0.9)], "refresh token");
        assert_eq!(packet.related.len(), 1);
        let order: Vec<usize> = packet
            .spare_lines(0, 0)
            .unwrap()
            .iter()
            .map(|(number, _)| *number)
            .collect();
        assert_eq!(order, [4]);
    }

    #[test]
    fn an_abridged_definition_grows_by_omitting_less_of_a_ranked_chunk() {
        let mut function = String::from("export function big(a: number) {\n");
        for i in 0..297 {
            function.push_str(&format!("  step{i}();\n"));
        }
        function.push_str("  return a;\n}\n");
        let corpus = chunk_text("big.ts", &function);
        let mut preparer = crate::navigation::NavigationPreparer::default();
        let navigation = NavigationIndex::new_shared([(
            "big.ts",
            std::sync::Arc::new(preparer.prepare("big.ts", &function)),
        )]);
        // The second ranked chunk lies in the body the abridged excerpt omits.
        let mut packet = build_packet_with_navigation(
            &corpus,
            &[(corpus[0].clone(), 0.9), (corpus[1].clone(), 0.8)],
            "big step",
            &navigation,
        );
        assert_eq!(packet.results.len(), 1);
        assert_eq!(packet.results[0].excerpt.omitted, [(121, 290)]);
        assert!(packet.spare_lines(0, 0).unwrap().is_empty());
        let spare = packet.spare_lines(0, 1).unwrap();
        assert_eq!((spare[0].0, spare.len()), (121, corpus[1].end_line - 120));
        assert!(packet.grow(0, &spare[..10]));
        let excerpt = &packet.results[0].excerpt;
        assert_eq!((excerpt.start_line, excerpt.end_line), (1, 300));
        assert_eq!(excerpt.omitted, [(131, 290)]);
        assert!(excerpt.definition_complete && !excerpt.truncated);
        let text = packet.render_text();
        assert!(
            text.starts_with("big.ts:1-300 (complete definition, body abridged)\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "130\t  step128();\n… 160 lines omitted (big.ts:131-290) …\n291\t  step289();\n"
            ),
            "{text}"
        );
        // The rest of that chunk, then nothing more to add from it.
        let rest = packet.spare_lines(0, 1).unwrap();
        assert!(packet.grow(0, &rest));
        assert_eq!(packet.results[0].excerpt.omitted, [(236, 290)]);
        assert!(packet.spare_lines(0, 1).unwrap().is_empty());
    }

    /// One file a name, each holding one function of `lines` steps.
    fn one_function_files(files: &[(&str, usize)]) -> Vec<Chunk> {
        files
            .iter()
            .flat_map(|(name, lines)| {
                let steps: Vec<String> = (0..*lines)
                    .map(|n| format!("    step_{name}_{n}();"))
                    .collect();
                let source = format!("fn {name}() {{\n{}\n}}\n", steps.join("\n"));
                chunk_text(&format!("{name}.rs"), &source)
            })
            .collect()
    }

    fn shown_paths(packet: &ContextPacket) -> Vec<&str> {
        packet
            .results
            .iter()
            .map(|r| r.excerpt.path.as_str())
            .collect()
    }

    #[test]
    fn matches_the_fit_dropped_come_back_where_they_stood() {
        let names = ["alpha", "beta", "gamma", "delta", "epsilon"];
        let corpus = one_function_files(&names.map(|name| (name, 30)));
        let winners: Vec<(Chunk, f64)> = corpus.iter().map(|chunk| (chunk.clone(), 0.9)).collect();
        let mut packet = build_packet_limited(&corpus, &winners, &[], &[], "steps", None, 5);
        assert_eq!(packet.results.len(), 5);
        assert!(packet.dropped_picks().is_empty() && !packet.put_back(1));
        let built = serde_json::to_value(&packet.results).unwrap();
        // `delta` is a part's best match, so the fit keeps it and drops
        // `epsilon`, `gamma` and `beta`, in that order.
        packet.mark_parts(|excerpt| match excerpt.path.as_str() {
            "delta.rs" => vec![1],
            _ => Vec::new(),
        });
        packet.fit_to_budget(serde_json::to_vec(&packet).unwrap().len() / 2);
        assert_eq!(shown_paths(&packet), ["alpha.rs", "delta.rs"]);
        // Offered in the order they were merged, not the order they went.
        assert_eq!(packet.dropped_picks(), [1, 2, 4]);
        // Nothing the fit measures or the metrics record holds them.
        assert!(
            !serde_json::to_string(&packet)
                .unwrap()
                .contains("step_beta")
        );

        assert!(packet.put_back(2));
        assert_eq!(shown_paths(&packet), ["alpha.rs", "gamma.rs", "delta.rs"]);
        assert_eq!(packet.dropped_picks(), [1, 4]);
        assert!(!packet.put_back(2) && !packet.put_back(3) && !packet.put_back(9));
        assert!(packet.put_back(4));
        assert_eq!(
            shown_paths(&packet),
            ["alpha.rs", "gamma.rs", "delta.rs", "epsilon.rs"]
        );
        assert!(packet.put_back(1));
        assert!(packet.dropped_picks().is_empty());
        // All back: the matches as they were built.
        assert_eq!(serde_json::to_value(&packet.results).unwrap(), built);

        // A second fit counts places from the first: `gamma` held place 2
        // before `beta`, in front of it, went.
        let mut packet = build_packet_limited(&corpus, &winners[..3], &[], &[], "steps", None, 3);
        let three = serde_json::to_vec(&packet).unwrap().len();
        packet.mark_parts(|excerpt| vec![usize::from(excerpt.path == "gamma.rs")]);
        packet.fit_to_budget(three * 3 / 4);
        assert_eq!(shown_paths(&packet), ["alpha.rs", "gamma.rs"]);
        packet.fit_to_budget(three * 2 / 5);
        assert_eq!(shown_paths(&packet), ["alpha.rs"]);
        assert_eq!(packet.dropped_picks(), [1, 2]);
        assert!(packet.put_back(2) && packet.put_back(1));
        assert_eq!(shown_paths(&packet), ["alpha.rs", "beta.rs", "gamma.rs"]);
    }

    #[test]
    fn a_narrowed_match_comes_back_narrowed_and_only_accepted_matches_are_offered() {
        // A long lower-ranked definition is narrowed to its window before it
        // is dropped: that window is what comes back.
        let corpus = one_function_files(&[("probe", 100), ("validate", 100)]);
        let first = |path: &str| corpus.iter().find(|c| c.path == path).unwrap().clone();
        let winners = [(first("probe.rs"), 0.9), (first("validate.rs"), 0.8)];
        let mut packet = build_packet(&corpus, &winners, "validate steps");
        assert_eq!(packet.results[1].excerpt.lines(), 102);
        packet.fit_to_budget(serde_json::to_vec(&packet).unwrap().len() * 3 / 5);
        assert_eq!(shown_paths(&packet), ["probe.rs"]);
        assert_eq!(packet.results[0].excerpt.lines(), 102);
        assert!(packet.put_back(1));
        let back = &packet.results[1].excerpt;
        assert_eq!(back.lines(), EXCERPT_LINES);
        assert!(back.truncated && !back.definition_complete);

        // A pin is a name match and a runner-up was rated below the cutoff:
        // dropped, neither is the ranker's pick.
        let corpus = one_function_files(&[("alpha", 10), ("named", 10), ("maybe", 10)]);
        let chunk = |path: &str| corpus.iter().find(|c| c.path == path).unwrap().clone();
        let mut packet = build_packet_limited(
            &corpus,
            &[(chunk("alpha.rs"), 0.9)],
            &[(chunk("named.rs"), 0.0)],
            &[(chunk("maybe.rs"), 0.4)],
            "steps",
            None,
            3,
        );
        assert_eq!(shown_paths(&packet), ["alpha.rs", "named.rs", "maybe.rs"]);
        assert!(packet.results[1].exact_name && packet.results[2].lower_confidence);
        packet.fit_to_budget(serde_json::to_vec(&packet).unwrap().len() * 2 / 5);
        assert_eq!(shown_paths(&packet), ["alpha.rs"]);
        assert!(packet.dropped_picks().is_empty());
    }

    #[test]
    fn a_dropped_match_is_a_stub_when_sent_before_and_stays_out_when_its_lines_are_shown() {
        // Sent in an earlier answer: marked like a shown match, and a stub
        // once it is back.
        let corpus = one_function_files(&[("alpha", 30), ("beta", 30)]);
        let winners: Vec<(Chunk, f64)> = corpus.iter().map(|chunk| (chunk.clone(), 0.9)).collect();
        let mut packet = build_packet(&corpus, &winners, "steps");
        packet.fit_to_budget(serde_json::to_vec(&packet).unwrap().len() * 2 / 3);
        assert_eq!(shown_paths(&packet), ["alpha.rs"]);
        assert_eq!(
            packet.mark_dropped_seen(|excerpt| excerpt.path == "alpha.rs"),
            0
        );
        assert_eq!(
            packet.mark_dropped_seen(|excerpt| excerpt.path == "beta.rs"),
            1
        );
        assert!(packet.put_back(1));
        assert!(packet.results[1].seen && !packet.results[0].seen);
        assert!(
            packet
                .render_text()
                .contains("beta.rs:1-32 (shown in an earlier answer)\n1\tfn beta() {\n"),
            "{}",
            packet.render_text()
        );

        // The first match grew over the dropped one's lines: no line twice.
        let corpus = chunk_text("lib.rs", SECTION);
        let door = corpus
            .iter()
            .find(|chunk| chunk.text.contains("close_door"))
            .unwrap()
            .clone();
        let mut packet = build_packet(
            &corpus,
            &[(section(&corpus, SECTION), 0.9), (door, 0.8)],
            "refresh token",
        );
        packet.fit_to_budget(serde_json::to_vec(&packet).unwrap().len() * 2 / 3);
        assert_eq!(packet.results.len(), 1);
        assert_eq!(packet.dropped_picks(), [1]);
        let spare = packet.spare_lines(0, 0).unwrap();
        // Lines 8-11: short of the dropped match at 13-15.
        let mut near = packet.clone();
        assert!(near.grow(0, &spare[..5]));
        assert_eq!(near.results[0].excerpt.end_line, 11);
        assert!(near.put_back(1));
        assert_eq!(near.results[1].excerpt.start_line, 13);
        // The whole chunk, 1-15.
        assert!(packet.grow(0, &spare));
        assert!(!packet.put_back(1));
        assert_eq!(packet.results.len(), 1);
        assert_eq!(packet.dropped_picks(), [1]);
    }

    #[test]
    fn pins_stand_alone_follow_the_first_winner_and_are_labelled() {
        let source = "export class Server {\n  handle() {\n    return 1;\n  }\n}\n";
        let mut corpus = chunk_text("server.ts", source);
        corpus.extend(chunk_text(
            "other.ts",
            "export function handle() {\n  return 2;\n}\n",
        ));
        corpus.extend(chunk_text(
            "third.ts",
            "export function route() {\n  return 3;\n}\n",
        ));
        let chunk = |path: &str| corpus.iter().find(|c| c.path == path).unwrap().clone();
        let mut preparer = crate::navigation::NavigationPreparer::default();
        let navigation = NavigationIndex::new_shared([(
            "server.ts",
            std::sync::Arc::new(preparer.prepare("server.ts", source)),
        )]);
        let pin = (
            Chunk {
                path: "server.ts".into(),
                start_line: 1,
                end_line: 5,
                text: source.trim_end().into(),
                lexical_score: 0.0,
            },
            0.0,
        );
        // A rejected ranking plus one pin: the pin alone is the answer.
        let packet = build_packet_with_pins(
            &corpus,
            &[],
            std::slice::from_ref(&pin),
            &[],
            "Server class",
            &navigation,
        );
        assert_eq!(packet.results.len(), 1);
        assert!(packet.results[0].exact_name);
        let text = packet.render_text();
        assert!(
            text.starts_with("server.ts:1-5 (whole file, exact name match)\n"),
            "{text}"
        );
        // The ranker's first choice leads; the pin precedes its second choice.
        let packet = build_packet_with_pins(
            &corpus,
            &[(chunk("other.ts"), 0.9), (chunk("third.ts"), 0.8)],
            std::slice::from_ref(&pin),
            &[],
            "handle Server",
            &navigation,
        );
        let shown: Vec<_> = packet
            .results
            .iter()
            .map(|r| (r.excerpt.path.as_str(), r.exact_name))
            .collect();
        assert_eq!(
            shown,
            [
                ("other.ts", false),
                ("server.ts", true),
                ("third.ts", false)
            ]
        );
        // A pin the ranker accepted itself is shown once, without the label.
        let packet = build_packet_with_pins(
            &corpus,
            &[(chunk("server.ts"), 0.9)],
            &[pin],
            &[],
            "Server",
            &navigation,
        );
        assert_eq!(packet.results.len(), 1);
        assert!(!packet.results[0].exact_name);
    }

    #[test]
    fn runners_up_fill_spare_slots_of_a_small_packet_and_are_labelled() {
        let mut corpus = chunk_text(
            "accepted.rs",
            "pub fn parcel_dispatch() {\n    deliver();\n}",
        );
        corpus.extend(chunk_text(
            "close.rs",
            "pub fn parcel_route() {\n    plan();\n}",
        ));
        corpus.extend(chunk_text(
            "second.rs",
            "pub fn parcel_label() {\n    print();\n}",
        ));
        corpus.extend(chunk_text(
            "third.rs",
            "pub fn parcel_weigh() {\n    scale();\n}",
        ));
        let chunk = |path: &str| corpus.iter().find(|c| c.path == path).unwrap().clone();
        let navigation = NavigationIndex::new_shared(std::iter::empty());
        let packet = build_packet_with_runners_up(
            &corpus,
            &[(chunk("accepted.rs"), 0.9)],
            &[
                (chunk("close.rs"), 0.45),
                (chunk("second.rs"), 0.4),
                (chunk("third.rs"), 0.36),
            ],
            "parcel dispatch",
            &navigation,
        );
        let shown: Vec<_> = packet
            .results
            .iter()
            .map(|r| (r.excerpt.path.as_str(), r.lower_confidence))
            .collect();
        assert_eq!(
            shown,
            [
                ("accepted.rs", false),
                ("close.rs", true),
                ("second.rs", true)
            ]
        );
        assert!(!packet.omitted, "nothing was cut for size");
        let text = packet.render_text();
        assert!(text.contains("accepted.rs:1-3 (whole file)\n"), "{text}");
        assert!(
            text.contains("close.rs:1-3 (whole file, possible match)\n"),
            "{text}"
        );
        assert!(!text.contains("omitted"), "{text}");

        // Accepted matches always come first and are never displaced.
        let full = build_packet_with_runners_up(
            &corpus,
            &[
                (chunk("accepted.rs"), 0.9),
                (chunk("second.rs"), 0.8),
                (chunk("third.rs"), 0.7),
            ],
            &[(chunk("close.rs"), 0.45)],
            "parcel dispatch",
            &navigation,
        );
        assert!(full.results.iter().all(|r| !r.lower_confidence));

        // A response that is already large keeps to what was accepted.
        let big = format!(
            "pub fn parcel_dispatch() {{\n{}}}",
            "    deliver_the_parcel_to_its_destination();\n".repeat(200)
        );
        let mut corpus = chunk_text("accepted.rs", &big);
        corpus.extend(chunk_text("close.rs", "pub fn parcel_route() {}"));
        let accepted = corpus[0].clone();
        let close = corpus
            .iter()
            .find(|c| c.path == "close.rs")
            .unwrap()
            .clone();
        let packet = build_packet_with_runners_up(
            &corpus,
            &[(accepted, 0.9)],
            &[(close, 0.45)],
            "parcel dispatch",
            &navigation,
        );
        assert_eq!(packet.results.len(), 1);
    }
    #[test]
    fn more_accepted_matches_than_slots_is_not_reported_as_cut_for_size() {
        let mut corpus = Vec::new();
        for index in 0..5 {
            corpus.extend(chunk_text(
                &format!("parcel{index}.rs"),
                "pub fn parcel_dispatch() {\n    deliver();\n}",
            ));
        }
        let winners: Vec<_> = corpus.iter().map(|chunk| (chunk.clone(), 0.9)).collect();
        let packet = build_packet(&corpus, &winners, "parcel dispatch");
        assert_eq!(packet.results.len(), RESULT_LIMIT);
        assert!(packet.truncated, "more matches exist than are shown");
        assert!(!packet.omitted);
        assert!(!packet.render_text().contains("omitted"));
    }
    #[test]
    fn a_match_in_the_doc_comment_returns_the_function_it_documents() {
        let mut lines = vec![
            "import { isRemoteAllowed } from './remote';".to_owned(),
            "".into(),
            "/**".into(),
            " * Infers the dimensions of a remote image after URL authorization.".into(),
            " */".into(),
            "export function inferRemoteSize(url: string): number {".into(),
        ];
        lines.extend((0..90).map(|line| format!("    step_{line}();")));
        lines.push("    if (!isRemoteAllowed(finalUrl)) throw new Error('blocked');".into());
        lines.push("}".into());
        let source = lines.join("\n");
        let mut corpus = chunk_text(
            "first.ts",
            "export function first(): number {\n    return 1;\n}",
        );
        corpus.extend(chunk_text("probe.ts", &source));
        let documented = corpus
            .iter()
            .find(|chunk| chunk.path == "probe.ts" && chunk.text.contains("Infers the dimensions"))
            .unwrap()
            .clone();
        assert!(documented.start_line < 6, "the chunk begins at the comment");
        let winners = [(corpus[0].clone(), 0.9), (documented, 0.8)];
        let packet = build_packet(
            &corpus,
            &winners,
            "infers dimensions of a remote image URL authorization",
        );
        let excerpt = &packet.results[1].excerpt;
        // The function it documents, beginning with that comment.
        assert_eq!((excerpt.start_line, excerpt.end_line), (3, 98));
        assert!(excerpt.text.starts_with("/**\n * Infers the dimensions"));
        assert!(excerpt.definition_complete && !excerpt.truncated);
        assert!(excerpt.text.contains("isRemoteAllowed(finalUrl)"));

        // Code between the matching line and a later declaration is its own evidence.
        let unrelated = "const remoteImageDimensions = 1;\nconsole.log(remoteImageDimensions);\nexport function other(): number {\n    return 2;\n}";
        let corpus = chunk_text("plain.ts", unrelated);
        let packet = build_packet(
            &corpus,
            &[(corpus[0].clone(), 0.9)],
            "remote image dimensions",
        );
        assert_eq!(packet.results[0].excerpt.start_line, 1);
    }
    #[test]
    fn bounded_signature_fallback_preserves_source_without_inventing_a_span() {
        let source = format!(
            "fn transform(\n{}\n) {{\n    produce_output();\n}}",
            ["    value: u32,"; SIGNATURE_LINES + 1].join("\n")
        );
        let result = packet("worker.rs", &source, "transform");
        let excerpt = &result.results[0].excerpt;
        assert!(excerpt.end_line > excerpt.start_line);
        assert!(excerpt.end_line - excerpt.start_line < PRIMARY_IMPLEMENTATION_LINES);
        assert!(excerpt.text.contains("value: u32"));
        assert!(excerpt.truncated);
        let chunks = chunk_text("worker.rs", &source);
        let refs = chunks.iter().collect::<Vec<_>>();
        let snapshot = Snapshot::new("worker.rs", &refs);
        assert!(snapshot.containing(SIGNATURE_LINES + 4).is_none());
    }
    #[test]
    fn prototypes_and_missing_signature_boundaries_do_not_capture_next_function() {
        let source =
            "fn pending(\n    values: [u8; 8],\n);\nfn actual() {\n    produce_output();\n}";
        let result = packet("worker.rs", source, "pending");
        let excerpt = &result.results[0].excerpt;
        assert_eq!(excerpt.end_line, 3);
        assert!(!excerpt.text.contains("actual"));
        assert!(!excerpt.truncated);
        let corpus = chunk_text("worker.rs", source);
        let winner = corpus
            .iter()
            .find(|chunk| chunk.text.contains("produce_output"))
            .unwrap();
        let result = build_packet(&corpus, &[(winner.clone(), 1.0)], "produce_output");
        assert_eq!(
            result.results[0].excerpt.symbol.as_ref().unwrap().name,
            "actual"
        );

        let source = "fn pending(\n    values: u32,\nfn actual() {\n    produce_output();\n}";
        let chunks = chunk_text("worker.rs", source);
        let refs = chunks.iter().collect::<Vec<_>>();
        let snapshot = Snapshot::new("worker.rs", &refs);
        assert_eq!(snapshot.declarations[0].end, 1);
        assert!(!snapshot.declarations[0].complete);
        assert_eq!(snapshot.containing(4).unwrap().name, "actual");
    }
    #[test]
    fn python_multiline_signature_includes_its_body() {
        let source = "def transform(\n    value: int,\n    other: str,\n) -> dict[str, int]:\n    produce_output()\n    return {}\ndef unrelated():\n    pass";
        let result = packet("worker.py", source, "transform");
        let excerpt = &result.results[0].excerpt;
        assert_eq!(excerpt.end_line, 6);
        assert!(excerpt.text.contains("produce_output()"));
        assert!(!excerpt.text.contains("unrelated"));
        assert!(!excerpt.truncated);
    }
    #[test]
    fn typescript_structural_return_type_uses_honest_context_fallback() {
        let source = "export function transform(): {\n    value: number;\n} {\n    return { value: 42 };\n}\nfunction unrelated() {}";
        let result = packet("worker.ts", source, "transform");
        let excerpt = &result.results[0].excerpt;
        assert!(excerpt.text.contains("return { value: 42 }"));
        assert!(!excerpt.text.contains("unrelated"));
        assert!(excerpt.truncated);
        let corpus = chunk_text("worker.ts", source);
        let refs = corpus.iter().collect::<Vec<_>>();
        let snapshot = Snapshot::new("worker.ts", &refs);
        assert!(snapshot.containing(4).is_none());
    }
    #[test]
    fn does_not_claim_a_nearby_function_as_parent() {
        let source = "fn old() {}\n\nstatic DATA: &[u8] = &[1, 2, 3];\n";
        let corpus = chunk_text("data.rs", source);
        let winner = Chunk {
            path: "data.rs".into(),
            start_line: 3,
            end_line: 3,
            text: "static DATA: &[u8] = &[1, 2, 3];".into(),
            lexical_score: 1.0,
        };
        let result = build_packet(&corpus, &[(winner, 1.0)], "DATA");
        assert!(result.results[0].excerpt.symbol.is_none());
    }
    #[test]
    fn ambiguous_related_definitions_and_missing_names_are_omitted() {
        let mut corpus = chunk_text(
            "main.rs",
            "fn main() {\n    encode_video();\n    absent();\n}\n",
        );
        let winner = corpus[0].clone();
        corpus.extend(chunk_text(
            "first.rs",
            "pub fn encode_video() {\n    output();\n}\n",
        ));
        corpus.extend(chunk_text("second.rs", "fn encode_video() {}\n"));
        corpus.extend(chunk_text("fake.md", "fn absent() {}\n"));
        let packet = build_packet(&corpus, &[(winner, 1.0)], "video");
        assert!(packet.related.is_empty());
    }
    #[test]
    fn supports_common_languages_and_plain_text_fallback() {
        for (path, source, name) in [
            ("main.py", "async def process():\n    send()\n", "process"),
            (
                "main.go",
                "func (s *Server) Serve() {\n  send()\n}\n",
                "Serve",
            ),
            (
                "main.ts",
                "export const render = () => {\n send();\n};\n",
                "render",
            ),
            (
                "Main.java",
                "public void render() {\n send();\n}\n",
                "render",
            ),
        ] {
            let packet = packet(path, source, "send");
            assert_eq!(
                packet.results[0].excerpt.symbol.as_ref().unwrap().name,
                name,
                "{path}"
            );
        }
        let packet = packet(
            "notes.txt",
            "Header\nimportant fact\nother context\n",
            "important",
        );
        assert!(packet.results[0].excerpt.symbol.is_none());
        assert!(packet.related.is_empty());
        assert!(packet.results[0].excerpt.text.contains("other context"));
        assert!(!packet.truncated);
    }
    #[test]
    fn comments_and_strings_do_not_create_fake_definitions_or_break_braces() {
        let mut corpus = chunk_text("main.py", "def main():\n    target()\n");
        let winner = corpus[0].clone();
        corpus.extend(chunk_text(
            "fake.py",
            "text = \"\"\"\ndef target():\n    pass\n\"\"\"\n",
        ));
        corpus.extend(chunk_text("fake.rs", "/*\nfn target() {}\n*/\n"));
        let packet = build_packet(&corpus, &[(winner, 0.9)], "target");
        assert!(packet.related.is_empty());
        let p = super::tests::packet(
            "real.rs",
            "fn real() {\n let x = \"}\";\n target();\n}\n",
            "target",
        );
        assert_eq!(p.results[0].excerpt.symbol.as_ref().unwrap().name, "real");
    }
    #[test]
    fn budgets_include_utf8_escaping_long_lines_and_prioritize_primary() {
        let mut corpus = Vec::new();
        for path in ["one.txt", "two.txt", "three.txt"] {
            corpus.extend(chunk_text(path, &format!("{}\n", "🦀\"\\\t".repeat(4000))));
        }
        let winners = corpus.iter().map(|c| (c.clone(), 1.0)).collect::<Vec<_>>();
        let mut packet = build_packet(&corpus, &winners, "question");
        assert!(serde_json::to_vec(&packet).unwrap().len() <= PACKET_MAX_BYTES);
        packet.fit_to_budget(6000);
        assert!(serde_json::to_vec(&packet).unwrap().len() <= 6000);
        assert_eq!(packet.results.len(), 1);
        assert_eq!(packet.results[0].excerpt.path, "one.txt");
        assert!(packet.truncated);
        assert!(
            packet.results.iter().all(|r| r.excerpt.truncated
                && r.excerpt.start_line == 1
                && r.excerpt.end_line == 1)
        );
    }
    #[test]
    fn complete_primary_expands_past_the_source_window_across_languages() {
        for (path, header, body, footer) in [
            (
                "delay.rs",
                "fn delay() {",
                "    record();",
                "    final_branch();\n}",
            ),
            (
                "delay.go",
                "func delay() {",
                "    record()",
                "    final_branch()\n}",
            ),
            (
                "delay.py",
                "def delay():",
                "    record()",
                "    final_branch()",
            ),
            (
                "delay.ts",
                "export function delay(args: {\n    count: number;\n}): DelayResult {",
                "    record();",
                "    return final_branch();\n}",
            ),
        ] {
            let source = format!("{header}\n{}\n{footer}", [body; 78].join("\n"));
            let result = packet(path, &source, "delay");
            assert_eq!(result.results[0].excerpt.text, source, "{path}");
            assert!(!result.results[0].excerpt.truncated, "{path}");
        }
    }

    #[test]
    fn simple_typescript_return_annotations_preserve_complete_bodies() {
        for annotation in [
            "number",
            "Result",
            "Types.Result",
            "Types.\n Result",
            "/* note */ Result",
        ] {
            let source = format!(
                "export function compute(value: number): {annotation} {{\n    return value;\n}}"
            );
            let result = packet("compute.ts", &source, "compute");
            assert_eq!(result.results[0].excerpt.text, source);
            assert!(!result.results[0].excerpt.truncated, "{annotation}");
        }
        for annotation in [
            "{ value: number }",
            "Promise<{ value: number }>",
            "Promise<Result>",
            "T extends X ? Y : Z",
            "value is Result",
            "keyof { value: number }",
            "Foo | Bar",
            "Foo[]",
        ] {
            let source = format!(
                "export function compute(value: number): {annotation} {{\n    return value;\n}}\nfunction other() {{}}"
            );
            let result = packet("compute.ts", &source, "compute");
            assert!(result.results[0].excerpt.truncated, "{annotation}");
            assert!(!result.results[0].excerpt.text.contains("function other"));
        }
    }

    #[test]
    fn budget_preserves_complete_primary_and_discards_orphan_helpers() {
        let source = "fn primary() {\n    shared();\n}";
        let mut corpus = chunk_text("primary.rs", source);
        let first = corpus[0].clone();
        let second = chunk_text(
            "secondary.rs",
            "fn secondary() {\n    shared();\n    secondary_only();\n}",
        );
        let winner = second[0].clone();
        corpus.extend(second);
        let mut result = build_packet(&corpus, &[(first, 1.0), (winner, 0.5)], "primary");
        let primary = result.results[0].clone();
        // Use explicit related provenance to isolate budgeting from resolution.
        let helper = packet("helper.rs", "fn shared() { work(); }", "shared")
            .results
            .remove(0)
            .excerpt;
        for (name, sources) in [
            (
                "shared.rs",
                vec![
                    SourceLocation {
                        path: "primary.rs".into(),
                        line: 2,
                    },
                    SourceLocation {
                        path: "secondary.rs".into(),
                        line: 2,
                    },
                ],
            ),
            (
                "secondary_helper.rs",
                vec![SourceLocation {
                    path: "secondary.rs".into(),
                    line: 3,
                }],
            ),
        ] {
            let mut excerpt = helper.clone();
            excerpt.path = name.into();
            result.related.push(RelatedDefinition {
                excerpt,
                relation: "lexical_definition",
                ambiguous: false,
                candidate_count: 1,
                referenced_from: sources,
                target: None,
                anchor_proof: vec![],
            });
        }
        let mut expected = result.clone();
        expected.results.truncate(1);
        expected.related.truncate(1);
        expected.related[0].referenced_from.truncate(1);
        expected.truncated = true;
        let budget = serde_json::to_vec(&expected).unwrap().len();
        result.fit_to_budget(budget);
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        let primary_only = ContextPacket {
            results: vec![primary],
            related: vec![],
            truncated: true,
            omitted: true,
            dropped: vec![],
        };
        let budget = serde_json::to_vec(&primary_only).unwrap().len();
        result.fit_to_budget(budget);
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            serde_json::to_value(&primary_only).unwrap()
        );
        assert_eq!(result.results[0].excerpt.text, source);
        assert!(!result.results[0].excerpt.truncated);
        result.fit_to_budget(budget);
        assert_eq!(serde_json::to_vec(&result).unwrap().len(), budget);
        result.fit_to_budget(44);
        assert!(result.results.is_empty());
        assert!(result.related.is_empty());
        assert!(serde_json::to_vec(&result).unwrap().len() <= 44);
    }

    #[test]
    fn primary_fallback_preserves_ranked_evidence_without_claiming_a_complete_symbol() {
        for path in ["worker.rs", "worker.ts", "worker.py"] {
            let source = format!(
                "    // shipment routing destination selection\n{}\n    return selected_destination;",
                ["    record_step();"; 100].join("\n")
            );
            let winner = Chunk {
                path: path.into(),
                start_line: 101,
                end_line: 100 + source.lines().count(),
                text: source.clone(),
                lexical_score: 1.0,
            };
            let packet = build_packet(
                std::slice::from_ref(&winner),
                &[(winner.clone(), 1.0)],
                "shipment routing destination selection",
            );
            let result = &packet.results[0].excerpt;
            assert_eq!(result.start_line, winner.start_line);
            assert_eq!(result.end_line, winner.end_line);
            assert_eq!(result.text, source);
            assert!(result.symbol.is_none());
            assert!(result.truncated);
            assert!(packet.truncated);
        }
    }

    #[test]
    fn unbounded_caller_supplied_winner_keeps_the_focused_fallback() {
        let source = format!(
            "    select_destination();\n{}",
            ["    record_step();"; 300].join("\n")
        );
        let winner = Chunk {
            path: "worker.rs".into(),
            start_line: 1,
            end_line: source.lines().count(),
            text: source,
            lexical_score: 1.0,
        };
        let packet = build_packet(
            std::slice::from_ref(&winner),
            &[(winner.clone(), 1.0)],
            "select destination",
        );
        assert_eq!(
            packet.results[0].excerpt.text.lines().count(),
            EXCERPT_LINES
        );
        assert!(
            packet.results[0]
                .excerpt
                .text
                .contains("select_destination")
        );
        assert!(packet.results[0].excerpt.truncated);
    }

    #[test]
    fn oversized_primary_keeps_focus_and_exact_lines_when_shortened() {
        let source = format!(
            "fn process() {{\n{}\n    important_branch();\n{}\n}}",
            ["    work();"; 100].join("\n"),
            ["    other_work();"; 100].join("\n")
        );
        let corpus = chunk_text("process.rs", &source);
        let winner = corpus
            .iter()
            .find(|chunk| chunk.text.contains("important_branch"))
            .unwrap()
            .clone();
        let mut result = build_packet(&corpus, &[(winner, 1.0)], "important_branch");
        result.fit_to_budget(900);
        let excerpt = &result.results[0].excerpt;
        assert!(excerpt.truncated);
        assert!(excerpt.text.contains("important_branch"));
        assert_eq!(
            excerpt.text,
            source
                .lines()
                .skip(excerpt.start_line - 1)
                .take(excerpt.end_line - excerpt.start_line + 1)
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(serde_json::to_vec(&result).unwrap().len() <= 900);
    }

    #[test]
    fn same_named_implementations_in_different_files_remain_when_they_fit() {
        let mut corpus = chunk_text("first.rs", "fn process() { first(); }");
        corpus.extend(chunk_text("second.rs", "fn process() { second(); }"));
        let winners = corpus
            .iter()
            .cloned()
            .map(|chunk| (chunk, 1.0))
            .collect::<Vec<_>>();
        let result = build_packet(&corpus, &winners, "process");
        assert_eq!(result.results.len(), 2);
        assert!(result.results[0].excerpt.text.contains("first();"));
        assert!(result.results[1].excerpt.text.contains("second();"));
    }
    #[test]
    fn gaps_conflicts_and_missing_winners_do_not_fabricate_source() {
        let mut corpus = chunk_text("one.rs", "fn one() {\n do_work();\n}\n");
        let winner = corpus[0].clone();
        corpus.push(Chunk {
            path: "one.rs".into(),
            start_line: 2,
            end_line: 2,
            text: "different();".into(),
            lexical_score: 0.0,
        });
        let packet = build_packet(&corpus, &[(winner.clone(), 1.0)], "work");
        assert!(packet.results.is_empty());
        assert!(packet.truncated);
        assert!(
            build_packet(&[], &[(winner, 1.0)], "one")
                .results
                .is_empty()
        );
    }
    #[test]
    fn quoted_calls_raw_strings_and_rust_lifetimes_are_not_false_relations() {
        for (path, source) in [
            (
                "main.ts",
                "function real() {\n const x = 'prefix { false_helper() }';\n actual();\n}\n",
            ),
            (
                "main.py",
                "def real():\n    x = 'false_helper()'\n    actual()\n",
            ),
            (
                "main.rs",
                "fn real<'a>(x: &'a str, y: &'_ str) {\n let x = r###\"text \" fn false_helper() {\n } false_helper()\n \"###;\n actual();\n}\n",
            ),
        ] {
            let mut corpus = chunk_text(path, source);
            let winner = corpus[0].clone();
            let (other_path, other_source) = match path.rsplit('.').next().unwrap() {
                "ts" => (
                    "other.ts",
                    "function false_helper() {}\nfunction actual() {}\n",
                ),
                "py" => (
                    "other.py",
                    "def false_helper():\n    pass\ndef actual():\n    pass\n",
                ),
                _ => ("other.rs", "fn false_helper() {}\nfn actual() {}\n"),
            };
            corpus.extend(chunk_text(other_path, other_source));
            let packet = build_packet(&corpus, &[(winner, 1.0)], "actual");
            assert_eq!(
                packet.results[0].excerpt.symbol.as_ref().unwrap().name,
                "real",
                "{path}"
            );
            assert_eq!(packet.related.len(), 1, "{path}");
            assert_eq!(
                packet.related[0].excerpt.symbol.as_ref().unwrap().name,
                "actual",
                "{path}"
            );
        }
    }
    fn related_for_files(files: &[(&str, &str)], question: &str) -> ContextPacket {
        let mut corpus = chunk_text(files[0].0, files[0].1);
        let winner = corpus[0].clone();
        for (path, text) in &files[1..] {
            corpus.extend(chunk_text(path, text));
        }
        build_packet(&corpus, &[(winner, 1.0)], question)
    }
    #[test]
    fn qualified_and_receiver_calls_never_degrade_into_bare_names() {
        for call in [
            "urlencoding::encode()",
            "urlencoding\n :: encode()",
            "client.encode()",
            "client\n .encode()",
            "client->encode()",
            "foreign::nested::encode()",
            "foreign::Type::<T>::encode()",
        ] {
            let source = format!("fn login() {{\n {call};\n}}\n");
            let packet = related_for_files(
                &[
                    ("src/auth.rs", &source),
                    ("src/graphics.rs", "pub fn encode() {}\n"),
                ],
                "encode",
            );
            assert!(packet.related.is_empty(), "{call}");
        }
        let packet = related_for_files(
            &[
                ("src/auth.rs", "fn login() {\n urlencoding::encode();\n}\n"),
                ("src/urlencoding.rs", "pub fn encode() {}\n"),
            ],
            "encode",
        );
        assert!(
            packet.related.is_empty(),
            "a filename alone is not a local module declaration"
        );
    }
    #[test]
    fn bare_calls_do_not_choose_methods_or_other_languages() {
        for (path, source) in [
            (
                "main.rs",
                "fn main() {\n encode();\n}\nimpl Encoder {\n fn encode() {}\n}\n",
            ),
            (
                "main.py",
                "def main():\n    encode()\nclass Encoder:\n    def encode():\n        pass\n",
            ),
            (
                "main.ts",
                "function main() {\n encode();\n}\nclass Encoder {\n function encode() {}\n}\n",
            ),
        ] {
            let packet = related_for_files(&[(path, source)], "encode");
            assert!(packet.related.is_empty(), "{path}");
        }
        let packet = related_for_files(
            &[
                ("main.py", "def main():\n    encode()\n"),
                ("graphics.rs", "fn encode() {}\n"),
            ],
            "encode",
        );
        assert!(packet.related.is_empty());
    }
    #[test]
    fn local_bindings_and_parameters_block_free_function_expansion() {
        for source in [
            "fn main(encode: fn()) {\n encode();\n}\n",
            "fn main() {\n let encode = callback;\n encode();\n}\n",
            "fn main() {\n let (encode, other) = callbacks;\n encode();\n}\n",
        ] {
            let packet = related_for_files(
                &[("main.rs", source), ("encode.rs", "fn encode() {}\n")],
                "encode",
            );
            assert!(packet.related.is_empty(), "{source}");
        }
    }
    #[test]
    fn explicit_rust_paths_and_simple_import_aliases_select_only_their_module() {
        for source in [
            "fn main() {\n crate::encoding::encode();\n}\n",
            "mod encoding;\nfn main() {\n encoding::encode();\n}\n",
            "use crate::encoding::encode;\nfn main() {\n encode();\n}\n",
            "use crate::encoding::encode as write;\nfn main() {\n write();\n}\n",
            "use crate::encoding as codec;\nfn main() {\n codec::encode();\n}\n",
        ] {
            let packet = related_for_files(
                &[
                    ("src/main.rs", source),
                    ("src/encoding.rs", "pub fn encode() {}\n"),
                    ("src/graphics.rs", "pub fn encode() {}\n"),
                ],
                "encode",
            );
            assert_eq!(packet.related.len(), 1, "{source}");
            assert_eq!(
                packet.related[0].excerpt.path, "src/encoding.rs",
                "{source}"
            );
            assert!(!packet.related[0].ambiguous);
            assert_eq!(packet.related[0].candidate_count, 1);
        }
    }
    #[test]
    fn parent_module_import_retains_export_helper_and_same_file_function() {
        let source = "use super::overlay::run_overlay_only_export;\nfn run_export_job() {\n run_overlay_only_export();\n probe_source_video();\n}\n\nfn probe_source_video() {}\n";
        let mut corpus = chunk_text("src/export/job.rs", source);
        let winner = corpus
            .iter()
            .find(|chunk| chunk.text.contains("fn run_export_job"))
            .unwrap()
            .clone();
        corpus.extend(chunk_text(
            "src/export/overlay.rs",
            "pub fn run_overlay_only_export() {}\n",
        ));
        corpus.extend(chunk_text("src/other.rs", "fn probe_source_video() {}\n"));
        let packet = build_packet(&corpus, &[(winner, 1.0)], "run_export_job");
        // The short same-file helper it calls directly follows it, so it comes
        // with the match instead of taking a supporting slot.
        let primary = &packet.results[0].excerpt;
        assert_eq!((primary.start_line, primary.end_line), (2, 7));
        assert_eq!(primary.definitions, 2);
        assert!(primary.text.ends_with("fn probe_source_video() {}"));
        assert_eq!(packet.related.len(), 1);
        assert_eq!(packet.related[0].excerpt.path, "src/export/overlay.rs");
    }
    #[test]
    fn uncertain_imports_do_not_fall_back_to_unrelated_free_functions() {
        for source in [
            "use external::encode;\nfn main() {\n encode();\n}\n",
            "use external::{encode};\nfn main() {\n encode();\n}\n",
            "use external::*;\nfn main() {\n encode();\n}\n",
        ] {
            let packet = related_for_files(
                &[("main.rs", source), ("graphics.rs", "fn encode() {}\n")],
                "encode",
            );
            assert!(packet.related.is_empty(), "{source}");
        }
    }
    #[test]
    fn same_file_sibling_modules_need_an_explicit_path() {
        for (call, expected) in [("encode()", 0), ("crate::graphics::encode()", 1)] {
            let source =
                format!("mod graphics {{\n pub fn encode() {{}}\n}}\nfn main() {{\n {call};\n}}\n");
            let corpus = chunk_text("src/main.rs", &source);
            let winner = corpus
                .iter()
                .find(|chunk| chunk.text.contains("fn main"))
                .unwrap()
                .clone();
            let packet = build_packet(&corpus, &[(winner, 1.0)], "main");
            assert_eq!(packet.related.len(), expected, "{call}");
        }
    }
    #[test]
    fn multiline_imports_wildcards_and_global_bindings_block_external_names() {
        for (path, source, helper_path, helper) in [
            (
                "main.ts",
                "import {\n encode\n} from 'external';\nfunction main() {\n encode();\n}\n",
                "local.ts",
                "function encode() {}\n",
            ),
            (
                "main.ts",
                "const encode = require('external');\nfunction main() {\n encode();\n}\n",
                "local.ts",
                "function encode() {}\n",
            ),
            (
                "main.py",
                "from external import (\n    encode\n)\ndef main():\n    encode()\n",
                "local.py",
                "def encode():\n    pass\n",
            ),
            (
                "main.py",
                "from external import *\ndef main():\n    encode()\n",
                "local.py",
                "def encode():\n    pass\n",
            ),
            (
                "main.py",
                "encode = external()\ndef main():\n    encode()\n",
                "local.py",
                "def encode():\n    pass\n",
            ),
        ] {
            let packet = related_for_files(&[(path, source), (helper_path, helper)], "main");
            assert!(packet.related.is_empty(), "{source}");
        }
    }
    #[test]
    fn same_file_arrow_function_is_still_eligible() {
        let corpus = chunk_text(
            "main.ts",
            "const encode = () => {\n return 1;\n};\nfunction main() {\n encode();\n}\n",
        );
        let winner = corpus
            .iter()
            .find(|chunk| chunk.text.contains("function main"))
            .unwrap()
            .clone();
        let packet = build_packet(&corpus, &[(winner, 1.0)], "main");
        assert_eq!(packet.related.len(), 1);
        assert_eq!(
            packet.related[0].excerpt.symbol.as_ref().unwrap().name,
            "encode"
        );
    }
    #[test]
    fn query_matching_references_outrank_incidental_helpers() {
        let mut corpus = chunk_text(
            "main.rs",
            "fn export() {\n initialize();\n log_state();\n encode_video();\n}\n",
        );
        let winner = corpus[0].clone();
        for name in ["initialize", "log_state", "encode_video"] {
            corpus.extend(chunk_text(
                &format!("{name}.rs"),
                &format!("fn {name}() {{}}\n"),
            ));
        }
        let packet = build_packet(&corpus, &[(winner, 1.0)], "video encoding");
        assert_eq!(packet.related.len(), 2);
        assert_eq!(
            packet.related[0].excerpt.symbol.as_ref().unwrap().name,
            "encode_video"
        );
    }
}
