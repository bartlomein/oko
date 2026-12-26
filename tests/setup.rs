//! Setup runs only against disposable projects and explicit temporary install directories.
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use toml_edit::DocumentMut;
fn setup(exe: &Path, root: &Path, install: &Path, extra: &[&str]) -> Output {
    setup_command(exe, root, install, extra).output().unwrap()
}
fn setup_command(exe: &Path, root: &Path, install: &Path, extra: &[&str]) -> Command {
    let mut command = Command::new(exe);
    command
        .arg("setup")
        .arg("--root")
        .arg(root)
        .arg("--install-dir")
        .arg(install)
        .args(extra)
        .env_remove("TYPESAFE_API_KEY")
        .env_remove("OKO_RERANKER")
        .env_remove("OKO_RERANKER_URL")
        // The Codex on the machine running the tests does not decide them.
        .env("OKO_CODEX", "/no-codex-here")
        .env("TYPESAFE_BASE_URL", "http://127.0.0.1:1")
        // Never this computer's own Lupa or saved choices: no test starts a
        // model server or follows the developer's `oko ranker`.
        .env("OKO_LUPA_HOME", install.join("no-lupa-here"))
        .env("OKO_CONFIG_DIR", install.join("config"));
    command
}
fn executable() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_oko"))
}
fn assert_ok(output: &Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
#[test]
fn setup_installs_verifies_preserves_and_is_repeatable() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project with spaces");
    let install = temp.path().join("stable bin");
    fs::create_dir_all(root.join(".codex")).unwrap();
    let original = "# Keep this comment\nmodel = \"custom-model\"\n\n[mcp_servers.other]\ncommand = \"untouched\"\n";
    fs::write(root.join(".codex/config.toml"), original).unwrap();
    fs::write(
        root.join("AGENTS.md"),
        "# Existing instructions\nPreserve this text.\n",
    )
    .unwrap();
    fs::write(root.join(".gitignore"), "target/\n").unwrap();
    let output = setup(executable(), &root, &install, &["--no-jev"]);
    assert_ok(&output);
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("MCP startup and search-tool discovery verified")
    );
    let config = fs::read_to_string(root.join(".codex/config.toml")).unwrap();
    assert!(config.starts_with("# Keep this comment"));
    let doc: DocumentMut = config.parse().unwrap();
    assert_eq!(doc["model"].as_str(), Some("custom-model"));
    assert_eq!(
        doc["mcp_servers"]["other"]["command"].as_str(),
        Some("untouched")
    );
    let server = &doc["mcp_servers"]["oko"];
    let binary = Path::new(server["command"].as_str().unwrap());
    assert!(binary.starts_with(install.canonicalize().unwrap()));
    assert!(binary.is_file());
    assert!(Path::new(server["env"]["OKO_RIPGREP"].as_str().unwrap()).is_file());
    assert_eq!(server["tool_timeout_sec"].as_integer(), Some(120));
    assert_eq!(
        server["args"].as_array().unwrap().get(3).unwrap().as_str(),
        Some("--no-jev")
    );
    fs::write(root.join("auth.rs"), "fn authenticate() {}\n").unwrap();
    let search = Command::new(binary)
        .current_dir(&root)
        .env("PATH", "")
        .env(
            "OKO_RIPGREP",
            server["env"]["OKO_RIPGREP"].as_str().unwrap(),
        )
        .args(["ask", "authentication", "--no-jev", "--json"])
        .output()
        .unwrap();
    assert_ok(&search);
    assert!(String::from_utf8_lossy(&search.stdout).contains("auth.rs"));
    let agents = fs::read_to_string(root.join("AGENTS.md")).unwrap();
    assert!(agents.starts_with("# Existing instructions\nPreserve this text.\n"));
    assert_eq!(agents.matches("<!-- oko:search:start -->").count(), 1);
    assert!(
        fs::read_to_string(root.join(".gitignore"))
            .unwrap()
            .starts_with("target/\n")
    );
    let backup_count = fs::read_dir(install.join("setup-backups")).unwrap().count();
    assert_eq!(backup_count, 3);
    assert_ok(&setup(binary, &root, &install, &["--no-jev"]));
    assert_eq!(
        fs::read_to_string(root.join(".codex/config.toml")).unwrap(),
        config
    );
    assert_eq!(fs::read_to_string(root.join("AGENTS.md")).unwrap(), agents);
    assert_eq!(
        fs::read_dir(install.join("setup-backups")).unwrap().count(),
        backup_count
    );
}
#[test]
fn downloaded_copy_can_be_deleted_after_setup() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    fs::write(root.join(".gitignore"), "/.codex/config.toml").unwrap();
    let download = temp.path().join("downloaded-oko");
    fs::copy(executable(), &download).unwrap();
    let install = temp.path().join("installed");
    assert_ok(&setup(
        &download,
        &root,
        &install,
        &["--no-jev", "--no-instructions"],
    ));
    fs::remove_file(download).unwrap();
    assert_eq!(
        fs::read_to_string(root.join(".gitignore")).unwrap(),
        "/.codex/config.toml\n/.env\n"
    );
    assert!(!root.join("AGENTS.md").exists());
    let doc: DocumentMut = fs::read_to_string(root.join(".codex/config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let binary = Path::new(doc["mcp_servers"]["oko"]["command"].as_str().unwrap());
    assert_ok(
        &Command::new(binary)
            .args(["mcp", "--help"])
            .output()
            .unwrap(),
    );
}
#[test]
fn project_env_key_is_not_written_to_configuration_or_backups() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    fs::write(root.join(".env"), "TYPESAFE_API_KEY=fake-setup-secret\n").unwrap();
    let install = temp.path().join("installed");
    let output = setup(executable(), &root, &install, &[]);
    assert_ok(&output);
    for path in [
        root.join(".codex/config.toml"),
        root.join("AGENTS.md"),
        root.join(".gitignore"),
    ] {
        assert!(
            !fs::read_to_string(path)
                .unwrap()
                .contains("fake-setup-secret")
        );
    }
    assert!(!String::from_utf8_lossy(&output.stdout).contains("fake-setup-secret"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("fake-setup-secret"));
    assert!(!install.join("setup-backups").exists());
}
#[test]
fn conflicting_or_malformed_config_is_not_overwritten() {
    for original in [
        "[invalid",
        "[mcp_servers.oko]\ncommand = 'someone-elses-server'\n",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        fs::create_dir_all(root.join(".codex")).unwrap();
        fs::write(root.join(".codex/config.toml"), original).unwrap();
        let output = setup(executable(), &root, &temp.path().join("bin"), &["--no-jev"]);
        assert!(!output.status.success());
        assert_eq!(
            fs::read_to_string(root.join(".codex/config.toml")).unwrap(),
            original
        );
        assert!(!root.join("AGENTS.md").exists());
    }
}
#[test]
fn malformed_guidance_and_empty_credentials_leave_config_unchanged() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("AGENTS.md"),
        "<!-- oko:search:start -->\nunfinished",
    )
    .unwrap();
    let install = temp.path().join("bin");
    assert!(
        !setup(executable(), &root, &install, &["--no-jev"])
            .status
            .success()
    );
    assert!(!root.join(".codex/config.toml").exists());
    fs::remove_file(root.join("AGENTS.md")).unwrap();
    fs::write(root.join(".env"), "TYPESAFE_API_KEY=\n").unwrap();
    // The key matters only where Jev is the reranker.
    let output = setup_command(executable(), &root, &install, &[])
        .env("OKO_RERANKER", "jev")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("empty TYPESAFE_API_KEY"));
    assert!(!root.join(".codex/config.toml").exists());
}
#[cfg(unix)]
#[test]
fn a_codex_too_old_for_the_prompt_hook_gets_the_connection_without_it() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    let codex = temp.path().join("codex");
    for (version, hook) in [("0.148.0", true), ("0.145.0", false), ("0.180.0", true)] {
        fs::write(&codex, format!("#!/bin/sh\necho 'codex-cli {version}'\n")).unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
        let output = setup_command(
            executable(),
            &root,
            &temp.path().join("bin"),
            &["--no-jev", "--client", "codex"],
        )
        .env("OKO_CODEX", &codex)
        .output()
        .unwrap();
        assert_ok(&output);
        let config = fs::read_to_string(root.join(".codex/config.toml")).unwrap();
        assert!(config.contains("[mcp_servers.oko]"), "{config}");
        assert_eq!(config.contains("mcp_tool"), hook, "{version}: {config}");
        let said = String::from_utf8_lossy(&output.stdout).contains("too old for Oko's prompt");
        assert_eq!(said, !hook, "{version}");
    }
}
#[test]
fn someone_who_ranks_with_jev_stays_on_jev_until_setup_can_ask() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    fs::write(root.join(".env"), "TYPESAFE_API_KEY=a-key\n").unwrap();
    let install = temp.path().join("bin");
    // As `oko upgrade` runs it: no terminal to ask in.
    let output = setup(
        executable(),
        &root,
        &install,
        &["--client", "codex", "--quiet"],
    );
    assert_ok(&output);
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(install.join("config/settings.json")).unwrap()).unwrap();
    assert_eq!(saved["ranker"], "jev");
    assert_eq!(saved["asked"], false);
    // The upgrade tells them about Lupa, once.
    let news = "Oko now has Lupa";
    assert!(String::from_utf8_lossy(&output.stdout).contains(news));
    let again = setup(
        executable(),
        &root,
        &install,
        &["--client", "codex", "--quiet"],
    );
    assert_ok(&again);
    assert!(!String::from_utf8_lossy(&again.stdout).contains(news));
    // Jev's instructions, not Lupa's short ones.
    let guidance = fs::read_to_string(root.join("AGENTS.md")).unwrap();
    assert!(guidance.contains("| Looking for | Use |"), "{guidance}");
    // A new user, with no key, is left on the default and nothing is saved.
    let other = temp.path().join("other");
    fs::create_dir(&other).unwrap();
    // An empty override hides any key saved on the machine running this test.
    fs::write(other.join(".env"), "TYPESAFE_API_KEY=\n").unwrap();
    let fresh = temp.path().join("fresh-bin");
    assert_ok(&setup(
        executable(),
        &other,
        &fresh,
        &["--client", "codex", "--quiet"],
    ));
    assert!(!fresh.join("config/settings.json").exists());
}
#[test]
fn lupa_needs_no_key_and_setup_says_when_it_is_not_installed() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    let output = setup_command(
        executable(),
        &root,
        &temp.path().join("bin"),
        &["--client", "codex"],
    )
    .env("OKO_RERANKER", "lupa")
    .output()
    .unwrap();
    assert_ok(&output);
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("oko lupa install"), "{said}");
    assert!(!said.contains("TypeSafe key"), "{said}");
    assert!(root.join(".codex/config.toml").exists());
}
#[cfg(unix)]
#[test]
fn symlinked_config_directory_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let outside = temp.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.join(".codex")).unwrap();
    assert!(
        !setup(executable(), &root, &temp.path().join("bin"), &["--no-jev"])
            .status
            .success()
    );
    assert!(!outside.join("config.toml").exists());
}
#[test]
fn opencode_setup_merges_the_connection_and_is_repeatable() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let install = temp.path().join("bin");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("opencode.json"),
        r#"{"model":"custom","mcp":{"other":{"type":"local","command":["untouched"]}}}"#,
    )
    .unwrap();
    let output = setup(
        executable(),
        &root,
        &install,
        &["--no-jev", "--client", "opencode"],
    );
    assert_ok(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("Keep that change out of shared"));
    let saved = fs::read_to_string(root.join("opencode.json")).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(doc["model"], "custom");
    assert_eq!(doc["mcp"]["other"]["command"][0], "untouched");
    let server = &doc["mcp"]["oko"];
    assert_eq!(server["type"], "local");
    assert_eq!(server["enabled"], true);
    assert_eq!(server["codemode"], false);
    let command = server["command"].as_array().unwrap();
    assert!(Path::new(command[0].as_str().unwrap()).is_file());
    assert_eq!(command[1], "mcp");
    assert_eq!(command[3], root.canonicalize().unwrap().to_str().unwrap());
    assert_eq!(command[4], "--no-jev");
    assert!(Path::new(server["environment"]["OKO_RIPGREP"].as_str().unwrap()).is_file());
    assert!(
        fs::read_to_string(root.join("AGENTS.md"))
            .unwrap()
            .contains("<!-- oko:search:start -->")
    );
    assert!(!root.join(".pi").exists());
    assert!(!root.join(".codex").exists());
    assert!(!root.join("CLAUDE.md").exists());
    // A file that was already there may be shared, so it is not ignored;
    // the prompt hook plugin holds this machine's paths, so it is.
    let ignore = fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(
        !ignore.lines().any(|line| line == "/opencode.json"),
        "{ignore}"
    );
    assert!(
        ignore
            .lines()
            .any(|line| line == "/.opencode/plugins/oko-prefetch.js"),
        "{ignore}"
    );
    assert_ok(&setup(
        executable(),
        &root,
        &install,
        &["--no-jev", "--client", "opencode"],
    ));
    assert_eq!(
        fs::read_to_string(root.join("opencode.json")).unwrap(),
        saved
    );

    let fresh = temp.path().join("fresh");
    fs::create_dir(&fresh).unwrap();
    assert_ok(&setup(
        executable(),
        &fresh,
        &install,
        &["--no-jev", "--client", "opencode"],
    ));
    assert!(
        fs::read_to_string(fresh.join(".gitignore"))
            .unwrap()
            .lines()
            .any(|line| line == "/opencode.json")
    );
}
/// OpenCode 2's own layout: servers under `mcp.servers`, no `enabled`.
#[test]
fn opencode_2_configuration_gets_the_entry_in_its_own_layout() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let install = temp.path().join("bin");
    fs::create_dir(&root).unwrap();
    // An entry an earlier setup left in the OpenCode 1 place moves.
    fs::write(
        root.join("opencode.json"),
        r#"{"mcp":{"oko":{"type":"local","command":["/old/oko","mcp"],"enabled":true,"environment":{"CUSTOM":"keep"}},"servers":{"other":{"type":"local","command":["untouched"]}}}}"#,
    )
    .unwrap();
    let args = ["--no-jev", "--client", "opencode"];
    assert_ok(&setup(executable(), &root, &install, &args));
    let saved = fs::read_to_string(root.join("opencode.json")).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&saved).unwrap();
    assert!(doc["mcp"].get("oko").is_none(), "{saved}");
    let servers = &doc["mcp"]["servers"];
    assert_eq!(servers["other"]["command"][0], "untouched");
    let server = &servers["oko"];
    assert_eq!(server["command"][1], "mcp");
    assert_ne!(server["command"][0], "/old/oko");
    assert_eq!(server["codemode"], false);
    assert_eq!(server["environment"]["CUSTOM"], "keep");
    assert!(server.get("enabled").is_none(), "{saved}");
    assert_ok(&setup(executable(), &root, &install, &args));
    assert_eq!(
        fs::read_to_string(root.join("opencode.json")).unwrap(),
        saved
    );
}
/// `opencode.jsonc` may hold comments setup would lose, so it stays as it is.
#[test]
fn opencode_jsonc_is_left_alone_and_the_entry_goes_beside_it() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    let original = "{\n  // a comment\n  \"model\": \"custom\",\n}\n";
    fs::write(root.join("opencode.jsonc"), original).unwrap();
    assert_ok(&setup(
        executable(),
        &root,
        &temp.path().join("bin"),
        &["--no-jev", "--client", "opencode"],
    ));
    assert_eq!(
        fs::read_to_string(root.join("opencode.jsonc")).unwrap(),
        original
    );
    assert!(!root.join("opencode.json").exists());
    let saved = fs::read_to_string(root.join(".opencode/opencode.json")).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(doc["mcp"]["oko"]["command"][1], "mcp");
    let ignore = fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(
        ignore
            .lines()
            .any(|line| line == "/.opencode/opencode.json"),
        "{ignore}"
    );
}
#[test]
fn opencode_configuration_setup_cannot_own_is_not_overwritten() {
    for (name, original) in [
        (
            "opencode.json",
            "{\n  // a comment\n  \"model\": \"custom\"\n}\n",
        ),
        (
            "opencode.json",
            r#"{"mcp":{"oko":{"type":"local","command":["someone-elses-server"]}}}"#,
        ),
        (
            "opencode.json",
            r#"{"mcp":{"servers":{"oko":{"type":"local","command":["someone-elses-server"]}}}}"#,
        ),
        (".opencode/opencode.jsonc", "{}"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        fs::create_dir(&root).unwrap();
        if name.starts_with(".opencode/") {
            fs::create_dir(root.join(".opencode")).unwrap();
            fs::write(root.join("opencode.jsonc"), "{}").unwrap();
        }
        fs::write(root.join(name), original).unwrap();
        let output = setup(
            executable(),
            &root,
            &temp.path().join("bin"),
            &["--no-jev", "--client", "opencode"],
        );
        assert!(!output.status.success(), "{name}: {original}");
        assert_eq!(fs::read_to_string(root.join(name)).unwrap(), original);
        assert!(!root.join("AGENTS.md").exists());
        assert!(!root.join(".gitignore").exists());
    }
}
/// A stand-in for the claude command: logs each call, and answers `mcp get`
/// with the described connection when one is supplied.
#[cfg(unix)]
fn fake_claude(dir: &Path, described: Option<&str>) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-claude");
    let log = dir.join("claude.log");
    let get = match described {
        Some(text) => format!("printf '%s\\n' '{text}'; exit 0"),
        None => "echo 'No MCP server named \"oko\".' >&2; exit 1".into(),
    };
    fs::write(
        &path,
        format!(
            "#!/bin/sh\nprintf '%s|' \"$@\" >> '{}'\necho >> '{}'\nif [ \"$1 $2\" = 'mcp get' ]; then {get}; fi\nexit 0\n",
            log.display(),
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}
#[cfg(unix)]
fn setup_claude(root: &Path, install: &Path, claude: &Path) -> Output {
    Command::new(executable())
        .args(["setup", "--no-jev", "--client", "claude", "--root"])
        .arg(root)
        .arg("--install-dir")
        .arg(install)
        .env("OKO_CLAUDE", claude)
        .output()
        .unwrap()
}
#[cfg(unix)]
#[test]
fn claude_setup_registers_a_local_connection_and_writes_its_instructions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project with spaces");
    let install = temp.path().join("bin");
    fs::create_dir(&root).unwrap();
    let claude = fake_claude(temp.path(), None);
    assert_ok(&setup_claude(&root, &install, &claude));
    let log = fs::read_to_string(temp.path().join("claude.log")).unwrap();
    let added = log
        .lines()
        .find(|line| line.starts_with("mcp|add-json|"))
        .unwrap();
    let installed = install.canonicalize().unwrap();
    let server: serde_json::Value = serde_json::from_str(
        added
            .strip_prefix("mcp|add-json|--scope|local|oko|")
            .and_then(|rest| rest.strip_suffix('|'))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        server,
        serde_json::json!({
            "type": "stdio",
            "command": installed.join("oko"),
            "args": ["mcp", "--root", root.canonicalize().unwrap(), "--no-jev"],
            "env": {"OKO_RIPGREP": installed.join("rg")},
            // Loaded up front, so agents and their explorers see the tool itself.
            "alwaysLoad": true,
        })
    );
    assert!(!log.contains("mcp|remove|"));
    assert!(
        fs::read_to_string(root.join("CLAUDE.md"))
            .unwrap()
            .contains("<!-- oko:search:start -->")
    );
    assert!(!root.join("AGENTS.md").exists());
    assert!(!root.join(".codex").exists());
    assert!(!root.join("opencode.json").exists());
}
#[cfg(unix)]
#[test]
fn claude_setup_replaces_its_own_connection_and_refuses_another() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    // CLAUDE.md that imports AGENTS.md: the guidance belongs in AGENTS.md.
    fs::write(root.join("CLAUDE.md"), "@AGENTS.md\n").unwrap();
    let claude = fake_claude(
        temp.path(),
        Some("oko:\n  Type: stdio\n  Command: /old/place/oko\n  Args: mcp --root /project"),
    );
    assert_ok(&setup_claude(&root, &temp.path().join("bin"), &claude));
    let log = fs::read_to_string(temp.path().join("claude.log")).unwrap();
    let removed = log.find("mcp|remove|--scope|local|oko|").unwrap();
    assert!(removed < log.find("mcp|add-json|").unwrap());
    assert_eq!(
        fs::read_to_string(root.join("CLAUDE.md")).unwrap(),
        "@AGENTS.md\n"
    );
    assert!(root.join("AGENTS.md").exists());

    let other = tempfile::tempdir().unwrap();
    let root = other.path().join("project");
    fs::create_dir(&root).unwrap();
    let claude = fake_claude(
        other.path(),
        Some("oko:\n  Type: stdio\n  Command: npx\n  Args: someone-elses-server"),
    );
    let output = setup_claude(&root, &other.path().join("bin"), &claude);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("claude mcp remove oko"));
    assert!(
        !fs::read_to_string(other.path().join("claude.log"))
            .unwrap()
            .contains("mcp|add-json|")
    );
    assert!(!root.join("CLAUDE.md").exists());
}
#[cfg(unix)]
#[test]
fn a_missing_claude_command_or_unknown_client_changes_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    let output = setup_claude(&root, &temp.path().join("bin"), &temp.path().join("absent"));
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("OKO_CLAUDE"));
    let output = setup(
        executable(),
        &root,
        &temp.path().join("bin"),
        &["--no-jev", "--client", "windsurf"],
    );
    assert!(!output.status.success());
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
}
#[cfg(unix)]
#[test]
fn all_clients_share_one_agents_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    let claude = fake_claude(temp.path(), None);
    let output = Command::new(executable())
        .args(["setup", "--no-jev", "--client", "all", "--root"])
        .arg(&root)
        .arg("--install-dir")
        .arg(temp.path().join("bin"))
        .env("OKO_CLAUDE", &claude)
        .output()
        .unwrap();
    assert_ok(&output);
    for file in [
        ".codex/config.toml",
        "opencode.json",
        ".pi/mcp.json",
        ".pi/extensions/oko-prefetch.js",
        ".cursor/mcp.json",
        ".cursor/hooks.json",
        ".cursor/cli.json",
        "AGENTS.md",
        "CLAUDE.md",
    ] {
        assert!(root.join(file).is_file(), "{file}");
    }
    let ignore = fs::read_to_string(root.join(".gitignore")).unwrap();
    for entry in [
        "/.codex/config.toml",
        "/opencode.json",
        "/.cursor/mcp.json",
        "/.cursor/hooks.json",
        "/.env",
    ] {
        assert!(ignore.lines().any(|line| line == entry), "{entry}");
    }
}
#[cfg(unix)]
#[test]
fn a_claude_md_linked_to_agents_md_gets_one_section_and_stays_a_link() {
    // Next.js and Discourse link CLAUDE.md to their agents file.
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("AGENTS.md"), "# Project notes\n").unwrap();
    std::os::unix::fs::symlink("AGENTS.md", root.join("CLAUDE.md")).unwrap();
    let claude = fake_claude(temp.path(), None);
    let output = Command::new(executable())
        .args(["setup", "--no-jev", "--client", "claude,codex", "--root"])
        .arg(&root)
        .arg("--install-dir")
        .arg(temp.path().join("bin"))
        .env("OKO_CLAUDE", &claude)
        .output()
        .unwrap();
    assert_ok(&output);
    assert!(
        fs::symlink_metadata(root.join("CLAUDE.md"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let agents = fs::read_to_string(root.join("AGENTS.md")).unwrap();
    assert!(agents.starts_with("# Project notes\n"));
    assert_eq!(agents.matches("<!-- oko:search:start -->").count(), 1);
    // Setup is repeatable through the link, too.
    assert_ok(&setup_claude(&root, &temp.path().join("bin"), &claude));
    let again = fs::read_to_string(root.join("AGENTS.md")).unwrap();
    assert_eq!(again.matches("<!-- oko:search:start -->").count(), 1);
}
#[cfg(unix)]
#[test]
fn a_claude_md_linked_outside_the_project_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    let outside = temp.path().join("elsewhere.md");
    fs::write(&outside, "someone else's notes\n").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("CLAUDE.md")).unwrap();
    let claude = fake_claude(temp.path(), None);
    let output = setup_claude(&root, &temp.path().join("bin"), &claude);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("inside the project"));
    assert_eq!(
        fs::read_to_string(&outside).unwrap(),
        "someone else's notes\n"
    );
    // Dangling links are refused the same way.
    fs::remove_file(root.join("CLAUDE.md")).unwrap();
    std::os::unix::fs::symlink("missing.md", root.join("CLAUDE.md")).unwrap();
    assert!(
        !setup_claude(&root, &temp.path().join("bin"), &claude)
            .status
            .success()
    );
}

#[cfg(unix)]
#[test]
fn claude_setup_installs_hooks_and_permission_and_keeps_the_rest() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    // A space in the install path must survive shell quoting.
    let install = temp.path().join("my bin");
    fs::create_dir_all(root.join(".claude")).unwrap();
    let theirs = serde_json::json!({
        "model": "sonnet",
        "hooks": {
            "PreToolUse": [{"matcher": "Edit", "hooks": [{"type": "command", "command": "./lint.sh"}]}],
            "UserPromptSubmit": [{"hooks": [{"type": "command", "command": "./ticket.sh"}]}]
        },
        "permissions": {"allow": ["Bash(npm test)"]}
    });
    fs::write(
        root.join(".claude/settings.local.json"),
        serde_json::to_string_pretty(&theirs).unwrap(),
    )
    .unwrap();
    let claude = fake_claude(temp.path(), None);
    for _ in 0..2 {
        assert_ok(&setup_claude(&root, &install, &claude));
    }
    let settings: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(root.join(".claude/settings.local.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings["model"], "sonnet");
    assert_eq!(
        settings["permissions"]["allow"],
        serde_json::json!(["Bash(npm test)", "mcp__oko__search"])
    );
    let commands = |event: &str| -> Vec<String> {
        settings["hooks"][event]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|group| group["hooks"].as_array().unwrap().iter())
            .map(|handler| handler["command"].as_str().unwrap().to_owned())
            .collect()
    };
    // Repeated setup replaces its own handlers and keeps the user's.
    let pre = commands("PreToolUse");
    assert_eq!(pre.len(), 2, "{pre:?}");
    assert!(pre.contains(&"./lint.sh".to_owned()));
    for event in ["SessionStart", "SubagentStart"] {
        assert_eq!(commands(event).len(), 1, "{event}");
    }
    // The prompt hook calls the running server, beside the user's own.
    let prompt: Vec<&serde_json::Value> = settings["hooks"]["UserPromptSubmit"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|group| group["hooks"].as_array().unwrap().iter())
        .collect();
    assert_eq!(prompt.len(), 2, "{prompt:?}");
    assert_eq!(prompt[0]["command"], "./ticket.sh");
    assert_eq!(prompt[1]["type"], "mcp_tool");
    assert_eq!(prompt[1]["server"], "oko");
    assert_eq!(prompt[1]["tool"], "search");
    assert_eq!(
        prompt[1]["input"],
        serde_json::json!({"question": "${prompt}", "prefetch": "claude:${session_id}"})
    );
    let ignore = fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(
        ignore
            .lines()
            .any(|line| line == "/.claude/settings.local.json")
    );
    // The installed command runs through a shell and answers in the documented shape.
    let start = &commands("SubagentStart")[0];
    let output = Command::new("sh")
        .args(["-c", start])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        answer["hookSpecificOutput"]["hookEventName"],
        "SubagentStart"
    );
    let grep = commands("PreToolUse")
        .into_iter()
        .find(|command| command.contains("pre-tool-use"))
        .unwrap();
    let mut child = Command::new("sh")
        .args(["-c", &grep])
        .env("OKO_HOOK_STATE", temp.path().join("hook-state"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(
        &mut child.stdin.take().unwrap(),br#"{"session_id":"s","tool_name":"Bash","tool_input":{"command":"grep -rn dispatch_request ."}}"#,
    )
    .unwrap();
    let answer: serde_json::Value =
        serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap();
    assert!(
        answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("mcp__oko__search")
    );
}
#[test]
fn setup_lists_each_project_once_for_upgrade_and_can_be_quiet() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let install = temp.path().join("bin");
    fs::create_dir(&root).unwrap();
    assert_ok(&setup(executable(), &root, &install, &["--no-jev"]));
    let output = setup(
        executable(),
        &root,
        &install,
        &[
            "--no-jev",
            "--no-prefetch",
            "--client",
            "opencode",
            "--quiet",
        ],
    );
    assert_ok(&output);
    assert!(
        output.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let listed = || -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(install.join("projects.json")).unwrap()).unwrap()
    };
    let entry = |clients: &[&str], no_prefetch: bool| {
        serde_json::json!({
            "root": root.canonicalize().unwrap(),
            "clients": clients,
            "noJev": true,
            "noInstructions": false,
            "noHooks": false,
            "noPrefetch": no_prefetch,
        })
    };
    // Each tool keeps its own options.
    assert_eq!(
        listed(),
        serde_json::json!({"projects": [entry(&["codex"], false), entry(&["opencode"], true)]})
    );
    // Set up again with the same options, tools share one entry.
    assert_ok(&setup(
        executable(),
        &root,
        &install,
        &["--no-jev", "--no-prefetch", "--quiet"],
    ));
    assert_eq!(
        listed(),
        serde_json::json!({"projects": [entry(&["codex", "opencode"], true)]})
    );
}
#[test]
fn codex_prompt_hook_goes_with_no_prefetch_or_no_hooks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let install = temp.path().join("bin");
    fs::create_dir(&root).unwrap();
    let config = root.join(".codex/config.toml");
    for flag in ["--no-prefetch", "--no-hooks"] {
        assert_ok(&setup(executable(), &root, &install, &["--no-jev"]));
        let text = fs::read_to_string(&config).unwrap();
        assert!(text.contains("[[hooks.UserPromptSubmit]]"), "{text}");
        assert_ok(&setup(executable(), &root, &install, &["--no-jev", flag]));
        let text = fs::read_to_string(&config).unwrap();
        assert!(!text.contains("hooks"), "{flag}: {text}");
    }
}
#[cfg(unix)]
#[test]
fn claude_prefetch_can_be_turned_off_and_leaves_the_other_hooks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    let claude = fake_claude(temp.path(), None);
    let install = temp.path().join("bin");
    assert_ok(&setup_claude(&root, &install, &claude));
    let output = Command::new(executable())
        .args([
            "setup",
            "--no-jev",
            "--no-prefetch",
            "--client",
            "claude",
            "--root",
        ])
        .arg(&root)
        .arg("--install-dir")
        .arg(&install)
        .env("OKO_CLAUDE", &claude)
        .output()
        .unwrap();
    assert_ok(&output);
    let settings: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(root.join(".claude/settings.local.json")).unwrap(),
    )
    .unwrap();
    assert!(
        settings["hooks"].get("UserPromptSubmit").is_none(),
        "{settings}"
    );
    for event in ["SessionStart", "SubagentStart", "PreToolUse"] {
        assert_eq!(
            settings["hooks"][event].as_array().unwrap().len(),
            1,
            "{event}"
        );
    }
}
#[cfg(unix)]
#[test]
fn claude_hooks_can_be_skipped_and_a_malformed_settings_file_is_left_alone() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    let claude = fake_claude(temp.path(), None);
    let output = Command::new(executable())
        .args([
            "setup",
            "--no-jev",
            "--no-hooks",
            "--client",
            "claude",
            "--root",
        ])
        .arg(&root)
        .arg("--install-dir")
        .arg(temp.path().join("bin"))
        .env("OKO_CLAUDE", &claude)
        .output()
        .unwrap();
    assert_ok(&output);
    assert!(!root.join(".claude/settings.local.json").exists());

    fs::create_dir(root.join(".claude")).unwrap();
    fs::write(root.join(".claude/settings.local.json"), "{ not json").unwrap();
    let output = setup_claude(&root, &temp.path().join("bin"), &claude);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("settings.local.json"));
    assert_eq!(
        fs::read_to_string(root.join(".claude/settings.local.json")).unwrap(),
        "{ not json"
    );
}

#[test]
fn opencode_gets_a_prompt_hook_plugin_that_setup_can_remove() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let install = temp.path().join("bin");
    fs::create_dir(&root).unwrap();
    let plugin = root.join(".opencode/plugins/oko-prefetch.js");
    for _ in 0..2 {
        assert_ok(&setup(
            executable(),
            &root,
            &install,
            &["--no-jev", "--client", "opencode"],
        ));
    }
    let text = fs::read_to_string(&plugin).unwrap();
    assert!(text.starts_with("// Managed by oko setup"));
    assert!(
        text.contains("\"--no-jev\""),
        "the plugin's Oko runs like the MCP server"
    );
    assert!(!text.contains("__OKO_"), "every placeholder is filled");
    let ignore = fs::read_to_string(root.join(".gitignore")).unwrap();
    assert_eq!(
        ignore
            .lines()
            .filter(|line| *line == "/.opencode/plugins/oko-prefetch.js")
            .count(),
        1
    );
    // Turned off, or every hook skipped: setup's plugin goes.
    for flag in ["--no-prefetch", "--no-hooks"] {
        assert_ok(&setup(
            executable(),
            &root,
            &install,
            &["--no-jev", "--client", "opencode"],
        ));
        assert!(plugin.exists());
        assert_ok(&setup(
            executable(),
            &root,
            &install,
            &["--no-jev", flag, "--client", "opencode"],
        ));
        assert!(!plugin.exists(), "{flag}");
    }
    // A file of that name setup did not write is neither replaced nor removed.
    fs::write(&plugin, "export const Mine = async () => ({});\n").unwrap();
    let output = setup(
        executable(),
        &root,
        &install,
        &["--no-jev", "--client", "opencode"],
    );
    assert!(!output.status.success());
    assert_ok(&setup(
        executable(),
        &root,
        &install,
        &["--no-jev", "--no-prefetch", "--client", "opencode"],
    ));
    assert_eq!(
        fs::read_to_string(&plugin).unwrap(),
        "export const Mine = async () => ({});\n"
    );
}

/// The plugin, run the way OpenCode runs it: `chat.message` with the user's
/// parts. Needs Node or Bun; skipped without either.
#[test]
fn the_opencode_plugin_adds_oko_s_answer_to_a_code_prompt_only() {
    let Some(runtime) = ["node", "bun"].into_iter().find(|name| {
        Command::new(name)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    }) else {
        eprintln!("skipped: neither node nor bun is installed");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("uploads.rs"),
        "pub fn retry_upload(job: &Job) -> Result<(), Error> {\n    send(job)\n}\n",
    )
    .unwrap();
    assert_ok(&setup(
        executable(),
        &root,
        &temp.path().join("bin"),
        &["--no-jev", "--client", "opencode"],
    ));
    let plugin = root.join(".opencode/plugins/oko-prefetch.js");
    // A first answer indexes the project; beside the other tests that can
    // outlast the plugin's patience, which is not what this test is about.
    let text = fs::read_to_string(&plugin).unwrap();
    assert!(text.contains("const PATIENCE_MS = 5000;"));
    fs::write(
        &plugin,
        text.replace("const PATIENCE_MS = 5000;", "const PATIENCE_MS = 60000;"),
    )
    .unwrap();
    let script = temp.path().join("run.mjs");
    fs::write(
        &script,
        format!(
            r#"const plugin = (await import({plugin:?})).default;
const hooks = await plugin.server({{}});
const results = [];
const prompts = ["Explain how retry_upload gives up", "commit this and push"];
for (const text of prompts) {{
  const output = {{ message: {{ id: "msg_1" }}, parts: [{{ type: "text", text }}] }};
  await hooks["chat.message"]({{ sessionID: "ses_1" }}, output);
  results.push(output.parts.slice(1));
}}
// OpenCode 2: the prompt hook's metadata comes back on each request's messages.
const v2 = {{}};
await plugin.setup({{ session: {{ hook: async (name, run) => {{ v2[name] = run; }} }} }});
const messages = [];
for (const text of prompts) {{
  const event = {{ sessionID: "ses_2", prompt: {{ text }}, metadata: {{ kept: 1 }} }};
  await v2.prompt(event);
  messages.push({{ role: "user", content: [{{ type: "text", text: event.prompt.text }}], metadata: event.metadata }});
}}
await v2.context({{ messages }});
results.push(messages, plugin.id);
console.log(JSON.stringify(results));
process.exit(0);
"#,
            plugin = plugin.to_str().unwrap()
        ),
    )
    .unwrap();
    let output = Command::new(runtime).arg(&script).output().unwrap();
    assert_ok(&output);
    let results: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let added = &results[0][0];
    assert!(added["id"].as_str().unwrap().starts_with("prt_"));
    assert_eq!(added["type"], "text");
    assert_eq!(added["synthetic"], true);
    assert_eq!(added["sessionID"], "ses_1");
    assert_eq!(added["messageID"], "msg_1");
    let text = added["text"].as_str().unwrap();
    assert!(text.starts_with("Oko answer for this prompt."), "{text}");
    assert!(text.contains("pub fn retry_upload"), "{text}");
    assert_eq!(results[1], serde_json::json!([]), "a chore gets nothing");
    let messages = &results[2];
    assert_eq!(results[3], "oko.prefetch");
    let content = messages[0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["text"], "Explain how retry_upload gives up");
    let text = content[1]["text"].as_str().unwrap();
    assert!(
        text.starts_with("\n\nOko answer for this prompt."),
        "{text}"
    );
    assert!(text.contains("pub fn retry_upload"), "{text}");
    assert_eq!(messages[0]["metadata"]["kept"], 1);
    assert_eq!(messages[1]["content"].as_array().unwrap().len(), 1);
}

#[test]
fn pi_setup_preserves_settings_and_tracks_upgrade_options() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project with spaces");
    let install = temp.path().join("bin");
    fs::create_dir_all(root.join(".pi")).unwrap();
    fs::write(
        root.join("AGENTS.override.md"),
        "Keep override instructions\n",
    )
    .unwrap();
    fs::write(root.join("AGENTS.md"), "Keep base instructions\n").unwrap();
    fs::write(
        root.join(".pi/mcp.json"),
        r#"{"mcpServers":{"other":{"command":"other"},"oko":{"command":"/old/oko","args":["mcp"],"timeout":42,"env":{"CUSTOM":"keep"},"toolExposure":{"search":"hidden"}}}}"#,
    )
    .unwrap();
    let args = ["--no-jev", "--client", "pi"];
    assert_ok(&setup(executable(), &root, &install, &args));
    let config_path = root.join(".pi/mcp.json");
    let first = fs::read_to_string(&config_path).unwrap();
    let config: serde_json::Value = serde_json::from_str(&first).unwrap();
    assert_eq!(config["mcpServers"]["other"]["command"], "other");
    let oko = &config["mcpServers"]["oko"];
    assert_eq!(oko["exposure"], "direct");
    assert_eq!(oko["timeout"], 42);
    assert_eq!(oko["env"]["CUSTOM"], "keep");
    assert!(oko["toolExposure"].get("search").is_none());
    assert_eq!(oko["args"][3], "--no-jev");
    assert_eq!(
        oko["args"][2],
        root.canonicalize().unwrap().to_str().unwrap()
    );
    assert!(oko["env"]["OKO_RIPGREP"].as_str().unwrap().ends_with("rg"));
    assert!(!first.contains("TYPESAFE_API_KEY"));
    assert!(
        fs::read_to_string(root.join("AGENTS.override.md"))
            .unwrap()
            .contains("oko:search:start")
    );
    assert_eq!(
        fs::read_to_string(root.join("AGENTS.md")).unwrap(),
        "Keep base instructions\n"
    );
    assert!(!root.join("opencode.json").exists());
    let plugin = root.join(".pi/extensions/oko-prefetch.js");
    assert!(plugin.exists());
    assert_ok(&setup(executable(), &root, &install, &args));
    assert_eq!(fs::read_to_string(&config_path).unwrap(), first);
    let projects: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(install.join("projects.json")).unwrap()).unwrap();
    assert_eq!(
        projects["projects"][0]["clients"],
        serde_json::json!(["pi"])
    );
    for flag in ["--no-hooks", "--no-prefetch"] {
        assert_ok(&setup(executable(), &root, &install, &args));
        assert_ok(&setup(
            executable(),
            &root,
            &install,
            &["--no-jev", "--client", "pi", flag],
        ));
        assert!(!plugin.exists());
        assert!(config_path.exists());
    }
    fs::write(&plugin, "// User extension\n").unwrap();
    assert!(!setup(executable(), &root, &install, &args).status.success());
    assert_eq!(fs::read_to_string(&config_path).unwrap(), first);
    assert_ok(&setup(
        executable(),
        &root,
        &install,
        &["--no-jev", "--client", "pi", "--no-hooks"],
    ));
    assert_eq!(fs::read_to_string(plugin).unwrap(), "// User extension\n");
}

#[test]
fn pi_setup_rejects_invalid_and_conflicting_config_before_project_edits() {
    for original in [
        "{broken",
        "[]",
        r#"{"mcpServers":[]}"#,
        r#"{"mcpServers":{"oko":{"command":"custom"}}}"#,
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        fs::create_dir_all(root.join(".pi")).unwrap();
        let path = root.join(".pi/mcp.json");
        fs::write(&path, original).unwrap();
        let result = setup(
            executable(),
            &root,
            &temp.path().join("bin"),
            &["--no-jev", "--client", "pi"],
        );
        assert!(!result.status.success());
        assert_eq!(fs::read_to_string(path).unwrap(), original);
        assert!(!root.join("AGENTS.md").exists());
        assert!(!root.join(".pi/extensions").exists());
    }
}

#[cfg(unix)]
#[test]
fn pi_setup_rejects_symlinked_directories() {
    for relative in [".pi", ".pi/extensions"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let link = root.join(relative);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let result = setup(
            executable(),
            &root,
            &temp.path().join("bin"),
            &["--no-jev", "--client", "pi"],
        );
        assert!(!result.status.success());
        assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
    }
}

#[test]
fn pi_prefetch_injects_context_and_resets_on_session_navigation() {
    let Some(runtime) = ["node", "bun"].into_iter().find(|name| {
        Command::new(name)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    }) else {
        eprintln!("skipped: neither node nor bun is installed");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("uploads.rs"),
        "pub fn retry_upload(job: &Job) -> Result<(), Error> {\n    send(job)\n}\n",
    )
    .unwrap();
    assert_ok(&setup(
        executable(),
        &root,
        &temp.path().join("bin"),
        &["--no-jev", "--client", "pi"],
    ));
    let plugin = root.join(".pi/extensions/oko-prefetch.js");
    let text = fs::read_to_string(&plugin).unwrap();
    assert!(text.contains("const PATIENCE_MS = 5000;"));
    fs::write(
        &plugin,
        text.replace("const PATIENCE_MS = 5000;", "const PATIENCE_MS = 60000;"),
    )
    .unwrap();
    let script = temp.path().join("run.mjs");
    fs::write(&script, format!(r#"
import assert from 'node:assert/strict';
const {{ default: extension }} = await import({plugin:?});
const hooks = new Map();
extension({{ on: (event, callback) => hooks.set(event, callback) }});
const controller = new AbortController();
const ctx = {{ sessionManager: {{ getSessionId: () => 'session-1' }}, signal: controller.signal }};
const prompt = {{ prompt: 'Explain how retry_upload gives up' }};
try {{
  const answer = await hooks.get('before_agent_start')(prompt, ctx);
  assert.equal(answer.message.customType, 'oko-prefetch');
  assert.equal(answer.message.display, false);
  assert.match(answer.message.content, /pub fn retry_upload/);
  assert.equal(await hooks.get('before_agent_start')({{prompt: 'commit this and push'}}, ctx), undefined);
  hooks.get('session_tree')();
  const again = await hooks.get('before_agent_start')(prompt, ctx);
  assert.match(again.message.content, /pub fn retry_upload/);
  controller.abort();
  assert.equal(await hooks.get('before_agent_start')(prompt, ctx), undefined);
}} finally {{
  hooks.get('session_shutdown')();
  hooks.get('session_shutdown')();
}}
"#, plugin = plugin.to_str().unwrap())).unwrap();
    // Natural process exit verifies that shutdown leaves no child or timer alive.
    assert_ok(&Command::new(runtime).arg(script).output().unwrap());
}

#[test]
fn pi_prefetch_fails_open_on_timeout_bad_replies_and_missing_server() {
    let Some(runtime) = ["node", "bun"].into_iter().find(|name| {
        Command::new(name)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    }) else {
        eprintln!("skipped: neither node nor bun is installed");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("template.js"),
        include_str!("../src/pi_prefetch.js"),
    )
    .unwrap();
    fs::write(temp.path().join("server.mjs"), r#"
import readline from 'node:readline';
const mode = process.argv[2];
readline.createInterface({ input: process.stdin }).on('line', line => {
  const request = JSON.parse(line);
  if (mode === 'hang') return;
  if (mode === 'init-error') { console.log(JSON.stringify({ jsonrpc: '2.0', id: request.id, error: { code: -32603, message: 'failed' } })); return; }
  if (mode === 'malformed') { console.log('invalid json'); return; }
  if (mode === 'exit') { process.exit(1); }
  if (request.method === 'initialize') {
    console.log(JSON.stringify({ jsonrpc: '2.0', id: request.id, result: {} }));
  } else if (request.method === 'tools/call') {
    console.log(JSON.stringify({ jsonrpc: '2.0', id: request.id, result: { content: [{ type: 'text', text: 'invalid json' }] } }));
  }
});
"#).unwrap();
    fs::write(temp.path().join("run.mjs"), r#"
import assert from 'node:assert/strict';
import { readFile, writeFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
const template = await readFile(new URL('./template.js', import.meta.url), 'utf8');
const fixture = fileURLToPath(new URL('./server.mjs', import.meta.url));
for (const mode of ['hang', 'malformed', 'init-error', 'exit', 'bad-content', 'missing', 'cancel']) {
  const path = new URL(`./${mode}.mjs`, import.meta.url);
  const command = mode === 'missing' ? ['/nonexistent/oko'] : [process.execPath, fixture, mode === 'cancel' ? 'hang' : mode];
  await writeFile(path, template.replace('__OKO_COMMAND__', JSON.stringify(command)).replace('__OKO_ENV__', '{}').replace('const PATIENCE_MS = 5000;', 'const PATIENCE_MS = 500;'));
  const { default: extension } = await import(path);
  const hooks = new Map();
  extension({ on: (event, callback) => hooks.set(event, callback) });
  const controller = new AbortController();
  const pending = hooks.get('before_agent_start')({ prompt: 'Explain how retry_upload works' }, { signal: controller.signal, sessionManager: { getSessionId: () => 'test' } });
  if (mode === 'cancel') controller.abort();
  assert.equal(await pending, undefined, mode);
  hooks.get('session_shutdown')();
}
// No process.exit(): children, listeners, and timers must release naturally.
"#).unwrap();
    assert_ok(
        &Command::new(runtime)
            .arg(temp.path().join("run.mjs"))
            .output()
            .unwrap(),
    );
}

/// Runs a hook command as Cursor does: through the shell, the event on stdin.
fn run_cursor_hook(command: &str, root: &Path, event: serde_json::Value) -> serde_json::Value {
    use std::io::Write;
    let mut child = Command::new("sh")
        .args(["-c", command])
        .current_dir(root)
        .env_remove("TYPESAFE_API_KEY")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(event.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn cursor_setup_connects_hooks_and_permits_oko_beside_the_users_own() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project with spaces");
    let install = temp.path().join("bin");
    fs::create_dir_all(root.join(".cursor")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/shipping.rs"),
        "/// Picks the depot for a parcel.\npub fn dispatch_parcel_to_depot(postcode: &str) -> &'static str {\n    if postcode.starts_with(\"ZX\") { \"north\" } else { \"south\" }\n}\n",
    )
    .unwrap();
    fs::write(
        root.join(".cursor/mcp.json"),
        r#"{"mcpServers":{"other":{"command":"other"}}}"#,
    )
    .unwrap();
    fs::write(
        root.join(".cursor/hooks.json"),
        r#"{"version":1,"hooks":{"beforeSubmitPrompt":[{"command":"./mine.sh"}],"stop":[{"command":"./done.sh"}]}}"#,
    )
    .unwrap();
    let args = ["--no-jev", "--client", "cursor"];
    assert_ok(&setup(executable(), &root, &install, &args));
    let read = |file: &str| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(root.join(file)).unwrap()).unwrap()
    };
    let config = read(".cursor/mcp.json");
    assert_eq!(config["mcpServers"]["other"]["command"], "other");
    let oko = &config["mcpServers"]["oko"];
    assert!(oko["command"].as_str().unwrap().ends_with("oko"));
    assert_eq!(
        oko["args"],
        serde_json::json!(["mcp", "--root", root.canonicalize().unwrap(), "--no-jev"])
    );
    assert!(oko["env"]["OKO_RIPGREP"].as_str().unwrap().ends_with("rg"));
    let hooks = read(".cursor/hooks.json");
    assert_eq!(hooks["hooks"]["stop"][0]["command"], "./done.sh");
    let prompt = hooks["hooks"]["beforeSubmitPrompt"].as_array().unwrap();
    assert_eq!(prompt.len(), 2, "{hooks}");
    assert_eq!(prompt[0]["command"], "./mine.sh");
    let command = prompt[1]["command"].as_str().unwrap();
    assert!(
        command.contains(" hook cursor-prompt --root '"),
        "{command}"
    );
    assert!(command.ends_with(" --no-jev"), "{command}");
    assert_eq!(prompt[1]["timeout"], 15);
    assert_eq!(
        read(".cursor/cli.json")["permissions"]["allow"],
        serde_json::json!(["Mcp(oko:search)"])
    );
    assert!(
        fs::read_to_string(root.join("AGENTS.md"))
            .unwrap()
            .contains("oko:search:start")
    );
    let rule = root.join(".cursor/rules/oko.mdc");
    let text = fs::read_to_string(&rule).unwrap();
    assert!(
        text.starts_with("---\ndescription: Oko code search\nalwaysApply: true\n---\n"),
        "{text}"
    );
    assert!(text.contains("use your own grep and file reads"));
    let ignore = fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(!ignore.contains("oko.mdc"), "the rule is shareable");

    // The installed hook answers a code question and lets a chore through.
    let answered = run_cursor_hook(
        command,
        &root,
        serde_json::json!({"hook_event_name": "beforeSubmitPrompt", "prompt": "Where is dispatch_parcel_to_depot defined?", "conversation_id": "c1"}),
    );
    assert_eq!(answered["continue"], true);
    let context = answered["additional_context"].as_str().unwrap();
    assert!(
        context.starts_with("Oko answer for this prompt."),
        "{context}"
    );
    assert!(
        context.contains("pub fn dispatch_parcel_to_depot"),
        "{context}"
    );
    let chore = run_cursor_hook(command, &root, serde_json::json!({"prompt": "thanks!"}));
    assert_eq!(chore, serde_json::json!({"continue": true}));

    // Repeatable, and listed for upgrade.
    let files = [".cursor/mcp.json", ".cursor/hooks.json", ".cursor/cli.json"]
        .map(|file| fs::read_to_string(root.join(file)).unwrap());
    assert_ok(&setup(executable(), &root, &install, &args));
    for (file, before) in [".cursor/mcp.json", ".cursor/hooks.json", ".cursor/cli.json"]
        .iter()
        .zip(&files)
    {
        assert_eq!(
            &fs::read_to_string(root.join(file)).unwrap(),
            before,
            "{file}"
        );
    }
    let projects: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(install.join("projects.json")).unwrap()).unwrap();
    assert_eq!(
        projects["projects"][0]["clients"],
        serde_json::json!(["cursor"])
    );

    // Turned off: setup's hook goes, the user's stay.
    assert_ok(&setup(
        executable(),
        &root,
        &install,
        &["--no-jev", "--client", "cursor", "--no-prefetch"],
    ));
    let hooks = read(".cursor/hooks.json");
    assert_eq!(
        hooks["hooks"]["beforeSubmitPrompt"],
        serde_json::json!([{"command": "./mine.sh"}])
    );
    assert_eq!(hooks["hooks"]["stop"][0]["command"], "./done.sh");
    assert!(!rule.exists(), "setup's rule goes with the hook");

    // A rule of the user's own by that name is never overwritten.
    fs::write(&rule, "my rule\n").unwrap();
    assert!(!setup(executable(), &root, &install, &args).status.success());
    assert_eq!(fs::read_to_string(&rule).unwrap(), "my rule\n");
}

#[test]
fn antigravity_setup_connects_and_answers_the_first_call_of_each_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("my project");
    let install = temp.path().join("bin");
    fs::create_dir_all(root.join(".agents")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/shipping.rs"),
        "/// Picks the depot for a parcel.\npub fn dispatch_parcel_to_depot(postcode: &str) -> &'static str {\n    if postcode.starts_with(\"ZX\") { \"north\" } else { \"south\" }\n}\n",
    )
    .unwrap();
    fs::write(
        root.join(".agents/hooks.json"),
        r#"{"mine":{"PreInvocation":[{"command":"./mine.sh"}]}}"#,
    )
    .unwrap();
    let args = ["--no-jev", "--client", "antigravity"];
    assert_ok(&setup(executable(), &root, &install, &args));
    let read = |file: &str| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(root.join(file)).unwrap()).unwrap()
    };
    let oko = &read(".agents/mcp_config.json")["mcpServers"]["oko"];
    assert_eq!(
        oko["args"],
        serde_json::json!(["mcp", "--root", root.canonicalize().unwrap(), "--no-jev"])
    );
    assert_eq!(oko["tools"]["search"]["eager"], true);
    let hooks = read(".agents/hooks.json");
    assert_eq!(hooks["mine"]["PreInvocation"][0]["command"], "./mine.sh");
    let command = hooks["oko"]["PreInvocation"][0]["command"]
        .as_str()
        .unwrap();
    assert!(
        fs::read_to_string(root.join("AGENTS.md"))
            .unwrap()
            .contains("oko:search:start")
    );
    let ignore = fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(ignore.contains("/.agents/mcp_config.json"));
    assert!(!ignore.contains("/.agents/hooks.json"), "it was the user's");

    let event = |call: u64, chat: &str, prompt: &str| {
        serde_json::json!({
            "hookEventName": "PreInvocation", "invocationNum": call, "lastUserInput": prompt,
            "conversationId": chat, "rootConversationId": "c1",
        })
    };
    let question = "Where is dispatch_parcel_to_depot defined?";
    let answered = run_cursor_hook(command, &root, event(0, "c1", question));
    let context = answered["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();
    assert!(
        context.starts_with("Oko answer for this prompt."),
        "{context}"
    );
    assert!(
        context.contains("pub fn dispatch_parcel_to_depot"),
        "{context}"
    );
    for quiet in [
        event(1, "c1", question),
        event(0, "a subagent", question),
        event(0, "c1", "thanks!"),
        serde_json::json!({}),
    ] {
        assert_eq!(
            run_cursor_hook(command, &root, quiet),
            serde_json::json!({})
        );
    }

    // Repeatable; turned off, only setup's own hook goes.
    let files = [".agents/mcp_config.json", ".agents/hooks.json"];
    let before = files.map(|file| fs::read_to_string(root.join(file)).unwrap());
    assert_ok(&setup(executable(), &root, &install, &args));
    assert_eq!(
        files.map(|file| fs::read_to_string(root.join(file)).unwrap()),
        before
    );
    assert_ok(&setup(
        executable(),
        &root,
        &install,
        &["--no-jev", "--client", "antigravity", "--no-prefetch"],
    ));
    assert_eq!(
        read(".agents/hooks.json"),
        serde_json::json!({"mine": {"PreInvocation": [{"command": "./mine.sh"}]}})
    );
}

#[test]
fn antigravity_setup_leaves_invalid_or_foreign_config_alone() {
    for (file, original) in [
        (".agents/mcp_config.json", "{broken"),
        (
            ".agents/mcp_config.json",
            r#"{"mcpServers":{"oko":{"command":"custom"}}}"#,
        ),
        (".agents/hooks.json", "[]"),
        (
            ".agents/hooks.json",
            r#"{"oko":{"PreInvocation":[{"command":"./mine.sh"}]}}"#,
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        fs::create_dir_all(root.join(".agents")).unwrap();
        fs::write(root.join(file), original).unwrap();
        let result = setup(
            executable(),
            &root,
            &temp.path().join("bin"),
            &["--no-jev", "--client", "antigravity"],
        );
        assert!(!result.status.success(), "{file}: {original}");
        assert_eq!(fs::read_to_string(root.join(file)).unwrap(), original);
        assert!(!root.join("AGENTS.md").exists());
    }
}

#[test]
fn cursor_setup_leaves_invalid_or_foreign_config_alone() {
    for (file, original) in [
        (".cursor/mcp.json", "{broken"),
        (
            ".cursor/mcp.json",
            r#"{"mcpServers":{"oko":{"command":"custom"}}}"#,
        ),
        (
            ".cursor/hooks.json",
            r#"{"version":1,"hooks":{"beforeSubmitPrompt":{}}}"#,
        ),
        (".cursor/cli.json", r#"{"permissions":{"allow":"all"}}"#),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        fs::create_dir_all(root.join(".cursor")).unwrap();
        fs::write(root.join(file), original).unwrap();
        let result = setup(
            executable(),
            &root,
            &temp.path().join("bin"),
            &["--no-jev", "--client", "cursor"],
        );
        assert!(!result.status.success(), "{file}: {original}");
        assert_eq!(fs::read_to_string(root.join(file)).unwrap(), original);
        assert!(!root.join("AGENTS.md").exists());
    }
}
