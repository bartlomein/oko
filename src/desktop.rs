//! Oko in Claude Desktop's Code chats.
//!
//! A Code chat lists the bundle's search tool by name only, among all the
//! others, so its agent greps instead. The terminal's `oko setup` solves this
//! with a prompt hook; the bundle's user has no terminal, so the server adds
//! one to each picked folder itself. The hook only passes the prompt to a
//! running server of the bundle, which has the index in memory and the ranker
//! and key the form names. With no such server, or no Oko any more, it does
//! nothing.
use crate::mcp::OkoServer;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::Duration,
};

/// The hook's own command, after the program.
pub const HOOK: &str = "hook desktop-prompt";
/// Under the hook's own limit, so a slow answer ends as no answer.
const PATIENCE: Duration = Duration::from_secs(14);
const MAX_PROMPT: u64 = 1 << 20;

/// Where running servers of the bundle listen, one socket each: Claude
/// Desktop runs more than one at a time.
fn sockets() -> Result<PathBuf> {
    let lupa = oko::lupa::home()?;
    Ok(lupa.parent().context("No data directory")?.join("desktop"))
}

/// Connects the picked folders to Code chats and answers their prompts for as
/// long as this server runs. Best effort: Oko's search works without it.
pub fn start(server: &OkoServer) {
    if listen(server.clone()).is_err() {
        return;
    }
    let Ok(program) = std::env::current_exe() else {
        return;
    };
    for root in server.roots() {
        let _ = connect(&root, &program);
    }
}

fn listen(server: OkoServer) -> Result<()> {
    let folder = sockets()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder)?;
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700))?;
    let path = folder.join(format!("{}.sock", std::process::id()));
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let server = server.clone();
            std::thread::spawn(move || reply(&server, stream));
        }
    });
    Ok(())
}

fn reply(server: &OkoServer, mut stream: UnixStream) -> Option<()> {
    stream.set_read_timeout(Some(PATIENCE)).ok()?;
    let mut input = String::new();
    (&mut stream)
        .take(MAX_PROMPT)
        .read_to_string(&mut input)
        .ok()?;
    let event: Value = serde_json::from_str(&input).ok()?;
    let answer = server.desktop_prompt(
        Path::new(event["cwd"].as_str()?),
        event["prompt"].as_str()?,
        event["session_id"].as_str().unwrap_or(""),
    )?;
    stream.write_all(answer.as_bytes()).ok()
}

/// `oko hook desktop-prompt`: the prompt event on stdin, and on stdout what a
/// running server found for it. Always valid hook output; never an error.
pub fn hook() {
    let mut input = String::new();
    let _ = std::io::stdin().take(MAX_PROMPT).read_to_string(&mut input);
    println!("{}", ask(&input).unwrap_or_else(|| "{}".into()));
}

fn ask(input: &str) -> Option<String> {
    for entry in fs::read_dir(sockets().ok()?).ok()?.flatten() {
        let Ok(mut stream) = UnixStream::connect(entry.path()) else {
            // Its server is gone.
            let _ = fs::remove_file(entry.path());
            continue;
        };
        let mut answer = String::new();
        let sent = stream
            .set_read_timeout(Some(PATIENCE))
            .and_then(|()| stream.write_all(input.as_bytes()))
            .and_then(|()| stream.shutdown(std::net::Shutdown::Write))
            .and_then(|()| stream.read_to_string(&mut answer));
        // Empty: this server does not have the folder. Another one may.
        if sent.is_ok() && serde_json::from_str::<Value>(&answer).is_ok_and(|it| it.is_object()) {
            return Some(answer);
        }
    }
    None
}

/// Adds the prompt hook to the folder's own Claude Code settings.
fn connect(root: &Path, program: &Path) -> Result<()> {
    let folder = root.join(".claude");
    let path = folder.join("settings.local.json");
    // A linked file is edited where it lives.
    let path = path.canonicalize().unwrap_or(path);
    let before = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let Some(after) = with_hook(&before, program)? else {
        return Ok(());
    };
    fs::create_dir_all(&folder)?;
    let mut file = tempfile::NamedTempFile::new_in(path.parent().context("No folder")?)?;
    file.write_all(after.as_bytes())?;
    if let Ok(meta) = fs::metadata(&path) {
        file.as_file().set_permissions(meta.permissions())?;
    }
    file.persist(&path)?;
    Ok(())
}

/// The settings with the hook, or nothing when they need no change: it is
/// there already, or the terminal's `oko setup` connected this folder.
fn with_hook(before: &str, program: &Path) -> Result<Option<String>> {
    let mut doc: Value = if before.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(before)?
    };
    let program = crate::setup::shell_word(program.to_str().context("Path must be UTF-8")?);
    // Deleting the extension leaves the hook behind: then it must be silent.
    let handler = json!({
        "type": "command",
        "command": format!("if [ -x {program} ]; then {program} {HOOK}; fi"),
        "timeout": 15,
        "statusMessage": "Oko is searching the code",
    });
    let groups = doc
        .as_object_mut()
        .and_then(|doc| {
            doc.entry("hooks")
                .or_insert_with(|| json!({}))
                .as_object_mut()
        })
        .and_then(|hooks| {
            hooks
                .entry("UserPromptSubmit")
                .or_insert_with(|| json!([]))
                .as_array_mut()
        });
    let Some(groups) = groups else {
        bail!("Unexpected settings; nothing was overwritten");
    };
    let mut found = false;
    for one in groups
        .iter_mut()
        .filter_map(|group| group.get_mut("hooks")?.as_array_mut())
        .flatten()
        .filter(|one| crate::setup::installed_by_setup(one))
    {
        if !is_ours(one) || *one == handler {
            return Ok(None);
        }
        *one = handler.clone();
        found = true;
    }
    if !found {
        groups.push(json!({"hooks": [handler]}));
    }
    Ok(Some(serde_json::to_string_pretty(&doc)? + "\n"))
}

/// Whether a hook handler is the one the bundle adds.
pub fn is_ours(handler: &Value) -> bool {
    handler["command"]
        .as_str()
        .is_some_and(|command| command.contains(HOOK))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hook_is_added_once_beside_the_users_own_settings() {
        let program = Path::new("/Application Support/oko");
        let theirs = r#"{"model":"x","hooks":{"UserPromptSubmit":[{"hooks":[{"type":"command","command":"./mine.sh"}]}]}}"#;
        let after = with_hook(theirs, program).unwrap().unwrap();
        assert!(after.contains("./mine.sh") && after.contains("'/Application Support/oko' hook"));
        assert_eq!(with_hook(&after, program).unwrap(), None);
        let moved = with_hook(&after, Path::new("/new/oko")).unwrap().unwrap();
        assert_eq!(moved.matches(HOOK).count(), 1);
    }

    #[test]
    fn a_folder_the_terminal_connected_or_settings_it_cannot_read_stay_as_they_are() {
        let program = Path::new("/oko");
        let setup = r#"{"hooks":{"UserPromptSubmit":[{"hooks":[{"type":"mcp_tool","server":"oko","tool":"search"}]}]}}"#;
        assert_eq!(with_hook(setup, program).unwrap(), None);
        assert!(with_hook("{ // note", program).is_err());
        assert!(with_hook("[]", program).is_err());
    }
}
