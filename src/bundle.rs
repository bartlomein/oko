//! Which ranker the Claude Desktop bundle uses.
//!
//! The bundle's settings form has two optional fields: a ranker's name and its
//! key. Left empty, Oko ranks as it does everywhere else: with the ranker
//! `oko ranker` saved, or with Lupa, and in keyword order while Lupa is not
//! installed. Before 1.0.2 the form asked for a TypeSafe key instead; one that
//! is still saved keeps ranking with Jev until the form names a ranker.
use anyhow::{Error, anyhow};
use std::{
    env,
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// The form's fields, as the manifest passes them.
const RANKER_FIELD: &str = "OKO_BUNDLE_RANKER";
const KEY_FIELD: &str = "OKO_BUNDLE_KEY";
/// The key an older form saved.
const OLD_KEY: &str = "TYPESAFE_API_KEY";
/// Stands in for a ranker when a key came without one, so searches say so:
/// guessing could send a key to the wrong company.
const UNNAMED: &str = "(empty)";

/// What a form field holds. A field left empty arrives as an empty value or as
/// the manifest's own `${user_config...}` placeholder.
fn filled(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && !value.starts_with("${"))
}

/// The settings the form stands for: a ranker, and its key under the name
/// that ranker reads. Empty when the form asks for nothing.
fn settings(field: impl Fn(&str) -> Option<String>) -> Vec<(&'static str, String)> {
    let ranker = filled(field(RANKER_FIELD)).map(|name| name.to_ascii_lowercase());
    let key = filled(field(KEY_FIELD));
    let ranker = match (ranker, &key) {
        (Some(name), _) => name,
        (None, Some(_)) => UNNAMED.into(),
        (None, None) if filled(field(OLD_KEY)).is_some() => "jev".into(),
        (None, None) => return Vec::new(),
    };
    let mut settings = Vec::new();
    if let Some(key) = key {
        match ranker.as_str() {
            "jev" => settings.push((OLD_KEY, key)),
            "openai" => settings.push(("OPENAI_API_KEY", key)),
            "gemini" => settings.push(("GEMINI_API_KEY", key)),
            // Cloudflare needs two values, given as ACCOUNT_ID:TOKEN.
            "clef" | "clef-2" | "clef-flash" => {
                if let Some((account, token)) = key.split_once(':') {
                    settings.push(("CLOUDFLARE_ACCOUNT_ID", account.trim().into()));
                    settings.push(("CLOUDFLARE_API_TOKEN", token.trim().into()));
                }
            }
            _ => {}
        }
    }
    settings.push(("OKO_RERANKER", ranker));
    settings
}

/// A ranker that cannot be used, said in the form's terms inside the bundle.
pub fn explain(error: Error) -> Error {
    if !oko::lupa::in_bundle() {
        return error;
    }
    anyhow!(
        "Oko cannot use the ranker chosen in its extension settings: {error:#} Tell the user to open Oko's settings in Claude Desktop (Settings, Extensions, Oko, Configure). Leave Ranker and API key empty for Lupa, which is free, or type jev, openai, gemini or clef as Ranker with its key as API key (for clef: ACCOUNT_ID:TOKEN)."
    )
}

/// An empty folder that stands in for the project until the user picks one.
static NO_PROJECT: OnceLock<tempfile::TempDir> = OnceLock::new();

/// The folders to serve, from those the form lists. Claude Desktop leaves an
/// extension off while a required field is empty, so the form's folders are
/// optional and Oko starts without any. An empty path must never be searched:
/// it would name the directory Oko was started in, which for a desktop app is
/// the whole disk. An empty stand-in is served instead.
pub fn projects(given: Vec<String>) -> std::io::Result<Vec<String>> {
    let picked: Vec<String> = given
        .into_iter()
        .filter(|folder| filled(Some(folder.clone())).is_some())
        .collect();
    if !picked.is_empty() {
        return Ok(picked);
    }
    let folder = tempfile::tempdir()?;
    let path = folder.path().display().to_string();
    let _ = NO_PROJECT.set(folder);
    Ok(vec![path])
}

/// What Oko tells the agent, at connection and on every search, while no
/// project folder is picked.
pub fn missing_project() -> Option<&'static str> {
    NO_PROJECT.get().map(|_| "Oko is on but not set up: no project folder is picked, so it cannot search. Tell the user this first: in Claude Desktop, open Settings, Extensions, Oko, Configure, pick the project folder and save.")
}

/// The folder the server searches, where a project `.env` may hold a key.
fn root(args: &[String], cwd: &Path) -> PathBuf {
    args.iter()
        .position(|arg| arg == "--root")
        .and_then(|at| args.get(at + 1))
        .map_or_else(|| cwd.to_path_buf(), |root| cwd.join(root))
}

/// Settles this process's ranker from the bundle's form. Does nothing outside
/// the bundle.
///
/// # Safety
/// Changes this process's environment: call it before any thread starts.
pub unsafe fn choose_ranker(args: &[String], cwd: &Path) {
    if !oko::lupa::in_bundle() {
        return;
    }
    let settings = settings(|name| env::var(name).ok());
    unsafe { env::remove_var(KEY_FIELD) };
    // An empty value would hide a key saved with `oko auth login`, and a
    // placeholder would pass for one.
    if filled(env::var(OLD_KEY).ok()).is_none() {
        unsafe { env::remove_var(OLD_KEY) };
    }
    if !settings.is_empty() {
        for (name, value) in settings {
            unsafe { env::set_var(name, value) };
        }
        return;
    }
    // A hosted ranker saved for the terminal is no use here without its key:
    // Claude Desktop does not read the shell's environment.
    let usable = match oko::ranking::Backend::from_env() {
        Ok(backend) => {
            !backend.needs_typesafe_key()
                || matches!(crate::auth::api_key(&root(args, cwd)), Ok(Some(_)))
        }
        Err(_) => false,
    };
    if !usable {
        unsafe { env::set_var("OKO_RERANKER", "lupa") };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(ranker: &str, key: &str, old_key: &str) -> Vec<(&'static str, String)> {
        settings(|name| {
            Some(
                match name {
                    RANKER_FIELD => ranker,
                    KEY_FIELD => key,
                    _ => old_key,
                }
                .to_owned(),
            )
        })
    }

    #[test]
    fn an_empty_form_asks_for_nothing_however_it_arrives() {
        assert_eq!(settings(|_| None), []);
        for empty in ["", "  ", "${user_config.api_key}"] {
            assert_eq!(form(empty, empty, empty), [], "{empty:?}");
        }
    }

    #[test]
    fn the_key_goes_only_to_the_ranker_named_beside_it() {
        for (ranker, variable) in [
            ("jev", "TYPESAFE_API_KEY"),
            (" OpenAI ", "OPENAI_API_KEY"),
            ("gemini", "GEMINI_API_KEY"),
        ] {
            let name = ranker.trim().to_lowercase();
            assert_eq!(
                form(ranker, "k", ""),
                [(variable, "k".into()), ("OKO_RERANKER", name)]
            );
        }
        assert_eq!(
            form("clef", "account:token", ""),
            [
                ("CLOUDFLARE_ACCOUNT_ID", "account".into()),
                ("CLOUDFLARE_API_TOKEN", "token".into()),
                ("OKO_RERANKER", "clef".into())
            ]
        );
        assert_eq!(form("", "k", ""), [("OKO_RERANKER", UNNAMED.into())]);
        assert_eq!(form("lupa", "k", "old"), [("OKO_RERANKER", "lupa".into())]);
    }

    #[test]
    fn a_key_saved_by_the_older_form_keeps_jev() {
        assert_eq!(form("", "", "old"), [("OKO_RERANKER", "jev".into())]);
    }

    #[test]
    fn the_project_folder_comes_from_the_arguments() {
        let args = ["mcp", "--root", "/work/app"].map(String::from);
        assert_eq!(root(&args, Path::new("/")), Path::new("/work/app"));
        assert_eq!(root(&args[..1], Path::new("/here")), Path::new("/here"));
    }
}
