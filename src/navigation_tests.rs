use super::*;

#[test]
fn multiline_export_parser_spans_include_export_keyword() {
    let source = "export\nfunction choose(ready: boolean): string | null {\n if (!ready) return null;\n return '/ready';\n}\n";
    let facts = NavigationPreparer::default().prepare("decision.ts", source);
    assert!(facts.valid);
    assert_eq!(facts.definitions[0].start_line, 1);
    assert_eq!(facts.definitions[0].end_line, 5);
}

#[test]
fn class_members_object_members_and_default_exports_are_definitions() {
    let source = "export default class NextNodeServer extends BaseServer<Options> {\n  private handle(req: Request) {\n    const inner = () => 1;\n    return inner();\n  }\n  static create() { return new NextNodeServer(); }\n  onError = (error: Error) => { log(error); };\n}\nexport const routes = {\n  list() { return []; },\n  get: async (id: string) => id,\n  'quoted-key': () => 2,\n};\nexport default function () { return routes; }\n";
    let facts = NavigationPreparer::default().prepare("server.ts", source);
    assert!(facts.valid && !facts.partial);
    let summary = facts
        .definitions
        .iter()
        .map(|d| {
            (
                d.qualified.as_str(),
                d.kind,
                d.start_line,
                d.end_line,
                d.container,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        summary,
        vec![
            ("NextNodeServer", DefinitionKind::Class, 1, 8, None),
            (
                "NextNodeServer.handle",
                DefinitionKind::Method,
                2,
                5,
                Some(0)
            ),
            // A const arrow inside a body is a definition of its own (as
            // before), but it belongs to no container.
            ("inner", DefinitionKind::Function, 3, 3, None),
            (
                "NextNodeServer.create",
                DefinitionKind::Method,
                6,
                6,
                Some(0)
            ),
            (
                "NextNodeServer.onError",
                DefinitionKind::Method,
                7,
                7,
                Some(0)
            ),
            ("routes", DefinitionKind::Constant, 9, 13, None),
            ("routes.list", DefinitionKind::Function, 10, 10, Some(5)),
            ("routes.get", DefinitionKind::Function, 11, 11, Some(5)),
            (
                "routes.quoted-key",
                DefinitionKind::Function,
                12,
                12,
                Some(5)
            ),
            ("default", DefinitionKind::Function, 14, 14, None),
        ]
    );
    assert!(facts.definitions[0].exported());
    assert!(!facts.definitions[1].exported());
}

#[test]
fn files_with_syntax_errors_keep_definitions_and_drop_relationships() {
    let source = "import { helper } from './helper';\nexport class BaseServer {\n  handle() { return helper(); }\n}\nconst broken = ;\nexport function after() { return 2; }\n";
    let facts = NavigationPreparer::default().prepare("base.ts", source);
    assert!(facts.valid && facts.partial);
    assert!(facts.references.is_empty() && facts.imports.is_empty());
    let names = facts
        .definitions
        .iter()
        .map(|d| (d.qualified.as_str(), d.complete))
        .collect::<Vec<_>>();
    assert!(names.contains(&("BaseServer", true)));
    assert!(names.contains(&("BaseServer.handle", true)));
    assert!(names.contains(&("after", true)));
    let index = index(&[("base.ts", source)]);
    assert!(!index.is_parsed("base.ts"));
    assert_eq!(index.lookup("BaseServer").len(), 1);
    assert_eq!(index.coverage().partial_files, 1);
}

#[test]
fn lookup_by_leaf_qualified_and_case() {
    let index = index(&[
        (
            "a.ts",
            "export class Server { handle() {} }\nexport function handle() {}\n",
        ),
        (
            "b.ts",
            "export class NextNodeServer { handle() {} }\nexport const HANDLE = 1;\n",
        ),
    ]);
    assert_eq!(index.coverage().definitions, 6);
    assert_eq!(index.coverage().parsed_files, 2);
    assert_eq!(index.lookup("handle").len(), 3);
    let qualified = index.lookup_qualified("Server.handle");
    assert_eq!(qualified.len(), 1);
    assert_eq!(index.path(qualified[0]), "a.ts");
    assert_eq!(index.get(qualified[0]).qualified, "Server.handle");
    assert_eq!(index.lookup_qualified("NextNodeServer.handle").len(), 1);
    assert_eq!(index.lookup_qualified("Nope.handle").len(), 0);
    assert!(index.lookup("Handle").is_empty());
    let insensitive = index.lookup_insensitive("Handle");
    assert_eq!(insensitive.len(), 4);
    assert!(insensitive.iter().any(|r| index.get(*r).name == "HANDLE"));
}

fn summary(
    path: &str,
    source: &str,
) -> Vec<(String, DefinitionKind, usize, usize, Option<usize>, bool)> {
    let facts = NavigationPreparer::default().prepare(path, source);
    assert!(facts.valid && !facts.partial, "{path} should parse");
    assert!(facts.references.is_empty() && facts.imports.is_empty());
    facts
        .definitions
        .iter()
        .map(|d| {
            (
                d.qualified.clone(),
                d.kind,
                d.start_line,
                d.end_line,
                d.container,
                d.exported(),
            )
        })
        .collect()
}

#[test]
fn python_definitions_with_decorators_methods_and_nested_functions() {
    let source = "import os\n\nX = 1\n\n@decorator\ndef top(a, b=2):\n    def inner(): pass\n    return a\n\nclass Flask(App):\n    \"\"\"Doc.\"\"\"\n    def __init__(self, name):\n        self.name = name\n\n    @property\n    def wsgi_app(self):\n        return 1\n\n    @staticmethod\n    def _make(): pass\n\nasync def fetch(): pass\n";
    let got = summary("app.py", source);
    let want = [
        ("top", DefinitionKind::Function, 5, 8, None, true),
        ("inner", DefinitionKind::Function, 7, 7, None, true),
        ("Flask", DefinitionKind::Class, 10, 20, None, true),
        (
            "Flask.__init__",
            DefinitionKind::Method,
            12,
            13,
            Some(2),
            false,
        ),
        (
            "Flask.wsgi_app",
            DefinitionKind::Method,
            15,
            17,
            Some(2),
            true,
        ),
        (
            "Flask._make",
            DefinitionKind::Method,
            19,
            20,
            Some(2),
            false,
        ),
        ("fetch", DefinitionKind::Function, 22, 22, None, true),
    ];
    assert_eq!(
        got,
        want.map(|(q, k, s, e, c, x)| (q.to_owned(), k, s, e, c, x))
    );
    let index = NavigationIndex::new_shared([(
        "app.py",
        Arc::new(NavigationPreparer::default().prepare("app.py", source)),
    )]);
    assert_eq!(index.lookup_qualified("Flask.wsgi_app").len(), 1);
    assert!(
        !index.is_parsed("app.py"),
        "definitions only: lexical relationships stay"
    );
    assert_eq!(index.coverage().parsed_files, 1);
}

#[test]
fn go_definitions_qualify_methods_by_receiver() {
    let source = "package gin\n\ntype Context struct{ index int }\n\ntype Handler interface{ Serve() }\n\nconst Version = \"1\"\n\nfunc New() *Engine { return nil }\n\nfunc (c *Context) Next() { c.index++ }\n\nfunc (e Engine) run() {}\n";
    let got = summary("gin.go", source);
    let want = [
        ("Context", DefinitionKind::Class, 3, 3, None, true),
        ("Handler", DefinitionKind::Type, 5, 5, None, true),
        ("Version", DefinitionKind::Constant, 7, 7, None, true),
        ("New", DefinitionKind::Function, 9, 9, None, true),
        ("Context.Next", DefinitionKind::Method, 11, 11, None, true),
        ("Engine.run", DefinitionKind::Method, 13, 13, None, false),
    ];
    assert_eq!(
        got,
        want.map(|(q, k, s, e, c, x)| (q.to_owned(), k, s, e, c, x))
    );
}

#[test]
fn go_grouped_and_multi_name_constants_and_vars_are_each_definitions() {
    let source = "package gin\n\nconst Single = 1\n\nconst a, b = 1, 2\n\nconst (\n\tDebugMode = \"debug\"\n\tReleaseMode = \"release\"\n)\n\nvar (\n\tdefaultPlatform string\n\tdefaultTrustedCIDRs = []string{}\n)\n\nvar Version = \"1\"\n";
    let got = summary("mode.go", source);
    let want = [
        ("Single", DefinitionKind::Constant, 3, 3, None, true),
        ("a", DefinitionKind::Constant, 5, 5, None, false),
        ("b", DefinitionKind::Constant, 5, 5, None, false),
        ("DebugMode", DefinitionKind::Constant, 8, 8, None, true),
        ("ReleaseMode", DefinitionKind::Constant, 9, 9, None, true),
        (
            "defaultPlatform",
            DefinitionKind::Constant,
            13,
            13,
            None,
            false,
        ),
        (
            "defaultTrustedCIDRs",
            DefinitionKind::Constant,
            14,
            14,
            None,
            false,
        ),
        ("Version", DefinitionKind::Constant, 17, 17, None, true),
    ];
    assert_eq!(
        got,
        want.map(|(q, k, s, e, c, x)| (q.to_owned(), k, s, e, c, x))
    );
}

#[test]
fn rust_definitions_group_impl_members_under_their_type() {
    let source = "pub struct Searcher<'a> { x: &'a str }\npub enum Kind { A, B }\npub trait Matcher { fn find(&self) -> bool; }\nimpl<'a> Searcher<'a> {\n    pub fn new(x: &'a str) -> Self { Self { x } }\n    fn private(&self) {}\n}\nimpl Matcher for Searcher<'_> { fn find(&self) -> bool { true } }\npub fn top_level() {}\npub mod inner { pub fn nested() {} }\nconst MAX: usize = 1;\npub type Alias = u8;\nmacro_rules! m { () => {} }\n";
    let got = summary("lib.rs", source);
    let want = [
        ("Searcher", DefinitionKind::Type, 1, 1, None, true),
        ("Kind", DefinitionKind::Type, 2, 2, None, true),
        ("Matcher", DefinitionKind::Type, 3, 3, None, true),
        ("Matcher.find", DefinitionKind::Method, 3, 3, Some(2), false),
        ("Searcher", DefinitionKind::Class, 4, 7, None, true),
        ("Searcher.new", DefinitionKind::Method, 5, 5, Some(4), true),
        (
            "Searcher.private",
            DefinitionKind::Method,
            6,
            6,
            Some(4),
            false,
        ),
        ("Searcher", DefinitionKind::Class, 8, 8, None, true),
        (
            "Searcher.find",
            DefinitionKind::Method,
            8,
            8,
            Some(7),
            false,
        ),
        ("top_level", DefinitionKind::Function, 9, 9, None, true),
        ("inner", DefinitionKind::Module, 10, 10, None, true),
        ("nested", DefinitionKind::Function, 10, 10, None, true),
        ("MAX", DefinitionKind::Constant, 11, 11, None, false),
        ("Alias", DefinitionKind::Type, 12, 12, None, true),
        ("m", DefinitionKind::Function, 13, 13, None, true),
    ];
    assert_eq!(
        got,
        want.map(|(q, k, s, e, c, x)| (q.to_owned(), k, s, e, c, x))
    );
}

#[test]
fn ruby_definitions_nest_classes_in_modules_and_split_scoped_names() {
    let source = "module Discourse\n  class Upload < ActiveRecord::Base\n    def url; end\n    def self.create_for(user); end\n    private\n    def secret; end\n  end\nend\nclass Foo::Bar\n  def call; end\nend\ndef top; end\n";
    let got = summary("upload.rb", source);
    let want = [
        ("Discourse", DefinitionKind::Module, 1, 8, None, true),
        (
            "Discourse.Upload",
            DefinitionKind::Class,
            2,
            7,
            Some(0),
            true,
        ),
        (
            "Discourse.Upload.url",
            DefinitionKind::Method,
            3,
            3,
            Some(1),
            true,
        ),
        (
            "Discourse.Upload.create_for",
            DefinitionKind::Method,
            4,
            4,
            Some(1),
            true,
        ),
        (
            "Discourse.Upload.secret",
            DefinitionKind::Method,
            6,
            6,
            Some(1),
            true,
        ),
        ("Foo.Bar", DefinitionKind::Class, 9, 11, None, true),
        (
            "Foo.Bar.call",
            DefinitionKind::Method,
            10,
            10,
            Some(5),
            true,
        ),
        ("top", DefinitionKind::Function, 12, 12, None, true),
    ];
    assert_eq!(
        got,
        want.map(|(q, k, s, e, c, x)| (q.to_owned(), k, s, e, c, x))
    );
    let index = NavigationIndex::new_shared([(
        "upload.rb",
        Arc::new(NavigationPreparer::default().prepare("upload.rb", source)),
    )]);
    assert_eq!(index.lookup("Upload").len(), 1);
    assert_eq!(index.lookup_qualified("Upload.url").len(), 1);
    assert_eq!(
        index
            .lookup_qualified("Foo::Bar".replace("::", ".").as_str())
            .len(),
        1
    );
}

#[test]
fn java_definitions_nest_members_constants_and_enum_values() {
    let source = "package io.javalin;\n\nimport java.util.List;\n\n@Component\npublic class Javalin implements AutoCloseable {\n    public static final int DEFAULT_PORT = 8080;\n    private int port;\n\n    public Javalin(int port) { this.port = port; }\n\n    @Override\n    public Javalin start() { return this; }\n\n    private void stop() {}\n\n    public static class Config { public boolean debug; }\n\n    public enum Mode { DEV, PROD; public String label() { return name(); } }\n}\n\ninterface Handler {\n    int LIMIT = 1;\n    void handle(Context ctx);\n}\n\nrecord Point(int x, int y) {}\n";
    let got = summary("Javalin.java", source);
    let want = [
        ("Javalin", DefinitionKind::Class, 5, 20, None, true),
        (
            "Javalin.DEFAULT_PORT",
            DefinitionKind::Constant,
            7,
            7,
            Some(0),
            true,
        ),
        (
            "Javalin.Javalin",
            DefinitionKind::Method,
            10,
            10,
            Some(0),
            true,
        ),
        (
            "Javalin.start",
            DefinitionKind::Method,
            12,
            13,
            Some(0),
            true,
        ),
        (
            "Javalin.stop",
            DefinitionKind::Method,
            15,
            15,
            Some(0),
            false,
        ),
        (
            "Javalin.Config",
            DefinitionKind::Class,
            17,
            17,
            Some(0),
            true,
        ),
        ("Javalin.Mode", DefinitionKind::Class, 19, 19, Some(0), true),
        (
            "Javalin.Mode.DEV",
            DefinitionKind::Constant,
            19,
            19,
            Some(6),
            true,
        ),
        (
            "Javalin.Mode.PROD",
            DefinitionKind::Constant,
            19,
            19,
            Some(6),
            true,
        ),
        (
            "Javalin.Mode.label",
            DefinitionKind::Method,
            19,
            19,
            Some(6),
            true,
        ),
        ("Handler", DefinitionKind::Type, 22, 25, None, false),
        (
            "Handler.LIMIT",
            DefinitionKind::Constant,
            23,
            23,
            Some(10),
            true,
        ),
        (
            "Handler.handle",
            DefinitionKind::Method,
            24,
            24,
            Some(10),
            true,
        ),
        ("Point", DefinitionKind::Class, 27, 27, None, false),
    ];
    assert_eq!(
        got,
        want.map(|(q, k, s, e, c, x)| (q.to_owned(), k, s, e, c, x))
    );
    let index = NavigationIndex::new_shared([(
        "Javalin.java",
        Arc::new(NavigationPreparer::default().prepare("Javalin.java", source)),
    )]);
    assert_eq!(index.lookup("start").len(), 1);
    assert_eq!(index.lookup_qualified("Javalin.start").len(), 1);
    assert_eq!(index.lookup_qualified("Mode.DEV").len(), 1);
}

#[test]
fn kotlin_definitions_cover_classes_objects_properties_and_enums() {
    let source = "package io.javalin\n\nimport java.util.List\n\nconst val DEFAULT_PORT = 8080\n\nclass JavalinConfig(val port: Int) {\n    @JvmField val routes = Routes()\n    var started = false\n\n    fun start(): JavalinConfig {\n        val local = 1\n        return this\n    }\n\n    private fun stop() {}\n\n    constructor() : this(0)\n\n    companion object {\n        @JvmStatic fun create() = JavalinConfig()\n    }\n\n    inner class Http {\n        fun bind() {}\n    }\n}\n\ninterface Handler {\n    fun handle(ctx: Context)\n}\n\nobject Defaults {\n    val limit = 1\n}\n\nenum class Mode {\n    DEV,\n    PROD\n}\n\ntypealias Ctx = Context\n\ninternal fun helper() = 1\n";
    let got = summary("JavalinConfig.kt", source);
    let want = [
        ("DEFAULT_PORT", DefinitionKind::Constant, 5, 5, None, true),
        ("JavalinConfig", DefinitionKind::Class, 7, 27, None, true),
        (
            "JavalinConfig.routes",
            DefinitionKind::Constant,
            8,
            8,
            Some(1),
            true,
        ),
        (
            "JavalinConfig.started",
            DefinitionKind::Constant,
            9,
            9,
            Some(1),
            true,
        ),
        (
            "JavalinConfig.start",
            DefinitionKind::Method,
            11,
            14,
            Some(1),
            true,
        ),
        (
            "JavalinConfig.stop",
            DefinitionKind::Method,
            16,
            16,
            Some(1),
            false,
        ),
        (
            "JavalinConfig.JavalinConfig",
            DefinitionKind::Method,
            18,
            18,
            Some(1),
            true,
        ),
        (
            "JavalinConfig.create",
            DefinitionKind::Method,
            21,
            21,
            Some(1),
            true,
        ),
        (
            "JavalinConfig.Http",
            DefinitionKind::Class,
            24,
            26,
            Some(1),
            true,
        ),
        (
            "JavalinConfig.Http.bind",
            DefinitionKind::Method,
            25,
            25,
            Some(8),
            true,
        ),
        ("Handler", DefinitionKind::Type, 29, 31, None, true),
        (
            "Handler.handle",
            DefinitionKind::Method,
            30,
            30,
            Some(10),
            true,
        ),
        ("Defaults", DefinitionKind::Class, 33, 35, None, true),
        (
            "Defaults.limit",
            DefinitionKind::Constant,
            34,
            34,
            Some(12),
            true,
        ),
        ("Mode", DefinitionKind::Class, 37, 40, None, true),
        ("Mode.DEV", DefinitionKind::Constant, 38, 38, Some(14), true),
        (
            "Mode.PROD",
            DefinitionKind::Constant,
            39,
            39,
            Some(14),
            true,
        ),
        ("Ctx", DefinitionKind::Type, 42, 42, None, true),
        ("helper", DefinitionKind::Function, 44, 44, None, false),
    ];
    assert_eq!(
        got,
        want.map(|(q, k, s, e, c, x)| (q.to_owned(), k, s, e, c, x))
    );
}

fn index(files: &[(&str, &str)]) -> NavigationIndex {
    let mut preparer = NavigationPreparer::default();
    let facts = files
        .iter()
        .map(|(path, text)| (*path, Arc::new(preparer.prepare(path, text))))
        .collect::<Vec<_>>();
    NavigationIndex::new_shared(facts)
}
#[test]
fn validators_types_and_union_return_functions_have_real_bounds() {
    let text = "const CursorSchema = schema.object({ id: schema.string() });\ntype Cursor = { id: string };\nexport function decode(value: string): Cursor | null {\n  const parsed = CursorSchema.safeParse(value);\n  return parsed.success ? parsed.data : null;\n}\n";
    let index = index(&[("decode.ts", text)]);
    let function = index.definition("decode.ts", 3).unwrap();
    assert_eq!(
        (function.start_line, function.end_line, function.complete),
        (3, 6, true)
    );
    let related = index.related("decode.ts", 3, 6, "decode cursor", 2);
    assert_eq!(related.len(), 2);
    assert!(
        related
            .iter()
            .any(|r| r.name == "CursorSchema" && r.kind == DefinitionKind::Constant)
    );
    assert!(
        related
            .iter()
            .any(|r| r.name == "Cursor" && r.kind == DefinitionKind::Type)
    );
}
#[test]
fn named_import_aliases_find_incoming_callers() {
    let index = index(&[
        (
            "lib/access.ts",
            "export function destination(user: User): string | null { return user.path; }",
        ),
        (
            "routes/page.ts",
            "import { destination as pick } from '../lib/access.js';\nexport async function loader() {\n return pick(user);\n}",
        ),
        (
            "other.ts",
            "export function destination() { return 'wrong'; }",
        ),
    ]);
    let related = index.related("lib/access.ts", 1, 1, "destination route", 2);
    assert_eq!(related.len(), 1);
    assert_eq!(related[0].path, "routes/page.ts");
    assert_eq!(related[0].relation, Relation::Caller);
    assert_eq!(related[0].reference_line, 3);
    assert_eq!(related[0].name, "loader");
    assert_eq!((related[0].start_line, related[0].end_line), (2, 4));
}
#[test]
fn relative_index_imports_resolve_but_duplicate_extensions_abstain() {
    let files = [
        (
            "src/main.ts",
            "import { validate } from './validation';\nexport function run() { return validate(value); }",
        ),
        (
            "src/validation/index.ts",
            "export function validate(value: unknown) { return value; }",
        ),
    ];
    assert_eq!(
        index(&files)
            .related("src/main.ts", 2, 2, "validate", 2)
            .len(),
        1
    );
    let mut ambiguous = files.to_vec();
    ambiguous.push(("src/validation.ts", "export function validate() {}"));
    assert!(
        index(&ambiguous)
            .related("src/main.ts", 2, 2, "validate", 2)
            .is_empty()
    );
}
#[test]
fn comments_strings_properties_and_shadowed_imports_are_not_calls() {
    let sources = [
        "import { check } from './check';\nexport function run(check: () => void) { check(); }",
        "import { check } from './check';\nexport function run() { const check = other; check(); }",
        "import { check } from './check';\nexport function run() { // check()\n return 'check()'; }",
        "import { check } from './check';\nexport function run() { return object.check(); }",
        "import { check } from './check';\nexport function run({check}: Props) { return check(); }",
    ];
    for source in sources {
        let index = index(&[
            ("caller.ts", source),
            ("check.ts", "export function check() {}"),
        ]);
        assert!(
            index.related("check.ts", 1, 1, "check", 2).is_empty(),
            "{source}"
        );
    }
}
#[test]
fn type_only_import_never_creates_value_dependency() {
    let index = index(&[
        (
            "main.ts",
            "import type { Cursor } from './types';\nexport function decode(): Cursor { return Cursor(); }",
        ),
        ("types.ts", "export type Cursor = { id: string };"),
    ]);
    let related = index.related("main.ts", 2, 2, "decode cursor", 2);
    assert_eq!(related.len(), 1);
    assert_eq!(related[0].kind, DefinitionKind::Type);
    let facts = index.files[*index.paths.get("main.ts").unwrap()].1.facts();
    assert!(!facts.references.iter().any(|r| r.is_call));
}
#[test]
fn own_nearest_jsonc_alias_config_is_used_and_unknown_extends_abstains() {
    let source = "import { choose } from '~/rules';\nexport const loader = () => choose();";
    let base = [
        ("apps/web/routes/home.ts", source),
        ("apps/web/app/rules.ts", "export function choose() {}"),
        (
            "apps/web/tsconfig.json",
            "{ // config\n \"compilerOptions\": {\"paths\": {\"~/*\": [\"./app/*\"],},},}",
        ),
    ];
    let index = index(&base);
    assert_eq!(
        index
            .related("apps/web/app/rules.ts", 1, 1, "route", 2)
            .len(),
        1
    );
    let mut inherited = base;
    inherited[2].1 =
        "{\"extends\":\"@shared/config\",\"compilerOptions\":{\"paths\":{\"~/*\":[\"./app/*\"]}}}";
    assert!(
        super::tests::index(&inherited)
            .related("apps/web/app/rules.ts", 1, 1, "route", 2)
            .is_empty()
    );
    inherited[2].1 = "{\"extends\":\"@shared/config\",\"compilerOptions\":{\"baseUrl\":\".\",\"paths\":{\"~/*\":[\"./app/*\"]}}}";
    assert_eq!(
        super::tests::index(&inherited)
            .related("apps/web/app/rules.ts", 1, 1, "route", 2)
            .len(),
        1
    );
}
#[test]
fn unresolved_imports_never_fall_back_to_same_name() {
    for import in [
        "import { helper } from '@external/package';",
        "import { helper } from './barrel';",
        "import * as helper from './target';",
    ] {
        let source = format!("{import}\nexport function run() {{ return helper(); }}");
        let index = index(&[
            ("main.ts", &source),
            ("target.ts", "export function helper() {}"),
            ("barrel.ts", "export { helper } from './target';"),
        ]);
        assert!(
            index.related("main.ts", 2, 2, "helper", 2).is_empty(),
            "{import}"
        );
    }
}
#[test]
fn invalid_syntax_is_not_used_as_semantic_evidence() {
    let index = index(&[
        ("bad.ts", "export function bad( { helper()"),
        ("helper.ts", "export function helper() {}"),
    ]);
    assert!(index.definitions("bad.ts").is_empty());
    assert!(index.related("bad.ts", 1, 1, "helper", 2).is_empty());
}
#[test]
fn cache_roundtrip_binds_facts_to_fresh_path_and_content() {
    let text = "export function decode() { return 1; }";
    let facts = NavigationPreparer::default().prepare("a.ts", text);
    let serialized = postcard::to_allocvec(&facts).unwrap();
    let restored: FileFacts = postcard::from_bytes(&serialized).unwrap();
    assert!(restored.matches_source("a.ts", text));
    assert!(!restored.matches_source("b.ts", text));
    assert!(!restored.matches_source("a.ts", &text.replace('1', "2")));
}

#[test]
fn captured_digests_preserve_identity_and_structural_validation() {
    let text = "export function decode() {\n return 1;\n}\n";
    let facts = NavigationPreparer::default().prepare("a.ts", text);
    let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    assert!(facts.matches_captured_source("a.ts", text.len(), &digest));
    assert!(!facts.matches_captured_source("b.ts", text.len(), &digest));
    assert!(!facts.matches_captured_source("a.ts", text.len() + 1, &digest));
    let changed: [u8; 32] = Sha256::digest(text.replace('1', "2").as_bytes()).into();
    assert!(!facts.matches_captured_source("a.ts", text.len(), &changed));
    let mut invalid = facts.clone();
    invalid.definitions[0].end_byte = text.len() + 1;
    assert!(!invalid.matches_captured_source("a.ts", text.len(), &digest));
    let mut invalid = facts;
    invalid.lines = 0;
    assert!(!invalid.matches_captured_source("a.ts", text.len(), &digest));
}
#[test]
fn default_exports_and_tsx_callers_work_without_jsx_name_guesses() {
    let index = index(&[
        ("get.js", "export default function load() { return 1; }"),
        (
            "view.tsx",
            "import load from './get.js';\nexport const View = () => { const value = load(); return <div>{value}</div>; };",
        ),
    ]);
    let related = index.related("get.js", 1, 1, "view", 2);
    assert_eq!(related.len(), 1);
    assert_eq!(related[0].name, "View");
}

#[test]
fn deep_syntax_and_oversized_sources_fall_back_without_partial_facts() {
    let text = format!(
        "export function run() {{ return {}1{}; }}",
        "(".repeat(300),
        ")".repeat(300)
    );
    let facts = NavigationPreparer::default().prepare("nested.ts", &text);
    assert!(!facts.valid);
    assert!(facts.definitions.is_empty());
    assert!(facts.references.is_empty());
    assert!(facts.matches_source("nested.ts", &text));
    let huge = format!(
        "export function run() {{}}\n{}",
        " ".repeat(PARSED_FILE_BYTES)
    );
    assert!(
        NavigationPreparer::default()
            .prepare("large.ts", &huge)
            .definitions
            .is_empty()
    );
}

#[test]
fn type_and_value_namespaces_resolve_independently() {
    let index = index(&[(
        "main.ts",
        "type Cursor = { id: string };\nconst Cursor = schema.string();\nexport function decode(value: Cursor) { return Cursor.parse(value); }",
    )]);
    let related = index.related("main.ts", 3, 3, "cursor", 8);
    assert_eq!(related.len(), 2);
    assert!(
        related
            .iter()
            .any(|r| r.kind == DefinitionKind::Type && r.start_line == 1)
    );
    assert!(
        related
            .iter()
            .any(|r| r.kind == DefinitionKind::Constant && r.start_line == 2)
    );
}

#[test]
fn enclosing_callers_are_not_attributed_to_an_unrelated_nested_callback() {
    let index = index(&[
        ("target.ts", "export function target() {}"),
        (
            "caller.ts",
            "import { target } from './target';\nexport function outer() {\n  [1].map(() => target());\n}",
        ),
    ]);
    // An anonymous callback has no independently bounded named declaration.
    // Its call is deliberately omitted instead of being asserted as outer's.
    assert!(index.related("target.ts", 1, 1, "target", 2).is_empty());
}

#[test]
fn symbol_relevance_and_runtime_ties_beat_broad_filename_matches() {
    let index = index(&[
        (
            "src/stream.ts",
            "import { FrameValidator, EncodedFrameValidator } from './rules';\ntype FrameShape = { id: string };\ntype FrameResult = FrameShape | null;\nexport function decode(value: FrameShape): FrameResult {\n const decoded = EncodedFrameValidator.parse(value);\n return FrameValidator.parse(decoded);\n}",
        ),
        (
            "src/rules.ts",
            "export const FrameValidator = objectRule({ id: validIdentifier() });\nexport const EncodedFrameValidator = encodedStringRule();",
        ),
    ]);
    let related = index.related(
        "src/stream.ts",
        4,
        7,
        "how does stream decode an encoded frame",
        2,
    );
    assert_eq!(
        related.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
        ["EncodedFrameValidator", "FrameValidator"]
    );
    let explicit = index.related("src/stream.ts", 4, 7, "what is FrameShape", 2);
    assert_eq!(explicit[0].name, "FrameShape");
    assert_eq!(explicit[0].kind, DefinitionKind::Type);
}

#[test]
fn descriptive_caller_does_not_displace_direct_runtime_evidence() {
    let index = index(&[
        (
            "src/decode.ts",
            "import { FrameValidator, EncodedFrameValidator } from './rules';\nexport function decode(value: string) {\n const decoded = EncodedFrameValidator.parse(value);\n return FrameValidator.parse(decoded);\n}",
        ),
        (
            "src/rules.ts",
            "export const FrameValidator = objectRule({ id: validIdentifier() });\nexport const EncodedFrameValidator = encodedStringRule();",
        ),
        (
            "src/query.ts",
            "import { decode } from './decode';\nexport function queryStreamEvents() { return decode(input); }",
        ),
    ]);
    let related = index.related(
        "src/decode.ts",
        2,
        5,
        "how do stream events decode encoded frame",
        2,
    );
    assert_eq!(related.len(), 2);
    assert!(related.iter().all(|r| r.relation == Relation::Definition));
    assert!(related.iter().any(|r| r.name == "FrameValidator"));
    assert!(related.iter().any(|r| r.name == "EncodedFrameValidator"));
    let explicit = index.related("src/decode.ts", 2, 5, "show queryStreamEvents", 2);
    assert_eq!(explicit[0].name, "queryStreamEvents");
    assert_eq!(explicit[0].relation, Relation::Caller);
}

#[test]
fn packed_facts_unpack_on_use_and_damaged_ones_read_as_a_file_without_facts() {
    let text = "export function decode() { return helper(); }\nfunction helper() { return 1; }\n";
    let facts = NavigationPreparer::default().prepare("main.ts", text);
    assert!(facts.valid && facts.definitions.len() == 2);
    let packed = PackedFacts::pack(&facts);
    assert_eq!(packed.summary(), facts.summary());
    assert!(packed.matches_captured_source(text.len(), &Sha256::digest(text.as_bytes()).into()));
    assert!(!packed.matches_captured_source(text.len() + 1, &[0; 32]));
    assert_eq!(packed.facts().definitions.len(), 2);
    let (summary, saved) = packed.saved();
    let restored = PackedFacts::from_saved(summary.to_vec(), saved.to_vec());
    assert_eq!(
        serde_json::to_value(restored.facts()).unwrap(),
        serde_json::to_value(&facts).unwrap()
    );

    // The summary says two definitions; the facts will not unpack.
    let damaged = Arc::new(PackedFacts::from_saved(summary.to_vec(), vec![0xff; 9]));
    let index = NavigationIndex::new_packed([("main.ts", damaged)]);
    assert!(index.is_parsed("main.ts"));
    let found = index.lookup("decode");
    assert_eq!(found.len(), 1);
    // Nothing panics; the file reads as one without facts.
    assert_eq!(index.get(found[0]).name, "");
    assert!(index.definitions("main.ts").is_empty());
    assert!(index.definition("main.ts", 1).is_none());
    assert!(
        index
            .related("main.ts", 1, 2, "decode helper", 4)
            .is_empty()
    );
    assert_eq!(index.all_definitions().count(), 0);
    // Facts that unpack but are not well formed are refused too.
    let mut broken = facts.clone();
    broken.definitions[0].end_line = usize::MAX;
    let refused = PackedFacts::pack(&broken);
    assert!(refused.facts().definitions.is_empty());
}

#[test]
fn names_that_differ_only_by_case_are_found_lower_case_first_then_as_entered() {
    let mut preparer = NavigationPreparer::default();
    let files = [
        (
            "a.ts",
            "export function fooBar() {}\nexport function FOOBAR() {}\nexport function other() {}\n",
        ),
        ("b.ts", "export function foobar() {}\nexport function fooBar() {}\n"),
        ("c.ts", "export function FooBar() {}\n"),
    ]
    .map(|(path, source)| (path, preparer.prepare(path, source)));
    let index = NavigationIndex::new(files.iter().map(|(path, facts)| (*path, facts)));
    let found = |refs: &[DefinitionRef]| -> Vec<(String, String)> {
        refs.iter()
            .map(|reference| {
                (
                    index.path(*reference).to_owned(),
                    index.get(*reference).name.clone(),
                )
            })
            .collect()
    };
    let pair = |path: &str, name: &str| (path.to_owned(), name.to_owned());
    // An exact name: its definitions in path order.
    assert_eq!(
        found(index.lookup("fooBar")),
        [pair("a.ts", "fooBar"), pair("b.ts", "fooBar")]
    );
    assert!(index.lookup("foo").is_empty());
    assert!(index.lookup("fooBarBaz").is_empty());
    assert!(index.lookup("").is_empty());
    // Ignoring case: the all-lower-case name first, then the others in the
    // order they first appear.
    for asked in ["FooBAR", "foobar", "FOOBAR"] {
        assert_eq!(
            found(&index.lookup_insensitive(asked)),
            [
                pair("b.ts", "foobar"),
                pair("a.ts", "fooBar"),
                pair("b.ts", "fooBar"),
                pair("a.ts", "FOOBAR"),
                pair("c.ts", "FooBar"),
            ],
            "{asked}"
        );
    }
    assert_eq!(
        found(&index.lookup_insensitive("OTHER")),
        [pair("a.ts", "other")]
    );
    assert!(index.lookup_insensitive("foo").is_empty());
}
