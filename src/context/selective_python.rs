//! Narrow lexical ownership proof for Python self.method uses. This does not
//! resolve arbitrary receivers, inherited methods, decorators or dynamic dispatch.
//! Missing/ambiguous evidence means retain the old inclusion link.
use super::*;
use std::time::{Duration, Instant};
use tree_sitter::{Node, ParseOptions, Parser};

#[derive(Default)]
pub(super) struct PythonScopes {
    files: HashMap<String, Facts>,
}
struct Decl {
    name: String,
    line: usize,
    key: usize,
    plain_method: bool,
}
struct Use {
    name: String,
    line: usize,
    method: Option<usize>,
}
struct Facts {
    declarations: Vec<Decl>,
    uses: Vec<Use>,
}
fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}
fn class_of(method: Node<'_>) -> Option<Node<'_>> {
    let block = method.parent()?;
    let class = block.parent()?;
    (block.kind() == "block"
        && class.kind() == "class_definition"
        && class
            .parent()
            .is_none_or(|n| n.kind() != "decorated_definition"))
    .then_some(class)
}
fn plain_method(method: Node<'_>, source: &str) -> bool {
    if class_of(method).is_none() {
        return false;
    }
    let Some(parameters) = method.child_by_field_name("parameters") else {
        return false;
    };
    let Some(first) = parameters.named_child(0) else {
        return false;
    };
    // Unknown receiver conventions and decorated/static/class methods abstain.
    first.kind() == "identifier" && text(first, source) == "self"
}
fn contains_self(node: Node<'_>, source: &str) -> bool {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if n.kind() == "identifier" && text(n, source) == "self" {
            return true;
        }
        let mut cursor = n.walk();
        stack.extend(n.named_children(&mut cursor));
    }
    false
}
fn rebinds_receiver(method: Node<'_>, source: &str) -> bool {
    let mut stack = vec![method];
    while let Some(node) = stack.pop() {
        let target = match node.kind() {
            "assignment"
            | "augmented_assignment"
            | "named_expression"
            | "for_statement"
            | "for_in_clause" => node
                .child_by_field_name("left")
                .or_else(|| node.child_by_field_name("name")),
            "as_pattern" => node.child_by_field_name("alias"),
            "delete_statement" => Some(node),
            _ => None,
        };
        // self.attr writes don't rebind self. Complex destructuring abstains.
        if target.is_some_and(|n| n.kind() != "attribute" && contains_self(n, source)) {
            return true;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    false
}
fn self_method(use_node: Node<'_>, source: &str) -> Option<usize> {
    let attribute = use_node.parent()?;
    if attribute.kind() != "attribute"
        || attribute.child_by_field_name("attribute")? != use_node
        || text(attribute.child_by_field_name("object")?, source) != "self"
    {
        return None;
    }
    let mut owner = attribute;
    loop {
        owner = owner.parent()?;
        if matches!(owner.kind(), "lambda" | "class_definition") {
            return None;
        }
        if owner.kind() == "function_definition" {
            break;
        }
    }
    if !plain_method(owner, source) || rebinds_receiver(owner, source) {
        return None;
    }
    let class = class_of(owner)?;
    let body = class.child_by_field_name("body")?;
    let name = text(use_node, source);
    let mut target = None;
    let mut cursor = body.walk();
    for member in body.named_children(&mut cursor) {
        let method = if member.kind() == "decorated_definition" {
            member.child_by_field_name("definition")?
        } else {
            member
        };
        if method.kind() == "function_definition" {
            let method_name = text(method.child_by_field_name("name")?, source);
            if matches!(method_name, "__getattribute__" | "__getattr__") {
                return None;
            }
            if method_name == name {
                if target.is_some() || !plain_method(method, source) {
                    return None;
                }
                target = Some(method.start_byte());
            }
        } else if member.kind() != "expression_statement"
            || member.named_child(0).is_some_and(|n| n.kind() != "string")
        {
            // Class assignments, conditional definitions, metaprogramming, etc.
            // are not proof that a method name still binds the local definition.
            return None;
        }
    }
    target
}

impl PythonScopes {
    pub(super) fn new(corpus: &[Chunk], wanted: &HashSet<String>) -> Self {
        let mut scopes = Self::default();
        for path in wanted.iter().filter(|p| p.ends_with(".py")) {
            if let Some(facts) = Self::parse(corpus, path) {
                scopes.files.insert(path.clone(), facts);
            }
        }
        scopes
    }
    fn parse(corpus: &[Chunk], path: &str) -> Option<Facts> {
        let started = Instant::now();
        let mut lines = BTreeMap::new();
        let mut bytes = 0;
        for chunk in corpus.iter().filter(|c| c.path == path) {
            bytes += chunk.text.len();
            if bytes > crate::navigation::PARSED_FILE_BYTES
                || started.elapsed() > Duration::from_millis(50)
            {
                return None;
            }
            for (line, value) in crate::search::chunk_lines(chunk)? {
                if lines.insert(line, value).is_some_and(|old| old != value) {
                    return None;
                }
            }
        }
        if lines.is_empty() || *lines.last_key_value()?.0 != lines.len() || lines.len() > 32_768 {
            return None;
        }
        let source = lines.values().copied().collect::<Vec<_>>().join("\n");
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .ok()?;
        let mut cancel =
            |_: &tree_sitter::ParseState| started.elapsed() > Duration::from_millis(50);
        let mut read = |offset: usize, _: tree_sitter::Point| &source.as_bytes()[offset..];
        let tree = parser.parse_with_options(
            &mut read,
            None,
            Some(ParseOptions::new().progress_callback(&mut cancel)),
        )?;
        if tree.root_node().has_error() {
            return None;
        }
        let mut facts = Facts {
            declarations: vec![],
            uses: vec![],
        };
        let mut stack = vec![tree.root_node()];
        let mut visited = 0;
        while let Some(node) = stack.pop() {
            visited += 1;
            if visited > 32_768 || started.elapsed() > Duration::from_millis(50) {
                return None;
            }
            if matches!(node.kind(), "class_definition" | "function_definition") {
                let name = node.child_by_field_name("name")?;
                facts.declarations.push(Decl {
                    name: text(name, &source).into(),
                    line: name.start_position().row + 1,
                    key: node.start_byte(),
                    plain_method: node.kind() == "function_definition"
                        && plain_method(node, &source),
                });
            }
            if node.kind() == "identifier"
                && !node.parent().is_some_and(|parent| {
                    matches!(parent.kind(), "class_definition" | "function_definition")
                        && parent.child_by_field_name("name") == Some(node)
                })
            {
                facts.uses.push(Use {
                    name: text(node, &source).into(),
                    line: node.start_position().row + 1,
                    method: self_method(node, &source),
                });
            }
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
        }
        Some(facts)
    }
    /// True only when EVERY occurrence of this otherwise-matching name resolves
    /// lexically to a different local class method than the target declaration.
    pub(super) fn only_other_methods(&self, from: &Chunk, to: &Chunk, name: &str) -> bool {
        let (Some(source), Some(target)) = (self.files.get(&from.path), self.files.get(&to.path))
        else {
            return false;
        };
        let declarations: Vec<_> = target
            .declarations
            .iter()
            .filter(|d| d.name == name && (to.start_line..=to.end_line).contains(&d.line))
            .collect();
        if declarations.is_empty() || declarations.iter().any(|d| !d.plain_method) {
            return false;
        }
        let uses: Vec<_> = source
            .uses
            .iter()
            .filter(|u| u.name == name && (from.start_line..=from.end_line).contains(&u.line))
            .collect();
        !uses.is_empty()
            && uses.iter().all(|u| {
                u.method.is_some_and(|key| {
                    from.path != to.path || declarations.iter().all(|d| d.key != key)
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SOURCE: &str = "class First:\n    def render(self, value):\n        return self._helper(value)\n    def _helper(self, value):\n        return value\n\nclass Second:\n    def render(self, value):\n        return self._helper(value)\n    def _helper(self, value):\n        return value\n";
    fn slice(path: &str, source: &str, start: usize, end: usize) -> Chunk {
        Chunk {
            path: path.into(),
            start_line: start,
            end_line: end,
            text: source
                .split('\n')
                .skip(start - 1)
                .take(end - start + 1)
                .collect::<Vec<_>>()
                .join("\n"),
            lexical_score: 0.0,
        }
    }
    fn scopes(path: &str, source: &str) -> PythonScopes {
        PythonScopes::new(
            &[slice(path, source, 1, source.split('\n').count())],
            &HashSet::from([path.into()]),
        )
    }
    #[test]
    fn distinguishes_identical_names_in_two_classes_in_both_directions() {
        let scope = scopes("a.py", SOURCE);
        let a = slice("a.py", SOURCE, 1, 5);
        let b = slice("a.py", SOURCE, 7, 11);
        assert!(scope.only_other_methods(&a, &b, "_helper"));
        assert!(scope.only_other_methods(&b, &a, "_helper"));
        let own_helper = slice("a.py", SOURCE, 4, 5);
        assert!(!scope.only_other_methods(&a, &own_helper, "_helper"));
    }
    #[test]
    fn unknown_receivers_inheritance_decorators_and_rebinding_abstain() {
        let variants=[
            SOURCE.replace("return self._helper(value)","return other._helper(value)"),
            SOURCE.replace("class Second:","class Second(First):").replacen("    def _helper(self, value):\n        return value", "",1),
            SOURCE.replace("    def render(self, value):", "    @wrapper\n    def render(self, value):"),
            SOURCE.replace("        return self._helper(value)", "        self = replacement\n        return self._helper(value)"),
            SOURCE.replace("        return self._helper(value)", "        def nested(self):\n            return self._helper(value)\n        return nested(value)"),
            SOURCE.replace("class First:","@decorate\nclass First:"),
            SOURCE.replace("    def _helper(self, value):", "    @property\n    def _helper(self, value):"),
        ];
        for source in variants {
            let split = source
                .split('\n')
                .position(|l| l.starts_with("class Second"))
                .unwrap()
                + 1;
            let a = slice("a.py", &source, 1, split - 1);
            let b = slice("a.py", &source, split, source.split('\n').count());
            let scope = scopes("a.py", &source);
            assert!(!scope.only_other_methods(&a, &b, "_helper"), "{source}");
        }
    }
    #[test]
    fn a_bare_or_explicit_class_use_keeps_a_possible_real_connection() {
        let source = SOURCE.replace(
            "        return self._helper(value)\n    def _helper",
            "        external = First._helper\n        return self._helper(value)\n    def _helper",
        );
        let split = source
            .split('\n')
            .position(|l| l == "class Second:")
            .unwrap()
            + 1;
        assert!(!scopes("a.py", &source).only_other_methods(
            &slice("a.py", &source, split, source.split('\n').count()),
            &slice("a.py", &source, 1, split - 1),
            "_helper"
        ));
    }
    #[test]
    fn partial_conflicting_or_invalid_source_never_suppresses_a_link() {
        let a = slice("a.py", SOURCE, 1, 5);
        let b = slice("a.py", SOURCE, 7, 11);
        let wanted = HashSet::from(["a.py".into()]);
        assert!(
            !PythonScopes::new(std::slice::from_ref(&b), &wanted)
                .only_other_methods(&b, &a, "_helper")
        );
        let full = slice("a.py", SOURCE, 1, SOURCE.split('\n').count());
        let mut conflict = full.clone();
        conflict.text = conflict.text.replace("class First:", "class Other:");
        assert!(
            !PythonScopes::new(&[full, conflict], &wanted).only_other_methods(&b, &a, "_helper")
        );
        assert!(
            !scopes("a.py", &SOURCE.replace("return value", "return ("))
                .only_other_methods(&b, &a, "_helper")
        );
    }
}
