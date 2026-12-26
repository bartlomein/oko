//! Project-scoped setup for Codex, Claude Code, OpenCode, Pi, Cursor
//! and Antigravity. Never writes
//! credentials to configuration files.
use anyhow::{Context, Result, bail};
use rmcp::ServiceExt;
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use toml_edit::{DocumentMut, Item, Table, value};

const USAGE: &str = "Usage: oko setup [--client codex|claude|opencode|pi|cursor|antigravity|all] [--root DIRECTORY]\n                 [--no-jev] [--no-instructions] [--no-hooks] [--no-prefetch]\n                 [--install-dir DIRECTORY] [--quiet]\n\nSet up Oko in the chosen project (default: current directory) for one or more\ncoding tools (default: codex; separate several with commas, or use all).\nInstalls a stable copy, checks MCP, then connects each tool:\n  codex     updates .codex/config.toml\n  claude    runs `claude mcp add-json --scope local` (needs the claude command)\n  opencode  updates opencode.json (OpenCode 1 and 2)\n  pi        updates .pi/mcp.json (Pi 1.0+)\n  cursor    updates .cursor/mcp.json, .cursor/hooks.json and .cursor/cli.json\n  antigravity  updates .agents/mcp_config.json and .agents/hooks.json\nAdds a managed search section to the instructions each tool reads (AGENTS.md,\nand CLAUDE.md for Claude Code) unless --no-instructions is set.\nFor Claude Code it also adds hooks and a permission rule in\n.claude/settings.local.json so the agent and its subagents know Oko is loaded.\nFor all six it adds a prompt hook through which Oko answers a code question\nbefore the agent's first turn (--no-prefetch skips that one; --no-hooks skips\nevery hook).\n--no-jev sets up local-only search without credentials or network calls.\n--install-dir overrides the per-user application bin directory; `oko upgrade`\nrefreshes every project set up with the copy there.\n--quiet prints only errors.";
const MANAGED: &str = "# Managed by oko setup";
const START: &str = "<!-- oko:search:start -->";
const END: &str = "<!-- oko:search:end -->";
// One file, so the benchmark measures the text users receive. It follows the
// pattern OpenAI documents for its coding models: when to use the tool, what
// its output is, a stop rule, and good and bad examples. A sentence in an MCP
// tool description did not change their behaviour; project instructions are
// where these agents look.
const GUIDANCE: &str = concat!(
    "<!-- oko:search:start -->\n",
    include_str!("guidance.md"),
    "<!-- oko:search:end -->"
);
// With Lupa the first answer usually holds the code, and the long text's
// search advice invited a second search: agents fixing real bug reports used
// fewer tokens with this short text. Not measured with other rerankers, so
// they keep the long one.
const GUIDANCE_LUPA: &str = concat!(
    "<!-- oko:search:start -->\n",
    include_str!("guidance_lupa.md"),
    "<!-- oko:search:end -->"
);

/// The instructions `oko setup` writes: Lupa's short text when Lupa is the
/// reranker in use, which an offline project (`--no-jev`) never is.
fn guidance(offline: bool) -> &'static str {
    guidance_for(!offline && uses_lupa(oko::ranking::setting))
}
/// Whether the settings read through `lookup` choose Lupa. A setting that
/// does not parse is not Lupa: the search will report it.
fn uses_lupa(lookup: impl Fn(&str) -> Option<String>) -> bool {
    matches!(
        oko::ranking::Backend::from_lookup(lookup),
        Ok(oko::ranking::Backend::Api(api)) if api.name == "lupa"
    )
}
fn guidance_for(lupa: bool) -> &'static str {
    if lupa { GUIDANCE_LUPA } else { GUIDANCE }
}

#[derive(Clone, Copy, PartialEq)]
enum Client {
    Codex,
    Claude,
    OpenCode,
    Pi,
    Cursor,
    Antigravity,
}
impl Client {
    const ALL: [Client; 6] = [
        Client::Codex,
        Client::Claude,
        Client::OpenCode,
        Client::Pi,
        Client::Cursor,
        Client::Antigravity,
    ];
    /// The `--client` name.
    fn arg(self) -> &'static str {
        match self {
            Client::Codex => "codex",
            Client::Claude => "claude",
            Client::OpenCode => "opencode",
            Client::Pi => "pi",
            Client::Cursor => "cursor",
            Client::Antigravity => "antigravity",
        }
    }
    fn name(self) -> &'static str {
        match self {
            Client::Codex => "Codex",
            Client::Claude => "Claude Code",
            Client::OpenCode => "OpenCode",
            Client::Pi => "Pi",
            Client::Cursor => "Cursor",
            Client::Antigravity => "Antigravity",
        }
    }
}
fn clients(list: &str) -> Result<Vec<Client>> {
    let mut chosen = Vec::new();
    for name in list.split(',') {
        let named = match name {
            "codex" => &Client::ALL[..1],
            "claude" => &Client::ALL[1..2],
            "opencode" => &Client::ALL[2..3],
            "pi" => &Client::ALL[3..4],
            "cursor" => &Client::ALL[4..5],
            "antigravity" => &Client::ALL[5..6],
            "all" => &Client::ALL[..],
            _ => bail!("Unknown --client {name:?}.\n{USAGE}"),
        };
        for client in named {
            if !chosen.contains(client) {
                chosen.push(*client);
            }
        }
    }
    Ok(chosen)
}
struct Options {
    clients: Vec<Client>,
    root: PathBuf,
    install: PathBuf,
    offline: bool,
    instructions: bool,
    hooks: bool,
    /// Oko answers a code question as the prompt is submitted.
    prefetch: bool,
    /// Only errors are printed: `oko upgrade` refreshing its projects.
    quiet: bool,
}
fn options(args: &[String], cwd: &Path) -> Result<Options> {
    let (mut root, mut install, mut offline, mut instructions, mut hooks, mut prefetch) =
        (None, None, false, true, true, true);
    let mut quiet = false;
    let mut chosen = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" if root.is_none() => {
                root = Some(args.next().context("--root needs a directory")?)
            }
            "--install-dir" if install.is_none() => {
                install = Some(args.next().context("--install-dir needs a directory")?)
            }
            "--client" if chosen.is_none() => {
                chosen = Some(clients(args.next().context("--client needs a name")?)?)
            }
            "--no-jev" if !offline => offline = true,
            "--no-instructions" if instructions => instructions = false,
            "--no-hooks" if hooks => hooks = false,
            "--no-prefetch" if prefetch => prefetch = false,
            "--quiet" if !quiet => quiet = true,
            _ => bail!("Invalid setup arguments.\n{USAGE}"),
        }
    }
    let root = cwd
        .join(root.map_or(".", String::as_str))
        .canonicalize()
        .context("Cannot access project directory")?;
    if !root.is_dir() {
        bail!("Project root must be a directory");
    }
    let install = match install {
        Some(path) => cwd.join(path),
        None => default_install_dir()?,
    };
    Ok(Options {
        clients: chosen.unwrap_or_else(|| vec![Client::Codex]),
        root,
        install,
        offline,
        instructions,
        hooks,
        prefetch,
        quiet,
    })
}

/// Where setup keeps the copy of Oko that projects run.
pub(crate) fn default_install_dir() -> Result<PathBuf> {
    let home = PathBuf::from(
        env::var_os("HOME").context("Cannot locate home directory; pass --install-dir")?,
    );
    Ok(if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Oko/bin")
    } else {
        home.join(".local/share/oko/bin")
    })
}

/// The projects set up with the copy in an install directory, kept beside it
/// so `oko upgrade` can refresh each one with the same choices.
pub(crate) const PROJECTS_FILE: &str = "projects.json";

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Project {
    pub root: PathBuf,
    pub clients: Vec<String>,
    #[serde(default, rename = "noJev")]
    pub offline: bool,
    #[serde(default)]
    pub no_instructions: bool,
    #[serde(default)]
    pub no_hooks: bool,
    #[serde(default)]
    pub no_prefetch: bool,
}

impl Project {
    /// Setup's arguments for this project again.
    pub(crate) fn setup_args(&self, install: &Path) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = vec![
            "--root".into(),
            self.root.clone().into(),
            "--install-dir".into(),
            install.into(),
            "--client".into(),
            self.clients.join(",").into(),
        ];
        for (set, flag) in [
            (self.offline, "--no-jev"),
            (self.no_instructions, "--no-instructions"),
            (self.no_hooks, "--no-hooks"),
            (self.no_prefetch, "--no-prefetch"),
        ] {
            if set {
                args.push(flag.into());
            }
        }
        args
    }
    pub(crate) fn client_names(&self) -> String {
        clients(&self.clients.join(","))
            .map(|chosen| {
                chosen
                    .iter()
                    .map(|client| client.name())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_else(|_| self.clients.join(", "))
    }
}

/// The projects listed beside `install`; a missing or unreadable list is empty.
pub(crate) fn projects(install: &Path) -> Vec<Project> {
    fs::read(install.join(PROJECTS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|value| serde_json::from_value(value["projects"].clone()).ok())
        .unwrap_or_default()
}

fn save_projects(install: &Path, projects: &[Project]) -> Result<()> {
    let text = serde_json::to_string_pretty(&serde_json::json!({ "projects": projects }))?;
    atomic(
        &install.join(PROJECTS_FILE),
        format!("{text}\n").as_bytes(),
        false,
    )
}

pub(crate) fn forget_projects(install: &Path, forget: impl Fn(&Project) -> bool) -> Result<()> {
    let mut listed = projects(install);
    listed.retain(|project| !forget(project));
    save_projects(install, &listed)
}

/// Lists a project after a successful setup. Each tool keeps the options it
/// was last set up with; tools with the same options share an entry.
fn record_project(install: &Path, options: &Options) -> Result<()> {
    let mut listed = projects(install);
    let chosen: Vec<&str> = options.clients.iter().map(|client| client.arg()).collect();
    for project in listed
        .iter_mut()
        .filter(|project| project.root == options.root)
    {
        project
            .clients
            .retain(|client| !chosen.contains(&client.as_str()));
    }
    listed.retain(|project| !project.clients.is_empty());
    let entry = Project {
        root: options.root.clone(),
        clients: Vec::new(),
        offline: options.offline,
        no_instructions: !options.instructions,
        no_hooks: !options.hooks,
        no_prefetch: !options.prefetch,
    };
    let same = listed.iter().position(|project| {
        Project {
            clients: Vec::new(),
            ..project.clone()
        } == entry
    });
    let index = same.unwrap_or_else(|| {
        listed.push(entry);
        listed.len() - 1
    });
    let clients = &mut listed[index].clients;
    clients.extend(chosen.iter().map(|client| (*client).to_owned()));
    clients.sort_by_key(|name| Client::ALL.iter().position(|known| known.arg() == name));
    save_projects(install, &listed)
}
fn executable_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.into()
    }
}
pub(crate) fn ripgrep(exe: &Path) -> Result<PathBuf> {
    let name = executable_name("rg");
    let path_env = env::var_os("PATH").unwrap_or_default();
    let candidates = env::var_os("OKO_RIPGREP")
        .map(PathBuf::from)
        .into_iter()
        .chain(exe.parent().map(|p| p.join(&name)))
        .chain(env::split_paths(&path_env).map(|p| p.join(&name)));
    for candidate in candidates {
        if let Ok(path) = candidate.canonicalize()
            && let Ok(output) = Command::new(&path).arg("--version").output()
            && output.status.success()
            && output.stdout.starts_with(b"ripgrep ")
        {
            return Ok(path);
        }
    }
    bail!(
        "ripgrep is required but was not found. Install ripgrep, then rerun setup. Packaged releases may provide rg beside oko."
    )
}
fn text(path: &Path) -> Result<Option<String>> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        bail!(
            "Refusing to replace a symlink or non-file: {}",
            path.display()
        );
    }
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => bail!(
            "Cannot read {} as UTF-8; nothing was overwritten",
            path.display()
        ),
    }
}
/// The file an instruction path names. Projects often link CLAUDE.md to their
/// AGENTS.md; the section belongs in that file, and the link stays. A link that
/// leaves the project, or leads to nothing, is still refused.
fn instruction_file(root: &Path, path: PathBuf) -> Result<PathBuf> {
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return Ok(path);
    };
    if !meta.file_type().is_symlink() {
        return Ok(path);
    }
    match path.canonicalize() {
        Ok(target) if target.starts_with(root) && target.is_file() => Ok(target),
        _ => bail!(
            "Refusing to follow {}: it must link to a file inside the project",
            path.display()
        ),
    }
}
fn config(
    original: &str,
    exe: &Path,
    root: &Path,
    rg: &Path,
    offline: bool,
    prefetch: bool,
) -> Result<String> {
    let mut doc: DocumentMut = original.parse().map_err(|_| {
        anyhow::anyhow!("Existing Codex configuration is invalid TOML; nothing was overwritten")
    })?;
    if let Some(existing) = doc.get("mcp_servers").and_then(|v| v.get("oko")) {
        let owned = existing
            .as_table()
            .and_then(|t| t.decor().prefix())
            .and_then(|s| s.as_str())
            .is_some_and(|s| s.contains(MANAGED));
        if !owned {
            bail!(
                "An Oko MCP entry already exists and is not managed by setup. Rename or remove that entry before continuing."
            );
        }
    }
    if doc.get("mcp_servers").is_some_and(|v| !v.is_table()) {
        bail!("mcp_servers must be a TOML table; nothing was overwritten");
    }
    if doc.get("mcp_servers").is_none() {
        doc["mcp_servers"] = Item::Table(Table::new());
    }
    let mut server = doc["mcp_servers"]
        .get("oko")
        .and_then(Item::as_table)
        .cloned()
        .unwrap_or_default();
    server.decor_mut().set_prefix(format!("\n{MANAGED}\n"));
    server["command"] = value(exe.to_str().context("Executable path must be UTF-8")?);
    let mut args = toml_edit::Array::new();
    args.push("mcp");
    args.push("--root");
    args.push(root.to_str().context("Project path must be UTF-8")?);
    if offline {
        args.push("--no-jev");
    }
    server["args"] = value(args);
    server["cwd"] = value(root.to_str().unwrap());
    server["startup_timeout_sec"] = value(15);
    server["tool_timeout_sec"] = value(120);
    server["enabled"] = value(true);
    if server.get("env").is_some_and(|item| !item.is_table()) {
        bail!("Existing Oko env must be a TOML table; nothing was overwritten");
    }
    let mut environment = server
        .get("env")
        .and_then(Item::as_table)
        .cloned()
        .unwrap_or_default();
    environment["OKO_RIPGREP"] = value(rg.to_str().context("ripgrep path must be UTF-8")?);
    server["env"] = Item::Table(environment);
    doc["mcp_servers"]["oko"] = Item::Table(server);
    codex_prompt_hook(&mut doc, prefetch)?;
    Ok(doc.to_string())
}
/// Codex's prompt hook: the running Oko server answers a code question
/// before the agent's first turn. Setup's own handler (an `mcp_tool` call to
/// the `oko` server) is replaced or removed; other prompt hooks are kept.
fn codex_prompt_hook(doc: &mut DocumentMut, prefetch: bool) -> Result<()> {
    if doc.get("hooks").is_some_and(|hooks| !hooks.is_table()) {
        bail!("hooks must be a TOML table; nothing was overwritten");
    }
    let present = doc
        .get("hooks")
        .and_then(|hooks| hooks.get("UserPromptSubmit"))
        .is_some();
    if !prefetch && !present {
        return Ok(());
    }
    if doc.get("hooks").is_none() {
        let mut hooks = Table::new();
        hooks.set_implicit(true);
        doc["hooks"] = Item::Table(hooks);
    }
    let hooks = doc["hooks"].as_table_mut().expect("checked above");
    let groups = match hooks.remove("UserPromptSubmit") {
        None => toml_edit::ArrayOfTables::new(),
        Some(Item::ArrayOfTables(groups)) => groups,
        Some(_) => {
            bail!("hooks.UserPromptSubmit must be an array of tables; nothing was overwritten")
        }
    };
    let mut kept = toml_edit::ArrayOfTables::new();
    for mut group in groups {
        if let Some(Item::ArrayOfTables(handlers)) = group.get_mut("hooks") {
            handlers.retain(|handler| {
                !(handler.get("type").and_then(Item::as_str) == Some("mcp_tool")
                    && handler.get("server").and_then(Item::as_str) == Some("oko"))
            });
            if handlers.is_empty() {
                continue;
            }
        }
        kept.push(group);
    }
    if prefetch {
        let mut handler = Table::new();
        handler["type"] = value("mcp_tool");
        handler["server"] = value("oko");
        handler["tool"] = value("search");
        let mut input = toml_edit::InlineTable::new();
        input.insert("question", "${prompt}".into());
        input.insert("prefetch", "codex:${session_id}".into());
        handler["input"] = value(input);
        handler["timeout"] = value(15);
        handler["statusMessage"] = value("Oko is searching the code");
        let mut handlers = toml_edit::ArrayOfTables::new();
        handlers.push(handler);
        let mut group = Table::new();
        group.insert("hooks", Item::ArrayOfTables(handlers));
        kept.push(group);
    }
    if !kept.is_empty() {
        hooks.insert("UserPromptSubmit", Item::ArrayOfTables(kept));
    }
    if hooks.is_empty() {
        doc.remove("hooks");
    }
    Ok(())
}
/// OpenCode's prompt hook: a plugin OpenCode 1 and 2 load from the project's
/// `.opencode/plugins/`. OpenCode has no prompt hook in its configuration.
const OPENCODE_PLUGIN: &str = include_str!("opencode_prefetch.js");
const OPENCODE_PLUGIN_PATH: &str = ".opencode/plugins/oko-prefetch.js";
const OPENCODE_PLUGIN_MARKER: &str = "// Managed by oko setup";
/// A client plugin's source with this project's server command and
/// environment filled in.
fn plugin_source(
    template: &str,
    exe: &Path,
    root: &Path,
    rg: &Path,
    offline: bool,
) -> Result<String> {
    let mut command = vec![exe.to_str().context("Executable path must be UTF-8")?];
    command.extend(server_args(root, offline)?);
    let environment =
        serde_json::json!({"OKO_RIPGREP": rg.to_str().context("ripgrep path must be UTF-8")?});
    Ok(template
        .replace("__OKO_COMMAND__", &serde_json::to_string(&command)?)
        .replace("__OKO_ENV__", &serde_json::to_string(&environment)?))
}
fn server_args(root: &Path, offline: bool) -> Result<Vec<&str>> {
    let mut args = vec![
        "mcp",
        "--root",
        root.to_str().context("Project path must be UTF-8")?,
    ];
    if offline {
        args.push("--no-jev");
    }
    Ok(args)
}
// JSON has no comments to carry an ownership marker, so an entry counts as
// setup's own when it launches an `oko` executable as an MCP server.
fn launches_oko(command: &str, first_arg: Option<&str>) -> bool {
    Path::new(command).file_stem().and_then(|s| s.to_str()) == Some("oko")
        && first_arg == Some("mcp")
}
/// The OpenCode configuration with Oko's server in it. The entry goes directly
/// under `mcp`, which OpenCode 1 and 2 both read, unless the file already uses
/// OpenCode 2's own `mcp.servers`.
fn opencode(original: &str, exe: &Path, root: &Path, rg: &Path, offline: bool) -> Result<String> {
    use serde_json::{Map, Value, json};
    let before: Value = if original.trim().is_empty() {
        json!({"$schema": "https://opencode.ai/config.json"})
    } else {
        serde_json::from_str(original).map_err(|_| {
            anyhow::anyhow!(
                "opencode.json is not plain JSON (comments are not supported by setup); nothing was overwritten. Add the entry from docs/clients.md by hand."
            )
        })?
    };
    let mut doc = before.clone();
    let top = doc
        .as_object_mut()
        .context("opencode.json must hold a JSON object; nothing was overwritten")?;
    let mcp = top
        .entry("mcp")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("opencode.json mcp must be an object; nothing was overwritten")?;
    let check_owner = |servers: &Map<String, Value>| -> Result<()> {
        if let Some(existing) = servers.get("oko") {
            let command = existing.get("command").and_then(Value::as_array);
            let part = |i: usize| command.and_then(|c| c.get(i)).and_then(Value::as_str);
            if !part(0).is_some_and(|program| launches_oko(program, part(1))) {
                bail!(
                    "An Oko MCP entry already exists in opencode.json and was not created by setup. Rename or remove that entry before continuing."
                );
            }
        }
        Ok(())
    };
    check_owner(mcp)?;
    let native = mcp.get("servers").is_some_and(Value::is_object);
    let servers = if native {
        // One entry, in the layout the file uses.
        let earlier = mcp.remove("oko");
        let servers = mcp["servers"].as_object_mut().expect("checked above");
        check_owner(servers)?;
        if let Some(earlier) = earlier {
            servers.entry("oko").or_insert(earlier);
        }
        servers
    } else {
        mcp
    };
    let server = servers
        .entry("oko")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("Existing Oko entry must be an object; nothing was overwritten")?;
    let mut command = vec![exe.to_str().context("Executable path must be UTF-8")?];
    command.extend(server_args(root, offline)?);
    server.insert("type".into(), json!("local"));
    server.insert("command".into(), json!(command));
    if native {
        // OpenCode 2 connects a listed server unless it says `disabled`.
        server.remove("enabled");
        server.remove("disabled");
    } else {
        server.insert("enabled".into(), json!(true));
    }
    // OpenCode 2 otherwise hides MCP tools behind its `execute` tool, where the
    // agent sees only the server's name. OpenCode 1 ignores the setting.
    server.insert("codemode".into(), json!(false));
    server
        .entry("environment")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("Existing Oko environment must be an object; nothing was overwritten")?
        .insert(
            "OKO_RIPGREP".into(),
            json!(rg.to_str().context("ripgrep path must be UTF-8")?),
        );
    // Leave the user's formatting alone when nothing changes.
    if doc == before && !original.trim().is_empty() {
        return Ok(original.into());
    }
    Ok(serde_json::to_string_pretty(&doc)? + "\n")
}
const PI_PLUGIN: &str = include_str!("pi_prefetch.js");
const PI_PLUGIN_PATH: &str = ".pi/extensions/oko-prefetch.js";
const PI_PLUGIN_MARKER: &str = "// Managed by oko setup";
fn pi_config(original: &str, exe: &Path, root: &Path, rg: &Path, offline: bool) -> Result<String> {
    use serde_json::{Map, Value, json};
    let before: Value = if original.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(original)
            .context(".pi/mcp.json must be valid JSON; nothing was overwritten")?
    };
    let mut doc = before.clone();
    let servers = doc
        .as_object_mut()
        .context(".pi/mcp.json must hold an object")?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("Pi mcpServers must be an object")?;
    if let Some(existing) = servers.get("oko")
        && !existing
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|command| {
                launches_oko(
                    command,
                    existing
                        .get("args")
                        .and_then(Value::as_array)
                        .and_then(|args| args.first())
                        .and_then(Value::as_str),
                )
            })
    {
        bail!(
            "An Oko MCP entry already exists in .pi/mcp.json and was not created by setup. Rename or remove it before continuing."
        );
    }
    let server = servers
        .entry("oko")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("Pi Oko entry must be an object")?;
    server.insert("type".into(), json!("stdio"));
    server.insert(
        "command".into(),
        json!(exe.to_str().context("Executable path must be UTF-8")?),
    );
    server.insert("args".into(), json!(server_args(root, offline)?));
    server.insert("enabled".into(), json!(true));
    server.insert("exposure".into(), json!("direct"));
    // A per-tool override otherwise wins over the server's direct exposure.
    if let Some(overrides) = server.get_mut("toolExposure") {
        overrides
            .as_object_mut()
            .context("Pi toolExposure must be an object")?
            .remove("search");
    }
    server.insert(
        "description".into(),
        json!("Find relevant code by intent and return bounded source excerpts."),
    );
    server
        .entry("env")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("Pi Oko env must be an object")?
        .insert(
            "OKO_RIPGREP".into(),
            json!(rg.to_str().context("ripgrep path must be UTF-8")?),
        );
    if doc == before && !original.trim().is_empty() {
        return Ok(original.into());
    }
    Ok(serde_json::to_string_pretty(&doc)? + "\n")
}
/// Cursor's rule beside the prompt hook. Cursor's model double-checks an
/// attached answer at length and, asked to search with Oko, spends a round
/// fetching the tool's schema first; on Cursor's default model (Grok High)
/// follow-ups with its own grep and reads were faster. Always applied.
const CURSOR_RULE_PATH: &str = ".cursor/rules/oko.mdc";
const CURSOR_RULE_MARKER: &str = "<!-- Managed by oko setup";
const CURSOR_RULE: &str = "---
description: Oko code search
alwaysApply: true
---
<!-- Managed by oko setup: `oko setup --client cursor --no-prefetch` removes this file. -->
When an \"Oko answer for this prompt\" block is in your context, it is current repository text with exact
line numbers. If it answers the question, answer from it directly, without re-reading or re-checking
those files. For anything it does not show, use your own grep and file reads.
";
/// The MCP connection in a file that lists servers under `mcpServers`, as
/// Cursor's `.cursor/mcp.json` and Antigravity's `.agents/mcp_config.json` do.
/// Other servers in it are kept.
fn mcp_servers(
    file: &str,
    client: Client,
    original: &str,
    exe: &Path,
    root: &Path,
    rg: &Path,
    offline: bool,
) -> Result<String> {
    use serde_json::{Map, Value, json};
    let before: Value = if original.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(original)
            .with_context(|| format!("{file} must be valid JSON; nothing was overwritten"))?
    };
    let mut doc = before.clone();
    let servers = doc
        .as_object_mut()
        .with_context(|| format!("{file} must hold an object"))?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .with_context(|| format!("{} mcpServers must be an object", client.name()))?;
    if let Some(existing) = servers.get("oko")
        && !existing
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|command| {
                launches_oko(
                    command,
                    existing
                        .get("args")
                        .and_then(Value::as_array)
                        .and_then(|args| args.first())
                        .and_then(Value::as_str),
                )
            })
    {
        bail!(
            "An Oko MCP entry already exists in {file} and was not created by setup. Rename or remove it before continuing."
        );
    }
    let server = servers
        .entry("oko")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .with_context(|| format!("{} Oko entry must be an object", client.name()))?;
    server.insert(
        "command".into(),
        json!(exe.to_str().context("Executable path must be UTF-8")?),
    );
    server.insert("args".into(), json!(server_args(root, offline)?));
    server
        .entry("env")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .with_context(|| format!("{} Oko env must be an object", client.name()))?
        .insert(
            "OKO_RIPGREP".into(),
            json!(rg.to_str().context("ripgrep path must be UTF-8")?),
        );
    if doc == before && !original.trim().is_empty() {
        return Ok(original.into());
    }
    Ok(serde_json::to_string_pretty(&doc)? + "\n")
}
/// Antigravity's hooks file with Oko's named group in it: PreInvocation runs
/// before every model call, and `oko hook antigravity-prompt` answers the first
/// one of each prompt. Other groups are kept. `None` when nothing changes.
fn antigravity_hooks(
    original: &str,
    exe: &Path,
    root: &Path,
    offline: bool,
    prefetch: bool,
) -> Result<Option<String>> {
    use serde_json::{Value, json};
    let before: Value = if original.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(original)
            .context(".agents/hooks.json must be valid JSON; nothing was overwritten")?
    };
    let mut doc = before.clone();
    let groups = doc
        .as_object_mut()
        .context(".agents/hooks.json must hold an object")?;
    let ours = |group: &Value| {
        group["PreInvocation"]
            .as_array()
            .is_some_and(|hooks| hooks.iter().all(installed_by_setup))
    };
    if groups.get("oko").is_some_and(|group| !ours(group)) {
        bail!(
            "A hook named oko already exists in .agents/hooks.json and was not created by setup. Rename or remove it, or run setup with --no-prefetch."
        );
    }
    if prefetch {
        let command = prompt_command("antigravity-prompt", exe, root, offline)?;
        groups.insert(
            "oko".into(),
            json!({"PreInvocation": [{"type": "command", "command": command, "timeout": 15}]}),
        );
    } else {
        groups.remove("oko");
    }
    if doc == before {
        return Ok(None);
    }
    Ok(Some(serde_json::to_string_pretty(&doc)? + "\n"))
}
/// The command of a prompt hook for a tool that runs one per prompt.
fn prompt_command(event: &str, exe: &Path, root: &Path, offline: bool) -> Result<String> {
    Ok(format!(
        "{} hook {event} --root {}{}",
        shell_word(exe.to_str().context("Executable path must be UTF-8")?),
        shell_word(root.to_str().context("Project path must be UTF-8")?),
        if offline { " --no-jev" } else { "" }
    ))
}
/// Cursor's prompt hook. The app gives `additional_context` from a
/// beforeSubmitPrompt hook to the model before its first turn, though Cursor's
/// documentation lists only `continue` and `user_message`; the Cursor CLI does
/// not run this hook. Other hooks are kept; only setup's own is replaced.
/// `None` when there is nothing to write.
fn cursor_hooks(
    original: &str,
    exe: &Path,
    root: &Path,
    offline: bool,
    prefetch: bool,
) -> Result<Option<String>> {
    use serde_json::{Value, json};
    if original.trim().is_empty() && !prefetch {
        return Ok(None);
    }
    let before: Value = if original.trim().is_empty() {
        json!({"version": 1})
    } else {
        serde_json::from_str(original)
            .context(".cursor/hooks.json must be valid JSON; nothing was overwritten")?
    };
    let mut doc = before.clone();
    let hooks = doc
        .as_object_mut()
        .context(".cursor/hooks.json must hold an object")?
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("Cursor hooks must be an object")?;
    let entries = hooks
        .entry("beforeSubmitPrompt")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("Cursor beforeSubmitPrompt hooks must be a list")?;
    entries.retain(|entry| !runs_oko_hook(entry["command"].as_str().unwrap_or("")));
    if prefetch {
        let command = prompt_command("cursor-prompt", exe, root, offline)?;
        entries.push(json!({"command": command, "timeout": 15}));
    }
    if entries.is_empty() {
        hooks.remove("beforeSubmitPrompt");
    }
    if doc == before {
        return Ok(None);
    }
    Ok(Some(serde_json::to_string_pretty(&doc)? + "\n"))
}
/// The Cursor CLI asks before each MCP call, and in print mode an unanswered
/// request is a rejection; this rule in `.cursor/cli.json` allows Oko's search.
fn cursor_permissions(original: &str) -> Result<String> {
    use serde_json::{Value, json};
    let mut doc: Value = if original.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(original)
            .context(".cursor/cli.json must be valid JSON; nothing was overwritten")?
    };
    let allow = doc
        .as_object_mut()
        .context(".cursor/cli.json must hold an object")?
        .entry("permissions")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("Cursor permissions must be an object")?
        .entry("allow")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("Cursor permissions.allow must be a list")?;
    if allow.iter().any(|rule| rule == "Mcp(oko:search)") {
        return Ok(original.into());
    }
    allow.push(json!("Mcp(oko:search)"));
    Ok(serde_json::to_string_pretty(&doc)? + "\n")
}
/// Claude Code keeps per-project, per-user connections in its own settings
/// file; its command line is the supported way to change them.
struct Claude {
    program: PathBuf,
    root: PathBuf,
}
impl Claude {
    fn find(root: &Path) -> Result<Self> {
        let program = env::var_os("OKO_CLAUDE")
            .map(PathBuf::from)
            .unwrap_or_else(|| executable_name("claude").into());
        let claude = Self {
            program,
            root: root.into(),
        };
        if claude.run(&["--version"]).is_err() {
            bail!(
                "The claude command was not found. Install Claude Code or set OKO_CLAUDE to its path, then rerun setup."
            );
        }
        Ok(claude)
    }
    fn run(&self, args: &[&str]) -> Result<String> {
        let output = Command::new(&self.program)
            .args(args)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .output()
            .context("Cannot run the claude command")?;
        if !output.status.success() {
            bail!(
                "{}",
                String::from_utf8_lossy(&output.stderr).trim().to_owned()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
    /// Whether a connection named oko exists; an error if it is someone else's.
    fn existing(&self) -> Result<bool> {
        let Ok(described) = self.run(&["mcp", "get", "oko"]) else {
            return Ok(false);
        };
        let field = |name: &str| {
            described
                .lines()
                .find_map(|line| line.trim().strip_prefix(name))
                .map(str::trim)
        };
        let first_arg = field("Args:").and_then(|args| args.split(' ').next());
        if !field("Command:").is_some_and(|command| launches_oko(command, first_arg)) {
            bail!(
                "Claude Code already has an MCP connection named oko that setup did not create. Remove it with `claude mcp remove oko`, then rerun setup."
            );
        }
        Ok(true)
    }
    fn connect(&self, replace: bool, exe: &Path, rg: &Path, offline: bool) -> Result<()> {
        if replace {
            self.run(&["mcp", "remove", "--scope", "local", "oko"])
                .context("Cannot replace the existing Claude Code connection; remove it with `claude mcp remove oko`, then rerun setup")?;
        }
        // Claude Code defers MCP tools behind a tool search: an agent sees only
        // the bare name until it loads the schema, and explorers never do.
        // `alwaysLoad` needs add-json; `mcp add` has no flag for it.
        let server = serde_json::json!({
            "type": "stdio",
            "command": exe.to_str().context("Executable path must be UTF-8")?,
            "args": server_args(&self.root, offline)?,
            "env": {"OKO_RIPGREP": rg.to_str().context("ripgrep path must be UTF-8")?},
            "alwaysLoad": true,
        })
        .to_string();
        let args = [
            "mcp",
            "add-json",
            "--scope",
            "local",
            "oko",
            server.as_str(),
        ];
        self.run(&args)
            .context("Claude Code did not accept the connection")?;
        Ok(())
    }
}
/// Claude Code settings for this project and user: hooks that tell the main
/// agent and its subagents that Oko is loaded and remind a grep for code, a
/// prompt hook through which Oko answers a code question before the agent's
/// first turn, and an allow rule so a search never waits on a permission
/// prompt. Other settings and hooks are kept; only handlers setup installed
/// are replaced.
fn claude_settings(original: &str, exe: &Path, prefetch: bool) -> Result<String> {
    use serde_json::{Value, json};
    let mut doc: Value = if original.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(original).map_err(|_| {
            anyhow::anyhow!("Cannot parse .claude/settings.local.json; nothing was overwritten")
        })?
    };
    let Some(settings) = doc.as_object_mut() else {
        bail!(".claude/settings.local.json is not a JSON object; nothing was overwritten");
    };
    let program = shell_word(exe.to_str().context("Executable path must be UTF-8")?);
    let hooks = settings.entry("hooks").or_insert_with(|| json!({}));
    let Some(hooks) = hooks.as_object_mut() else {
        bail!(
            "The hooks in .claude/settings.local.json are not an object; nothing was overwritten"
        );
    };
    // The prompt hook calls the running server's search, so it uses the
    // warm index and the session's memory of what was sent. Its answer is
    // hook JSON, or `{}` for a prompt that is not a code question.
    let prompt_hook = json!({
        "type": "mcp_tool",
        "server": "oko",
        "tool": "search",
        "input": {"question": "${prompt}", "prefetch": "claude:${session_id}"},
        "timeout": 15,
        "statusMessage": "Oko is searching the code",
    });
    for (event, matcher, handler) in [
        (
            "SessionStart",
            None,
            Some(
                json!({"type": "command", "command": format!("{program} hook session-start"), "timeout": 10}),
            ),
        ),
        (
            "SubagentStart",
            None,
            Some(
                json!({"type": "command", "command": format!("{program} hook subagent-start"), "timeout": 10}),
            ),
        ),
        // Agent adds Oko to an exploring subagent's task; Oko's own tool is
        // matched so a search resets the reminder count.
        (
            "PreToolUse",
            Some("^(Bash|Grep|Glob|Agent|mcp__oko__.*)$"),
            Some(
                json!({"type": "command", "command": format!("{program} hook pre-tool-use"), "timeout": 5}),
            ),
        ),
        (
            "UserPromptSubmit",
            None,
            prefetch.then(|| prompt_hook.clone()),
        ),
    ] {
        if handler.is_none() && !hooks.contains_key(event) {
            continue;
        }
        let groups = hooks.entry(event).or_insert_with(|| json!([]));
        let Some(groups) = groups.as_array_mut() else {
            bail!(
                "{event} hooks in .claude/settings.local.json are not a list; nothing was overwritten"
            );
        };
        for group in groups.iter_mut() {
            if let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) {
                handlers.retain(|handler| !installed_by_setup(handler));
            }
        }
        groups.retain(|group| {
            group["hooks"]
                .as_array()
                .is_none_or(|handlers| !handlers.is_empty())
        });
        if let Some(handler) = handler {
            let mut group = json!({"hooks": [handler]});
            if let Some(matcher) = matcher {
                group["matcher"] = json!(matcher);
            }
            groups.push(group);
        }
        if groups.is_empty() {
            hooks.remove(event);
        }
    }
    let permissions = settings.entry("permissions").or_insert_with(|| json!({}));
    let Some(allow) = permissions
        .as_object_mut()
        .map(|permissions| permissions.entry("allow").or_insert_with(|| json!([])))
        .and_then(Value::as_array_mut)
    else {
        bail!(
            "The permissions in .claude/settings.local.json are not in the expected form; nothing was overwritten"
        );
    };
    if !allow.iter().any(|rule| rule == "mcp__oko__search") {
        allow.push(json!("mcp__oko__search"));
    }
    Ok(serde_json::to_string_pretty(&doc)? + "\n")
}
/// Whether a hook handler is one setup installed: a command running
/// `oko hook`, or a call to the `oko` server's search. The Claude Desktop
/// bundle's counts too, so that a folder never gets both.
pub(crate) fn installed_by_setup(handler: &serde_json::Value) -> bool {
    #[cfg(unix)]
    if crate::desktop::is_ours(handler) {
        return true;
    }
    runs_oko_hook(handler["command"].as_str().unwrap_or(""))
        || (handler["type"] == "mcp_tool" && handler["server"] == "oko")
}
/// Whether a hook command is one setup installed: an `oko` executable running `hook`.
fn runs_oko_hook(command: &str) -> bool {
    let Some((program, rest)) = split_shell_word(command) else {
        return false;
    };
    Path::new(&program)
        .file_stem()
        .and_then(|stem| stem.to_str())
        == Some("oko")
        && rest.trim_start().starts_with("hook ")
}
/// A path as one word for `sh`, quoted only when it needs to be.
pub(crate) fn shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:@".contains(c))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}
/// The first word of a command as `shell_word` writes it, and the rest.
fn split_shell_word(command: &str) -> Option<(String, &str)> {
    let command = command.trim_start();
    if let Some(quoted) = command.strip_prefix('\'') {
        let mut word = String::new();
        let mut rest = quoted;
        loop {
            let end = rest.find('\'')?;
            word.push_str(&rest[..end]);
            rest = &rest[end + 1..];
            // `'\''` continues the word after an embedded quote.
            if let Some(after) = rest.strip_prefix("\\''") {
                word.push('\'');
                rest = after;
            } else {
                return Some((word, rest));
            }
        }
    }
    let end = command.find(char::is_whitespace).unwrap_or(command.len());
    Some((command[..end].to_owned(), &command[end..]))
}
fn instructions(original: &str, offline: bool) -> Result<String> {
    let guidance = guidance(offline);
    let start = original
        .match_indices(START)
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    let end = original
        .match_indices(END)
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    match (start.as_slice(), end.as_slice()) {
        ([], []) => Ok(format!(
            "{original}{}{guidance}\n",
            if original.is_empty() {
                ""
            } else if original.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            }
        )),
        ([a], [b]) if a < b => Ok(format!(
            "{}{guidance}{}",
            &original[..*a],
            &original[*b + END.len()..]
        )),
        _ => bail!("Oko instruction markers are incomplete or duplicated; nothing was overwritten"),
    }
}
pub(crate) fn atomic(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    let parent = path.parent().context("File has no parent directory")?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable {
            0o755
        } else {
            fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0o600)
        };
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    file.as_file().sync_all()?;
    file.persist(path)
        .map_err(|_| anyhow::anyhow!("Cannot replace {}", path.display()))?;
    Ok(())
}
struct Edit {
    path: PathBuf,
    before: Option<String>,
    after: String,
}
fn apply(edits: &[Edit], backups: &Path, quiet: bool) -> Result<()> {
    // Detect intervening edits before writing; retain private backups outside the project.
    for edit in edits {
        if text(&edit.path)? != edit.before {
            bail!("A setup file changed during setup; rerun to preserve those edits");
        }
    }
    for edit in edits
        .iter()
        .filter(|e| e.before.as_deref() != Some(&e.after))
    {
        if let Some(before) = &edit.before {
            fs::create_dir_all(backups)?;
            let mut backup = tempfile::Builder::new()
                .prefix("oko-setup-")
                .tempfile_in(backups)?;
            backup.write_all(before.as_bytes())?;
            backup.as_file().sync_all()?;
            let (_, path) = backup.keep()?;
            if !quiet {
                println!("Backup of {}: {}", edit.path.display(), path.display());
            }
        }
    }
    for (i, edit) in edits.iter().enumerate() {
        if edit.before.as_deref() == Some(&edit.after) {
            continue;
        }
        if let Err(error) = atomic(&edit.path, edit.after.as_bytes(), false) {
            for prior in edits[..i].iter().rev() {
                let restored = if let Some(before) = &prior.before {
                    atomic(&prior.path, before.as_bytes(), false)
                } else {
                    fs::remove_file(&prior.path).map_err(Into::into)
                };
                if restored.is_err() {
                    eprintln!(
                        "Could not restore {}; use the setup backup.",
                        prior.path.display()
                    );
                }
            }
            return Err(error.context(
                "Setup could not save all files; previous changes were restored where possible",
            ));
        }
    }
    Ok(())
}
fn healthcheck(exe: &Path, root: &Path, rg: &Path, offline: bool) -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut command = tokio::process::Command::new(exe);
            command
                .args(["mcp", "--root"])
                .arg(root)
                .current_dir(root)
                .env("OKO_RIPGREP", rg)
                // The check needs the tool list only; indexing the project
                // at startup would compete with it on a large repository.
                .env("OKO_NO_PREWARM", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            if offline {
                command.arg("--no-jev");
            }
            let mut child = command.spawn().context("Cannot launch installed Oko")?;
            let transport = (child.stdout.take().unwrap(), child.stdin.take().unwrap());
            // Generous: a cold start of a large binary on a busy machine.
            let result = tokio::time::timeout(Duration::from_secs(30), async {
                let service = ().serve(transport).await.context("MCP initialization failed")?;
                let tools = service
                    .list_tools(None)
                    .await
                    .context("MCP tool discovery failed")?;
                if !tools.tools.iter().any(|t| t.name == "search") {
                    bail!("Installed Oko did not advertise search");
                }
                service.cancel().await?;
                Ok::<_, anyhow::Error>(())
            })
            .await
            .context("MCP connection check timed out")?;
            let _ = child.kill().await;
            result
        })
}
pub fn run(args: &[String], cwd: &Path) -> Result<()> {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    let options = options(args, cwd)?;
    let source = env::current_exe()?.canonicalize()?;
    let rg_source = ripgrep(&source)?;
    let wants = |client| options.clients.contains(&client);
    refuse_redirected_dirs(&options)?;
    if !options.offline {
        // Before the instructions are chosen: they differ by reranker.
        choose_ranker(&options.root, options.quiet)?;
    }
    fs::create_dir_all(&options.install)?;
    let install = options.install.canonicalize()?;
    let executable = install.join(executable_name("oko"));
    let rg = install.join(executable_name("rg"));
    let target = Target {
        options: &options,
        executable: &executable,
        rg: &rg,
    };
    let mut plan = Plan::default();
    if wants(Client::Codex) {
        codex_edits(&target, &mut plan)?;
    }
    let shared_opencode = if wants(Client::OpenCode) {
        opencode_edits(&target, &mut plan)?
    } else {
        false
    };
    let shared_pi = if wants(Client::Pi) {
        pi_edits(&target, &mut plan)?
    } else {
        false
    };
    let shared_cursor = if wants(Client::Cursor) {
        cursor_edits(&target, &mut plan)?
    } else {
        false
    };
    let shared_antigravity = if wants(Client::Antigravity) {
        antigravity_edits(&target, &mut plan)?
    } else {
        false
    };
    let claude = if wants(Client::Claude) {
        let claude = Claude::find(&options.root)?;
        let replace = claude.existing()?;
        Some((claude, replace))
    } else {
        None
    };
    if wants(Client::Claude) && options.hooks {
        claude_settings_edit(&target, &mut plan)?;
    }
    if options.instructions {
        instruction_edits(&options, &mut plan.edits)?;
    }
    plan.edits
        .push(gitignore_edit(&options.root, plan.ignored)?);
    let names = options
        .clients
        .iter()
        .map(|client| client.name())
        .collect::<Vec<_>>()
        .join(", ");
    if !options.quiet {
        println!("Setting up {names} for {}", options.root.display());
    }
    // Only Jev is reached with a TypeSafe key; a local model needs none.
    let jev =
        oko::ranking::Backend::from_env().map_or(true, |backend| backend.needs_typesafe_key());
    if !options.offline && jev {
        crate::auth::setup(&options.root, options.quiet)?;
    }
    // This copy can survive deletion of the download or development build.
    if source != executable {
        atomic(&executable, &fs::read(&source)?, true)?;
    }
    if rg_source != rg {
        atomic(&rg, &fs::read(&rg_source)?, true)?;
    }
    healthcheck(&executable, &options.root, &rg, options.offline)?;
    // Before the files: a refusal here leaves the project untouched.
    if let Some((claude, replace)) = &claude {
        claude.connect(*replace, &executable, &rg, options.offline)?;
    }
    apply(&plan.edits, &install.join("setup-backups"), options.quiet)?;
    for plugin in plan.stale_plugins {
        fs::remove_file(&plugin).with_context(|| format!("Cannot remove {}", plugin.display()))?;
    }
    record_project(&install, &options)?;
    if !options.offline {
        lupa_step(&options.root, options.quiet)?;
    }
    if options.quiet {
        return Ok(());
    }
    print_summary(
        &options,
        &executable,
        shared_pi,
        shared_cursor,
        shared_antigravity,
        shared_opencode,
    );
    Ok(())
}
/// Whether setup may read a saved TypeSafe key: Jev ranks, or nobody has
/// chosen yet and Lupa is not here. macOS then asks the user's permission.
pub(crate) fn may_read_key() -> bool {
    let has_lupa = oko::lupa::home().is_ok_and(|home| oko::lupa::installed(&home));
    let jev =
        oko::ranking::Backend::from_env().map_or(true, |backend| backend.needs_typesafe_key());
    let chosen = env::var("OKO_RERANKER").is_ok_and(|value| !value.trim().is_empty())
        || oko::ranking::saved_ranker().is_some();
    jev || (!chosen && !has_lupa)
}
/// The choice typed at a question. Anything that is not one of `choices`, such
/// as the next command pasted too early, is asked for again; None when the
/// input ends without an answer.
fn answer<T: Copy>(
    input: &mut impl std::io::BufRead,
    choices: &[(&str, T)],
    again: &str,
) -> Result<Option<T>> {
    use std::io::Write;
    loop {
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            println!();
            return Ok(None);
        }
        let typed = line.trim();
        if let Some((_, choice)) = choices
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(typed))
        {
            return Ok(Some(*choice));
        }
        print!("{again}");
        std::io::stdout().flush()?;
    }
}
/// Someone who already ranks with Jev is asked once whether to move to Lupa,
/// now the default. Until setup can ask (an upgrade runs it without a
/// terminal), their choice is saved as Jev, so nothing changes under them.
/// New users, who have no key, are not asked: they get Lupa.
fn choose_ranker(root: &Path, quiet: bool) -> Result<()> {
    use std::io::{IsTerminal, Write};
    let named = env::var("OKO_RERANKER").is_ok_and(|value| !value.trim().is_empty());
    let saved = oko::ranking::saved_ranker();
    if named || saved.as_ref().is_some_and(|saved| saved.asked) {
        return Ok(());
    }
    if oko::lupa::home().is_ok_and(|home| oko::lupa::installed(&home)) {
        return Ok(());
    }
    let has_key = crate::auth::api_key(root)
        .ok()
        .flatten()
        .is_some_and(|key| !crate::config::trim(&key).is_empty());
    if !has_key {
        return Ok(());
    }
    if quiet || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        if saved.is_none() {
            oko::ranking::save_ranker("jev", false)?;
            // Said once, even by the quiet setup an upgrade runs: it is news.
            println!(
                "You are still using Jev. Oko now has Lupa, a free model that runs on this computer. To switch: `oko ranker lupa`, then `oko lupa install`."
            );
        }
        return Ok(());
    }
    print!(
        "Oko now ranks with Lupa: free, and it runs on this computer (a one-time download: about 1 GB on a Mac, 6 GB on Linux).\nSwitch to Lupa, or keep Jev? [lupa/jev] (default: lupa) "
    );
    std::io::stdout().flush()?;
    let choice = answer(
        &mut std::io::stdin().lock(),
        &[("", "lupa"), ("lupa", "lupa"), ("jev", "jev")],
        "Please type lupa or jev, or press Enter for lupa: ",
    )?;
    let Some(choice) = choice else {
        return Ok(());
    };
    oko::ranking::save_ranker(choice, true)?;
    println!("Saved. Change it any time with `oko ranker lupa` or `oko ranker jev`.");
    Ok(())
}
/// After an install on a computer with no graphics card: Lupa answers too
/// slowly there for Oko's wait, so someone with a TypeSafe key is moved to
/// Jev and everyone else is told how to get there.
pub(crate) fn without_graphics_card(root: &Path, device: Option<&str>) -> Result<()> {
    if device != Some("cpu") {
        return Ok(());
    }
    println!(
        "\nNo graphics card was found. Lupa takes over 10 seconds a search on this computer, longer than Oko waits, so most searches would come back in keyword order."
    );
    let has_key = crate::auth::api_key(root)
        .ok()
        .flatten()
        .is_some_and(|key| !crate::config::trim(&key).is_empty());
    if has_key {
        oko::ranking::save_ranker("jev", true)?;
        oko::lupa::stop()?;
        println!(
            "Switched to Jev, using your TypeSafe key. `oko ranker lupa` switches back any time."
        );
    } else {
        println!(
            "For ranked results here, use Jev: run `oko auth login` (it needs a TypeSafe key), then `oko ranker jev`."
        );
    }
    Ok(())
}
/// Lupa, when Oko looks after it: started if it is on this computer, offered
/// once if it is not. Declining leaves setup complete; searches then come back
/// in keyword order until `oko lupa install` is run.
fn lupa_step(root: &Path, quiet: bool) -> Result<()> {
    use std::io::{IsTerminal, Write};
    if !oko::lupa::managed() {
        return Ok(());
    }
    if oko::lupa::installed(&oko::lupa::home()?) {
        // Loading takes a few seconds; the first search finds it running.
        oko::lupa::autostart();
        return Ok(());
    }
    let later = "Lupa is not installed, so searches come back in keyword order. Run `oko lupa install` (once per computer: about 1 GB on a Mac, 6 GB on Linux).";
    if quiet || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        if !quiet {
            println!("{later}");
        }
        return Ok(());
    }
    print!(
        "Lupa is the model that ranks your search results. It is free and runs on this computer.\nIt comes from https://huggingface.co/bartlomein/lupa-68m\nDownload it now (once per computer: about 1 GB on a Mac, 6 GB on Linux)? [Y/n] "
    );
    std::io::stdout().flush()?;
    let download = answer(
        &mut std::io::stdin().lock(),
        &[
            ("", true),
            ("y", true),
            ("yes", true),
            ("n", false),
            ("no", false),
        ],
        "Please type y or n, or press Enter for yes: ",
    )?;
    if download == Some(true) {
        let device = oko::lupa::install()?;
        without_graphics_card(root, device.as_deref())
    } else {
        println!("{later}\nTo rank with Jev instead, run `oko ranker jev`.");
        Ok(())
    }
}
/// What the per-client steps of `run` share: the chosen options and where the
/// installed copies of Oko and ripgrep live.
struct Target<'a> {
    options: &'a Options,
    executable: &'a Path,
    rg: &'a Path,
}
/// What `run` has decided to do before anything is written: the file edits in
/// the order they will be saved, the .gitignore entries (with their comment)
/// and setup's own files to remove.
#[derive(Default)]
struct Plan {
    edits: Vec<Edit>,
    ignored: Vec<(&'static str, &'static str)>,
    // Setup's own OpenCode prompt hook, removed when prefetch is turned off.
    stale_plugins: Vec<PathBuf>,
}
/// Stops setup when a chosen client's project directory is a symlink or not a
/// directory, so nothing is written outside the project.
fn refuse_redirected_dirs(options: &Options) -> Result<()> {
    let wants = |client| options.clients.contains(&client);
    // Refuse project configuration redirected through a symlink.
    let config_dir = options.root.join(".codex");
    if wants(Client::Codex)
        && let Ok(meta) = fs::symlink_metadata(&config_dir)
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        bail!("Project .codex must be a real directory");
    }
    if wants(Client::Cursor)
        && let Ok(meta) = fs::symlink_metadata(options.root.join(".cursor"))
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        bail!("Project .cursor must be a real directory");
    }
    if wants(Client::Antigravity)
        && let Ok(meta) = fs::symlink_metadata(options.root.join(".agents"))
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        bail!("Project .agents must be a real directory");
    }
    for (client, dirs) in [
        (Client::Pi, [".pi", ".pi/extensions"]),
        (Client::OpenCode, [".opencode", ".opencode/plugins"]),
    ] {
        for relative in dirs.into_iter().filter(|_| wants(client)) {
            if let Ok(meta) = fs::symlink_metadata(options.root.join(relative))
                && (meta.file_type().is_symlink() || !meta.is_dir())
            {
                bail!("Project {relative} must be a real directory");
            }
        }
    }
    Ok(())
}
/// Plans the Codex edit: the server entry and prompt hook in .codex/config.toml.
/// The first Codex that accepts Oko's prompt hook. An older one refuses to
/// open a project whose configuration holds it.
const CODEX_WITH_HOOKS: (u64, u64) = (0, 148);

/// `codex-cli 0.145.0` as (0, 145); None for anything else.
fn codex_version(text: &str) -> Option<(u64, u64)> {
    let mut parts = text.split_whitespace().last()?.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// The version of the `codex` command (or `OKO_CODEX`) when it is too old for
/// the prompt hook. With no command found, Codex is taken to be current.
fn old_codex() -> Option<(u64, u64)> {
    let program = env::var_os("OKO_CODEX")
        .map(PathBuf::from)
        .unwrap_or_else(|| executable_name("codex").into());
    let output = Command::new(program)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    codex_version(&String::from_utf8_lossy(&output.stdout))
        .filter(|version| *version < CODEX_WITH_HOOKS)
}

fn codex_edits(target: &Target, plan: &mut Plan) -> Result<()> {
    let options = target.options;
    let config_dir = options.root.join(".codex");
    let path = config_dir.join("config.toml");
    let wanted = options.hooks && options.prefetch;
    let old = wanted.then(old_codex).flatten();
    if let Some((major, minor)) = old {
        println!(
            "Your Codex ({major}.{minor}) is too old for Oko's prompt hook, so it is left out; Oko's search still works. Update Codex to {}.{} or newer, then rerun `oko setup --client codex`.",
            CODEX_WITH_HOOKS.0, CODEX_WITH_HOOKS.1
        );
    }
    let before = text(&path)?;
    let after = config(
        before.as_deref().unwrap_or(""),
        target.executable,
        &options.root,
        target.rg,
        options.offline,
        wanted && old.is_none(),
    )?;
    plan.edits.push(Edit {
        path,
        before,
        after,
    });
    plan.ignored.push((
        "/.codex/config.toml",
        "# Oko: machine-local Codex connection",
    ));
    Ok(())
}
/// The file that holds Oko's OpenCode entry. Setup cannot keep the comments in
/// an `opencode.jsonc`, so beside one it uses `.opencode/opencode.json`, which
/// OpenCode reads as well.
fn opencode_config(root: &Path) -> Result<(PathBuf, &'static str)> {
    if !root.join("opencode.jsonc").exists() {
        return Ok((root.join("opencode.json"), "/opencode.json"));
    }
    if root.join(".opencode/opencode.jsonc").exists() {
        bail!(
            "This project uses opencode.jsonc and .opencode/opencode.jsonc, which setup does not edit. Add the entry from docs/clients.md by hand, or run setup for the other tools with --client."
        );
    }
    Ok((
        root.join(".opencode/opencode.json"),
        "/.opencode/opencode.json",
    ))
}
/// Plans the OpenCode edits: its configuration and the prompt-hook plugin. Returns
/// whether an opencode.json that was already there is changed.
fn opencode_edits(target: &Target, plan: &mut Plan) -> Result<bool> {
    let options = target.options;
    let mut shared_opencode = false;
    let (path, ignore) = opencode_config(&options.root)?;
    let before = text(&path)?;
    let after = opencode(
        before.as_deref().unwrap_or(""),
        target.executable,
        &options.root,
        target.rg,
        options.offline,
    )?;
    // A file that was already here may be shared; only a new one is ignored.
    if before.is_none() {
        plan.ignored
            .push((ignore, "# Oko: machine-local OpenCode connection"));
    } else {
        shared_opencode = before.as_deref() != Some(&after);
    }
    plan.edits.push(Edit {
        path,
        before,
        after,
    });
    let plugin = options.root.join(OPENCODE_PLUGIN_PATH);
    let existing = text(&plugin)?;
    let managed = existing
        .as_deref()
        .is_some_and(|text| text.starts_with(OPENCODE_PLUGIN_MARKER));
    if options.hooks && options.prefetch {
        if existing.is_some() && !managed {
            bail!(
                "{OPENCODE_PLUGIN_PATH} exists and was not written by setup; rename it or run setup with --no-prefetch."
            );
        }
        plan.edits.push(Edit {
            path: plugin,
            before: existing,
            after: plugin_source(
                OPENCODE_PLUGIN,
                target.executable,
                &options.root,
                target.rg,
                options.offline,
            )?,
        });
        plan.ignored.push((
            "/.opencode/plugins/oko-prefetch.js",
            "# Oko: machine-local prompt hook for OpenCode",
        ));
    } else if managed {
        plan.stale_plugins.push(plugin);
    }
    Ok(shared_opencode)
}
/// Plans the Pi edits: .pi/mcp.json and the prompt-hook extension. Returns
/// whether a .pi/mcp.json that was already there is changed.
fn pi_edits(target: &Target, plan: &mut Plan) -> Result<bool> {
    let options = target.options;
    let mut shared_pi = false;
    let path = options.root.join(".pi/mcp.json");
    let before = text(&path)?;
    let after = pi_config(
        before.as_deref().unwrap_or(""),
        target.executable,
        &options.root,
        target.rg,
        options.offline,
    )?;
    if before.is_none() {
        plan.ignored
            .push(("/.pi/mcp.json", "# Oko: machine-local Pi connection"));
    } else {
        shared_pi = before.as_deref() != Some(&after);
    }
    plan.edits.push(Edit {
        path,
        before,
        after,
    });
    let plugin = options.root.join(PI_PLUGIN_PATH);
    let existing = text(&plugin)?;
    let managed = existing
        .as_deref()
        .is_some_and(|text| text.starts_with(PI_PLUGIN_MARKER));
    if options.hooks && options.prefetch {
        if existing.is_some() && !managed {
            bail!(
                "{PI_PLUGIN_PATH} exists and was not written by setup; rename it or run setup with --no-prefetch."
            );
        }
        plan.edits.push(Edit {
            path: plugin,
            before: existing,
            after: plugin_source(
                PI_PLUGIN,
                target.executable,
                &options.root,
                target.rg,
                options.offline,
            )?,
        });
        plan.ignored.push((
            "/.pi/extensions/oko-prefetch.js",
            "# Oko: machine-local prompt hook for Pi",
        ));
    } else if managed {
        plan.stale_plugins.push(plugin);
    }
    Ok(shared_pi)
}
/// Plans the Cursor edits: mcp.json, hooks.json, the rule and cli.json under
/// .cursor. Returns whether an mcp.json or hooks.json already there is changed.
fn cursor_edits(target: &Target, plan: &mut Plan) -> Result<bool> {
    let options = target.options;
    let mut shared_cursor = false;
    let path = options.root.join(".cursor/mcp.json");
    let before = text(&path)?;
    let after = mcp_servers(
        ".cursor/mcp.json",
        Client::Cursor,
        before.as_deref().unwrap_or(""),
        target.executable,
        &options.root,
        target.rg,
        options.offline,
    )?;
    if before.is_none() {
        plan.ignored.push((
            "/.cursor/mcp.json",
            "# Oko: machine-local Cursor connection",
        ));
    } else {
        shared_cursor = before.as_deref() != Some(&after);
    }
    plan.edits.push(Edit {
        path,
        before,
        after,
    });
    let path = options.root.join(".cursor/hooks.json");
    let before = text(&path)?;
    if let Some(after) = cursor_hooks(
        before.as_deref().unwrap_or(""),
        target.executable,
        &options.root,
        options.offline,
        options.hooks && options.prefetch,
    )? {
        if before.is_none() {
            plan.ignored.push((
                "/.cursor/hooks.json",
                "# Oko: machine-local prompt hook for Cursor",
            ));
        } else {
            shared_cursor = true;
        }
        plan.edits.push(Edit {
            path,
            before,
            after,
        });
    }
    let rule = options.root.join(CURSOR_RULE_PATH);
    let existing = text(&rule)?;
    let managed = existing
        .as_deref()
        .is_some_and(|text| text.contains(CURSOR_RULE_MARKER));
    if options.hooks && options.prefetch && options.instructions {
        if existing.is_some() && !managed {
            bail!(
                "{CURSOR_RULE_PATH} exists and was not written by setup; rename it or run setup with --no-prefetch."
            );
        }
        // Like the guidance, it names no path on this machine and can be shared.
        plan.edits.push(Edit {
            path: rule,
            before: existing,
            after: CURSOR_RULE.into(),
        });
    } else if managed {
        plan.stale_plugins.push(rule);
    }
    // The rule names no path on this machine, so the file can be shared.
    let path = options.root.join(".cursor/cli.json");
    let before = text(&path)?;
    let after = cursor_permissions(before.as_deref().unwrap_or(""))?;
    plan.edits.push(Edit {
        path,
        before,
        after,
    });
    Ok(shared_cursor)
}
/// Plans the Antigravity edits: mcp_config.json and hooks.json under .agents.
/// Returns whether one that was already there is changed.
fn antigravity_edits(target: &Target, plan: &mut Plan) -> Result<bool> {
    let options = target.options;
    let path = options.root.join(".agents/mcp_config.json");
    let before = text(&path)?;
    let after = mcp_servers(
        ".agents/mcp_config.json",
        Client::Antigravity,
        before.as_deref().unwrap_or(""),
        target.executable,
        &options.root,
        target.rg,
        options.offline,
    )?;
    // Otherwise the agent sees only the tool's name until it reads a file.
    let mut doc: serde_json::Value = serde_json::from_str(&after)?;
    let search = &mut doc["mcpServers"]["oko"]["tools"]["search"]["eager"];
    let after = if *search == true {
        after
    } else {
        *search = true.into();
        serde_json::to_string_pretty(&doc)? + "\n"
    };
    let mut shared = before.as_ref().is_some_and(|before| *before != after);
    if before.is_none() {
        plan.ignored.push((
            "/.agents/mcp_config.json",
            "# Oko: machine-local Antigravity connection",
        ));
    }
    plan.edits.push(Edit {
        path,
        before,
        after,
    });
    let path = options.root.join(".agents/hooks.json");
    let before = text(&path)?;
    if let Some(after) = antigravity_hooks(
        before.as_deref().unwrap_or(""),
        target.executable,
        &options.root,
        options.offline,
        options.hooks && options.prefetch,
    )? {
        if before.is_none() {
            plan.ignored.push((
                "/.agents/hooks.json",
                "# Oko: machine-local prompt hook for Antigravity",
            ));
        } else {
            shared = true;
        }
        plan.edits.push(Edit {
            path,
            before,
            after,
        });
    }
    Ok(shared)
}
/// Plans the Claude Code edit: hooks and the permission rule in
/// .claude/settings.local.json.
fn claude_settings_edit(target: &Target, plan: &mut Plan) -> Result<()> {
    let options = target.options;
    let path = options.root.join(".claude").join("settings.local.json");
    let before = text(&path)?;
    let after = claude_settings(
        before.as_deref().unwrap_or(""),
        target.executable,
        options.prefetch,
    )?;
    plan.edits.push(Edit {
        path,
        before,
        after,
    });
    plan.ignored.push((
        "/.claude/settings.local.json",
        "# Oko: machine-local Claude Code hooks and permissions",
    ));
    Ok(())
}
/// Plans the managed search section in each instruction file the chosen
/// clients read, one edit per distinct file.
fn instruction_edits(options: &Options, edits: &mut Vec<Edit>) -> Result<()> {
    // Codex, OpenCode, Pi, Cursor and Antigravity read AGENTS.md; Claude Code reads CLAUDE.md, which
    // may itself import AGENTS.md.
    let agents = options.root.join("AGENTS.md");
    let mut paths = Vec::new();
    for client in &options.clients {
        let path = match client {
            Client::Codex | Client::Pi if options.root.join("AGENTS.override.md").exists() => {
                options.root.join("AGENTS.override.md")
            }
            Client::Claude => {
                let own = instruction_file(&options.root, options.root.join("CLAUDE.md"))?;
                if text(&own)?.is_some_and(|text| text.contains("@AGENTS.md")) {
                    agents.clone()
                } else {
                    own
                }
            }
            _ => agents.clone(),
        };
        // A linked CLAUDE.md and AGENTS.md are one file and get one section.
        let path = instruction_file(&options.root, path)?;
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    for path in paths {
        let before = text(&path)?;
        let after = instructions(before.as_deref().unwrap_or(""), options.offline)?;
        edits.push(Edit {
            path,
            before,
            after,
        });
    }
    Ok(())
}
/// Plans the .gitignore edit: adds /.env and each machine-local file setup
/// creates, skipping entries that are already listed.
fn gitignore_edit(root: &Path, mut ignored: Vec<(&'static str, &'static str)>) -> Result<Edit> {
    let ignore_path = root.join(".gitignore");
    let original = text(&ignore_path)?;
    let mut updated = original.clone().unwrap_or_default();
    ignored.push(("/.env", ""));
    for (entry, comment) in ignored {
        if updated.lines().any(|line| line == entry) {
            continue;
        }
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        if !comment.is_empty() {
            updated.push_str(&format!("\n{comment}\n"));
        }
        updated.push_str(&format!("{entry}\n"));
    }
    Ok(Edit {
        path: ignore_path,
        before: original,
        after: updated,
    })
}
/// Prints what setup did and what to do next in each client, with a note for
/// every shared file that now holds paths for this machine.
fn print_summary(
    options: &Options,
    executable: &Path,
    shared_pi: bool,
    shared_cursor: bool,
    shared_antigravity: bool,
    shared_opencode: bool,
) {
    println!(
        "Oko installed: {}\nMCP startup and search-tool discovery verified.",
        executable.display()
    );
    for client in &options.clients {
        println!(
            "{}",
            match client {
                Client::Codex =>
                    "Codex project configuration saved. Open this project in Codex, trust it if prompted, and start a new session. When Codex shows \"Hooks need review\", choose \"Trust all and continue\" to turn on Oko's prompt hook (or use /hooks later). Use /mcp to check the connection.",
                Client::Claude =>
                    "Claude Code connection added for this project and user, with its hooks and permission in .claude/settings.local.json. Start a new session and use /mcp to check it.",
                Client::Pi =>
                    "Pi project configuration saved (requires Pi 1.0+). Start Pi, trust the project, and use /mcp to check Oko. Existing sessions need /reload. Built-in MCP must be enabled; legacy MCP adapter extensions can replace it.",
                Client::OpenCode =>
                    "OpenCode project configuration saved, with Oko's prompt hook in .opencode/plugins/. Start a new session and ask it a code question. `opencode mcp list` shows the connection; OpenCode 2 may need a second try while it starts.",
                Client::Cursor =>
                    "Cursor project configuration saved in .cursor/: the MCP connection, Oko's prompt hook with its rule in .cursor/rules/oko.mdc, and a permission that lets the Cursor CLI run Oko's search. Cursor adds project servers switched off: open the project in Cursor, go to Customize > MCPs, click oko and turn it on, then start a new chat.",
                Client::Antigravity =>
                    "Antigravity project configuration saved in .agents/: the MCP connection and Oko's prompt hook, for the app and the agy command. Open this project in Antigravity, trust the folder if it asks, and start a new chat.",
            }
        );
    }
    if !options.offline
        && oko::ranking::Backend::from_env().is_ok_and(|backend| backend.needs_typesafe_key())
    {
        println!("No Jev request was made; key validity and tool selection are not yet tested.");
    }
    if shared_pi {
        println!(
            ".pi/mcp.json already existed, so it was not added to .gitignore; it now holds paths for this machine. Keep that change out of shared commits."
        );
    }
    if shared_cursor {
        println!(
            ".cursor/mcp.json or .cursor/hooks.json already existed, so it was not added to .gitignore; it now holds paths for this machine. Keep that change out of shared commits."
        );
    }
    if shared_antigravity {
        println!(
            ".agents/mcp_config.json or .agents/hooks.json already existed, so it was not added to .gitignore; it now holds paths for this machine. Keep that change out of shared commits."
        );
    }
    if shared_opencode {
        println!(
            "The project's OpenCode configuration already existed, so it was not added to .gitignore; it now holds paths for this machine. Keep that change out of shared commits."
        );
    }
    println!(
        "Machine-specific configuration that setup created is added to .gitignore (already-tracked files remain tracked). Run setup for each project you want to connect."
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_command_pasted_at_a_question_is_not_an_answer() {
        let choices = [("", true), ("y", true), ("n", false)];
        let typed = |text: &str| answer(&mut text.as_bytes(), &choices, "again").unwrap();
        assert_eq!(typed("\n"), Some(true));
        assert_eq!(typed(" Y \n"), Some(true));
        assert_eq!(typed("n\n"), Some(false));
        assert_eq!(typed("oko ask \"where?\"\n\n"), Some(true));
        assert_eq!(typed("oko ask \"where?\"\nn\n"), Some(false));
        assert_eq!(typed("oko ask \"where?\"\n"), None);
        assert_eq!(typed(""), None);
    }
    #[test]
    fn codex_versions_are_compared_by_number() {
        assert_eq!(codex_version("codex-cli 0.145.0\n"), Some((0, 145)));
        assert_eq!(codex_version("codex-cli 0.150.0-alpha.2"), Some((0, 150)));
        assert_eq!(codex_version("something else"), None);
        assert!((0, 99) < CODEX_WITH_HOOKS && (1, 0) > CODEX_WITH_HOOKS);
    }
    #[test]
    fn lupa_gets_the_short_instructions_and_other_rerankers_the_long_ones() {
        let (lupa, other) = (guidance_for(true), guidance_for(false));
        for text in [lupa, other] {
            assert!(text.starts_with(START) && text.ends_with(END));
            assert!(text.contains("## Oko code search"));
        }
        assert!(
            lupa.len() * 2 < other.len(),
            "{} {}",
            lupa.len(),
            other.len()
        );
        assert!(lupa.contains("the search is already done"));
        assert!(other.contains("| Looking for | Use |") && !lupa.contains("| Looking for |"));
        let chosen = |reranker: Option<&str>| {
            uses_lupa(|name| {
                reranker
                    .filter(|_| name == "OKO_RERANKER")
                    .map(str::to_owned)
            })
        };
        assert_eq!(chosen(None), oko::ranking::DEFAULT_RERANKER == "lupa");
        assert!(chosen(Some("lupa")));
        for other in ["jev", "rerank-api", "no-such-reranker"] {
            assert!(!chosen(Some(other)), "{other}");
        }
    }
    #[test]
    fn codex_gets_one_prompt_hook_beside_the_users_own() {
        let theirs = "[[hooks.UserPromptSubmit]]\n[[hooks.UserPromptSubmit.hooks]]\ntype = \"command\"\ncommand = \"./ticket.sh\"\n";
        let run = |original: &str, prefetch: bool| {
            config(
                original,
                Path::new("/bin/oko"),
                Path::new("/project"),
                Path::new("/bin/rg"),
                false,
                prefetch,
            )
            .unwrap()
        };
        let twice = run(&run(theirs, true), true);
        let doc: DocumentMut = twice.parse().unwrap();
        let groups = doc["hooks"]["UserPromptSubmit"]
            .as_array_of_tables()
            .unwrap();
        assert_eq!(groups.len(), 2, "{twice}");
        let handler = |index: usize| {
            groups.get(index).unwrap()["hooks"]
                .as_array_of_tables()
                .unwrap()
                .get(0)
                .unwrap()
                .clone()
        };
        assert_eq!(handler(0)["command"].as_str(), Some("./ticket.sh"));
        let oko = handler(1);
        assert_eq!(oko["type"].as_str(), Some("mcp_tool"));
        assert_eq!(oko["server"].as_str(), Some("oko"));
        assert_eq!(oko["tool"].as_str(), Some("search"));
        let input = oko["input"].as_inline_table().unwrap();
        assert_eq!(
            input.get("question").and_then(|v| v.as_str()),
            Some("${prompt}")
        );
        assert_eq!(
            input.get("prefetch").and_then(|v| v.as_str()),
            Some("codex:${session_id}")
        );
        assert_eq!(oko["timeout"].as_integer(), Some(15));
        // Turned off: setup's handler goes, the user's stays.
        let off: DocumentMut = run(&twice, false).parse().unwrap();
        assert_eq!(
            off["hooks"]["UserPromptSubmit"]
                .as_array_of_tables()
                .unwrap()
                .len(),
            1
        );
        // Never added, nothing written.
        assert!(!run("", false).contains("hooks"));
    }
    #[test]
    fn updating_owned_config_keeps_user_options_and_other_environment() {
        let first = config(
            "",
            Path::new("/bin/oko"),
            Path::new("/project"),
            Path::new("/bin/rg"),
            false,
            true,
        )
        .unwrap();
        let mut doc: DocumentMut = first.parse().unwrap();
        doc["mcp_servers"]["oko"]["required"] = value(true);
        doc["mcp_servers"]["oko"]["env"]["TYPESAFE_DEFAULT_MODEL"] = value("custom");
        let updated = config(
            &doc.to_string(),
            Path::new("/new/oko"),
            Path::new("/project"),
            Path::new("/new/rg"),
            true,
            true,
        )
        .unwrap();
        let doc: DocumentMut = updated.parse().unwrap();
        assert_eq!(doc["mcp_servers"]["oko"]["required"].as_bool(), Some(true));
        assert_eq!(
            doc["mcp_servers"]["oko"]["env"]["TYPESAFE_DEFAULT_MODEL"].as_str(),
            Some("custom")
        );
        assert_eq!(
            doc["mcp_servers"]["oko"]["command"].as_str(),
            Some("/new/oko")
        );
    }
    #[test]
    fn intervening_edits_are_not_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        fs::write(&path, "user changed this").unwrap();
        let edit = Edit {
            path: path.clone(),
            before: Some("old".into()),
            after: "new".into(),
        };
        assert!(apply(&[edit], &temp.path().join("backups"), false).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "user changed this");
    }
}
