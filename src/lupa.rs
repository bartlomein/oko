//! Lupa on this machine: downloaded once, started when a search needs it.
//!
//! Lupa is a small ranking model that runs locally. `oko lupa install` puts
//! everything it needs in one folder shared by every project: a Python
//! environment, the model from Hugging Face and the server script that ships
//! inside this binary. A search that finds no server running starts it and
//! leaves it running for the next one.
//!
//! All of this applies only while Oko itself looks after Lupa: the reranker
//! is `lupa` and `OKO_RERANKER_URL` is unset. A URL of the user's own names a
//! server they run themselves, which Oko never installs, starts or stops.
use crate::ranking::Backend;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime},
};

/// Where the model lives on Hugging Face, and the exact upload Oko was
/// tested with. A later upload to the same page changes nothing here.
pub const REPO: &str = "bartlomein/lupa-68m";
pub const REVISION: &str = "5e0574bc1de314cdfcddb0d3394322b1498a0a89";
/// SHA-256 of `model.safetensors` at [`REVISION`].
pub const WEIGHTS_SHA256: &str = "760359b5036d68b9442b6cb8ecbb82f9a0a3df441cef9d1e3568f6146bc0ea9f";
/// The rising map from this model's raw scores onto the scale Oko's
/// thresholds and open gate were tuned on. It belongs to the model: a new
/// [`REVISION`] needs its own.
pub const SCORE_AFFINE: &str = "2.0192,14.8244";
/// The port in [`crate::ranking::LUPA_DEFAULT_URL`].
pub const PORT: u16 = 8732;

const SERVE_PY: &str = include_str!("lupa_server/serve.py");
const QUERY_PY: &str = include_str!("lupa_server/query.py");
const REQUIREMENTS: &str = include_str!("lupa_server/requirements.txt");
/// The files of the Hugging Face page the server reads; its README is not one.
const MODEL_FILES: &[&str] = &[
    "1_Pooling/config.json",
    "2_Dense/config.json",
    "2_Dense/model.safetensors",
    "3_LayerNorm/config.json",
    "3_LayerNorm/model.safetensors",
    "4_Dense/config.json",
    "4_Dense/model.safetensors",
    "config.json",
    "config_sentence_transformers.json",
    "lupa.json",
    "model.safetensors",
    "modules.json",
    "sentence_bert_config.json",
    "tokenizer.json",
    "tokenizer_config.json",
];
const DOWNLOAD_PY: &str = "import sys\n\
from huggingface_hub import snapshot_download\n\
snapshot_download(repo_id=sys.argv[1], revision=sys.argv[2], local_dir=sys.argv[3], allow_patterns=sys.argv[4:])\n";
/// A first start loads the model and, on a GPU, compiles for it.
const START_PATIENCE: Duration = Duration::from_secs(120);
/// How long the server stays up with no search before it stops itself.
const IDLE_MINUTES: f64 = 60.0;
/// Another process's start is trusted for this long before it is taken over.
const LOCK_PATIENCE: Duration = Duration::from_secs(120);
const USAGE: &str = "Usage: oko lupa install        Download Lupa (once per computer: about 1 GB on a Mac, 6 GB on Linux) and start it\n       oko lupa start          Start Lupa's server if it is not running\n       oko lupa stop           Stop the server Oko started\n       oko lupa status         Say whether Lupa is installed and running\n       oko lupa idle [MINUTES|never]\n                               Show or set how long Lupa stays on without a search (default 60)\n\nLupa is the local model that ranks Oko's search results. Oko starts it by itself when a search needs it, and it stops itself after an hour without a search.";

/// Whether Oko looks after Lupa itself under the settings read through
/// `lookup`: Lupa is the reranker and no server URL of the user's own is set.
pub fn manages(lookup: impl Fn(&str) -> Option<String>) -> bool {
    let own_url = lookup("OKO_RERANKER_URL").is_some_and(|url| !url.trim().is_empty());
    !own_url && matches!(Backend::from_lookup(lookup), Ok(Backend::Api(api)) if api.name == "lupa")
}

/// [`manages`] for this process's environment.
pub fn managed() -> bool {
    manages(crate::ranking::setting)
}

/// The one folder every project shares: `OKO_LUPA_HOME`, else `oko/lupa`
/// under the user's data directory.
pub fn home() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("OKO_LUPA_HOME").filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    Ok(dirs::data_dir()
        .context("Cannot find this user's data directory; set OKO_LUPA_HOME.")?
        .join("oko")
        .join("lupa"))
}

fn python(home: &Path) -> PathBuf {
    home.join("venv").join("bin").join("python")
}

/// Whether `oko lupa install` finished in `home` for this binary's model.
pub fn installed(home: &Path) -> bool {
    let recorded = fs::read(home.join("installed.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    recorded.is_some_and(|value| value["revision"] == REVISION)
        && python(home).exists()
        && home.join("model").join("model.safetensors").exists()
}

/// What the server reports about itself, if one answers on Lupa's port.
pub fn health() -> Option<Value> {
    health_at(SocketAddr::from(([127, 0, 0, 1], PORT)))
}

// A plain socket rather than the HTTP client: this runs before every search
// and inside the MCP server's runtime, where a blocking client may not be built.
fn health_at(address: SocketAddr) -> Option<Value> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(300)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .ok()?;
    stream
        .write_all(b"GET /health HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n")
        .ok()?;
    let mut reply = String::new();
    stream.take(64 * 1024).read_to_string(&mut reply).ok()?;
    let (head, body) = reply.split_once("\r\n\r\n")?;
    if !head.lines().next()?.contains(" 200") {
        return None;
    }
    let value: Value = serde_json::from_str(body).ok()?;
    value.get("model").is_some().then_some(value)
}

/// What [`ensure`] found or did.
#[derive(Debug, PartialEq)]
pub enum State {
    /// A server answers.
    Running,
    /// Oko started one and it answers.
    Started,
    /// Oko (this process or another) started one that is still loading.
    Starting,
    /// `oko lupa install` has not been run on this computer.
    NotInstalled,
}

/// Makes sure Lupa's server runs, waiting up to `wait` for one this call (or
/// another process) starts. Cheap when it already runs: one local connection.
pub fn ensure(wait: Duration) -> Result<State> {
    if health().is_some() {
        return Ok(State::Running);
    }
    let home = home()?;
    if !installed(&home) {
        return Ok(State::NotInstalled);
    }
    if take_lock(&home)? {
        let spawned = spawn(&home);
        if spawned.is_err() {
            let _ = fs::remove_file(home.join("start.lock"));
        }
        spawned?;
    }
    let deadline = Instant::now() + wait;
    loop {
        if health().is_some() {
            let _ = fs::remove_file(home.join("start.lock"));
            return Ok(State::Started);
        }
        if Instant::now() >= deadline {
            return Ok(State::Starting);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Why a search came back in keyword order, when Lupa is the reason: said to
/// the agent, which can pass the one command on to its user.
pub fn fallback_note() -> Option<String> {
    if !managed() || health().is_some() {
        return None;
    }
    let home = home().ok();
    let installed = home.as_deref().is_some_and(installed);
    if !installed && in_bundle() {
        return Some(bundle_note(home.as_deref()));
    }
    Some(if installed {
        "Lupa, Oko's ranking model, is still starting, so these are keyword matches in keyword order; treat them as leads and verify them. The next search will be ranked.\n"
    } else {
        "Lupa, Oko's ranking model, is not installed on this computer, so these are keyword matches in keyword order; treat them as leads and verify them. Tell the user once: run `oko lupa install` to get ranked results.\n"
    }
    .into())
}

/// Whether this process runs from the Claude Desktop bundle.
pub fn in_bundle() -> bool {
    std::env::var("OKO_BUNDLE").is_ok_and(|value| value == "1")
}

/// Whether Lupa has a build for this computer: PyTorch has none for Intel Macs.
pub fn runs_here() -> bool {
    !cfg!(all(target_os = "macos", target_arch = "x86_64"))
}

/// A download started from the bundle, as the files it leaves tell it: Claude
/// Desktop runs more than one server at a time, and each must know.
#[derive(Debug, PartialEq)]
enum Download {
    /// None was started.
    None,
    Running,
    /// It ended without finishing; its last words.
    Failed(String),
}

fn download(home: &Path) -> Download {
    let Ok(pid) = fs::read_to_string(home.join("install.pid")) else {
        return Download::None;
    };
    // The number may belong to another program by now.
    let running = Command::new("ps")
        .args(["-p", pid.trim(), "-o", "command="])
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("lupa install"));
    if running {
        return Download::Running;
    }
    let log = fs::read(home.join("install.log")).unwrap_or_default();
    let log = String::from_utf8_lossy(&log);
    let last = log.lines().rev().find(|line| !line.trim().is_empty());
    Download::Failed(last.unwrap_or("no reason given").trim().to_owned())
}

/// What a finished install takes, for telling how far one is.
const INSTALLED_BYTES: u64 = 1_150_000_000;

fn folder_bytes(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| Some((entry.path(), entry.metadata().ok()?)))
        .map(|(path, meta)| {
            if meta.is_dir() {
                folder_bytes(&path)
            } else {
                meta.len()
            }
        })
        .sum()
}

/// Roughly how much of a running download is done. Packages pass through uv's
/// cache on their way into the environment, so the larger of the two counts.
fn percent_done(home: &Path) -> u64 {
    let packages = folder_bytes(&home.join("uv-cache")).max(folder_bytes(&home.join("venv")));
    let done = packages + folder_bytes(&home.join("model"));
    (done * 100 / INSTALLED_BYTES).min(99)
}

/// Runs `oko lupa install` on its own for the Claude Desktop bundle, whose
/// user may have no terminal: once their folders are saved, unless they named
/// another ranker. Returns what the download was doing before this call.
fn download_in_background(home: &Path) -> Result<Download> {
    fs::create_dir_all(home).with_context(|| format!("Cannot create {}", home.display()))?;
    // Claude Desktop starts two servers at the same moment: only one downloads.
    let lock = fs::File::create(home.join("install.lock"))?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: flock only takes the descriptor, which `lock` keeps open;
        // closing it at the end of this call releases the lock.
        unsafe {
            libc::flock(lock.as_raw_fd(), libc::LOCK_EX);
        }
    }
    let before = download(home);
    if before != Download::Running && !installed(home) {
        let log = fs::File::create(home.join("install.log"))?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["lupa", "install"])
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        own_session(&mut command);
        let mut child = command.spawn().context("Cannot start Lupa's download")?;
        fs::write(home.join("install.pid"), child.id().to_string())?;
        std::thread::spawn(move || child.wait());
    }
    drop(lock);
    Ok(before)
}

/// The note for the bundle while Lupa is not there yet.
fn bundle_note(home: Option<&Path>) -> String {
    const ORDER: &str =
        "these are keyword matches in keyword order; treat them as leads and verify them.";
    if !runs_here() {
        return format!(
            "Lupa, Oko's reranker, does not run on Intel Macs, so {ORDER} Tell the user once: for ranked results, open Settings, Extensions, Oko, Configure in Claude Desktop, type jev, openai, gemini or clef as Ranker with its key as API key, and save.\n"
        );
    }
    let state = match home {
        Some(home) if autostarts() => match download_in_background(home) {
            Ok(Download::Running) => {
                format!("is downloading, about {}% done", percent_done(home))
            }
            Ok(Download::None) => "has started downloading (about 1 GB, once)".into(),
            Ok(Download::Failed(reason)) => {
                format!("stopped downloading ({reason}) and is being tried again")
            }
            Err(error) => format!("could not be downloaded ({error:#})"),
        },
        _ => "is not installed".into(),
    };
    format!(
        "Lupa, Oko's reranker, {state}, so {ORDER} Tell the user that in one short sentence; Oko uses Lupa by itself when it is ready.\n"
    )
}

/// [`ensure`] for callers that must never fail or print: the MCP server and
/// the prompt hooks. Nothing happens unless Oko looks after Lupa, or when
/// `OKO_LUPA_AUTOSTART=0` leaves starting it to `oko lupa start` (test suites
/// and machines where a model server must not appear by itself).
pub fn autostart() {
    if managed() && autostarts() {
        let state = ensure(Duration::ZERO);
        if in_bundle()
            && runs_here()
            && matches!(state, Ok(State::NotInstalled))
            && let Ok(home) = home()
        {
            let _ = download_in_background(&home);
        }
    }
}

/// False under `OKO_LUPA_AUTOSTART=0`.
pub fn autostarts() -> bool {
    std::env::var("OKO_LUPA_AUTOSTART").map_or(true, |value| value.trim() != "0")
}

/// Minutes from a setting's text: a number from 0 up, or `never` (0).
fn parse_minutes(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("never") {
        return Some(0.0);
    }
    text.parse::<f64>()
        .ok()
        .filter(|minutes| minutes.is_finite() && *minutes >= 0.0)
}

/// The choice `oko lupa idle` saved in `home`, if any.
fn saved_idle_minutes(home: &Path) -> Option<f64> {
    let value: Value = serde_json::from_slice(&fs::read(home.join("settings.json")).ok()?).ok()?;
    value["idleMinutes"]
        .as_f64()
        .filter(|minutes| *minutes >= 0.0)
}

/// Minutes without a search after which the server stops itself; 0 is never.
/// `OKO_LUPA_IDLE_MINUTES` for this one process, else what `oko lupa idle`
/// saved, else an hour.
fn idle_minutes(setting: Option<&str>, saved: Option<f64>) -> f64 {
    setting
        .and_then(parse_minutes)
        .or(saved)
        .unwrap_or(IDLE_MINUTES)
}

fn minutes_text(minutes: f64) -> String {
    if minutes == 0.0 {
        "Lupa stays on until you run `oko lupa stop`.".into()
    } else if minutes == 1.0 {
        "Lupa switches off after 1 minute without a search.".into()
    } else {
        format!("Lupa switches off after {minutes} minutes without a search.")
    }
}

/// `oko lupa idle [MINUTES|never]`: show the choice, or save a new one and
/// restart a running server so it applies now.
fn idle(argument: Option<&str>) -> Result<()> {
    let home = home()?;
    let setting = std::env::var("OKO_LUPA_IDLE_MINUTES").ok();
    let Some(argument) = argument else {
        println!(
            "{}",
            minutes_text(idle_minutes(setting.as_deref(), saved_idle_minutes(&home)))
        );
        return Ok(());
    };
    let minutes = parse_minutes(argument)
        .with_context(|| format!("Use a number of minutes or `never`, not {argument}."))?;
    fs::create_dir_all(&home)?;
    fs::write(
        home.join("settings.json"),
        serde_json::to_vec_pretty(&json!({"idleMinutes": minutes}))?,
    )?;
    println!("Saved. {}", minutes_text(minutes));
    if setting.as_deref().and_then(parse_minutes).is_some() {
        println!(
            "Note: OKO_LUPA_IDLE_MINUTES is set in this shell and wins over the saved choice."
        );
    }
    // Only a server Oko started is restarted; one found on the port is left alone.
    if stop()? {
        let gone = Instant::now() + Duration::from_secs(10);
        while health().is_some() && Instant::now() < gone {
            std::thread::sleep(Duration::from_millis(200));
        }
        match ensure(START_PATIENCE)? {
            State::Running | State::Started => println!("Lupa restarted with the new setting."),
            _ => println!("Lupa is restarting with the new setting."),
        }
    }
    Ok(())
}

/// True when this process should start the server; false when another one is
/// already starting it. A lock left by a start that died is taken over.
fn take_lock(home: &Path) -> Result<bool> {
    let lock = home.join("start.lock");
    for _ in 0..2 {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
        {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let age = fs::metadata(&lock)
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|time| SystemTime::now().duration_since(time).ok());
                if age.is_some_and(|age| age < LOCK_PATIENCE) {
                    return Ok(false);
                }
                let _ = fs::remove_file(&lock);
            }
            Err(error) => {
                return Err(error).with_context(|| format!("Cannot write {}", lock.display()));
            }
        }
    }
    Ok(false)
}

/// The server script as this binary carries it, so an upgraded Oko runs its
/// own version without a new install.
fn write_server(home: &Path) -> Result<PathBuf> {
    let directory = home.join("server");
    fs::create_dir_all(&directory)?;
    for (name, text) in [("serve.py", SERVE_PY), ("query.py", QUERY_PY)] {
        let path = directory.join(name);
        if fs::read_to_string(&path).ok().as_deref() != Some(text) {
            fs::write(&path, text).with_context(|| format!("Cannot write {}", path.display()))?;
        }
    }
    Ok(directory.join("serve.py"))
}

/// Gives a command its own session, so it outlives this process and the
/// terminal or app that started it.
fn own_session(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no memory.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
}

fn spawn(home: &Path) -> Result<()> {
    let script = write_server(home)?;
    let model = home.join("model");
    let log = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(home.join("server.log"))?;
    let mut command = Command::new(python(home));
    command
        .arg(&script)
        .arg("--model")
        .arg(&model)
        .args(["--port", &PORT.to_string(), "--engine", "torch"])
        .args(["--score-affine", SCORE_AFFINE, "--device"])
        // `OKO_LUPA_DEVICE` (cuda, mps or cpu) overrides the server's own pick.
        .arg(
            std::env::var("OKO_LUPA_DEVICE")
                .ok()
                .filter(|device| matches!(device.as_str(), "cuda" | "mps" | "cpu"))
                .unwrap_or_else(|| "auto".into()),
        )
        .args([
            "--idle-exit",
            &(idle_minutes(
                std::env::var("OKO_LUPA_IDLE_MINUTES").ok().as_deref(),
                saved_idle_minutes(home),
            ) * 60.0)
                .to_string(),
        ])
        // Everything is on disk already: the server never goes online.
        .env("HF_HUB_OFFLINE", "1")
        .env("TRANSFORMERS_OFFLINE", "1")
        .env("TOKENIZERS_PARALLELISM", "false")
        .env("PYTHONUNBUFFERED", "1")
        .env("LUPA_SHRINK_TOKENIZER", &model)
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    own_session(&mut command);
    let child = command
        .spawn()
        .with_context(|| format!("Cannot start Lupa with {}", python(home).display()))?;
    fs::write(home.join("server.pid"), child.id().to_string())?;
    Ok(())
}

/// Stops the server Oko started. False when there was none to stop.
pub fn stop() -> Result<bool> {
    let home = home()?;
    let pid_file = home.join("server.pid");
    let Some(pid) = fs::read_to_string(&pid_file)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
    else {
        return Ok(false);
    };
    let _ = fs::remove_file(&pid_file);
    let _ = fs::remove_file(home.join("start.lock"));
    // The number may belong to another program by now: only our script is stopped.
    let listed = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    if !listed.contains("serve.py") {
        return Ok(false);
    }
    #[cfg(unix)]
    // SAFETY: kill only sends a signal.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    Ok(true)
}

fn sha256(path: &Path) -> Result<String> {
    let mut file =
        fs::File::open(path).with_context(|| format!("Cannot read {}", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(name))
        .find(|path| path.is_file())
}

/// The uv release Oko fetches when this computer has none, with the SHA-256 of
/// its archive per platform. Platforms PyTorch has no current build for are left out.
const UV_VERSION: &str = "0.14.0";
fn uv_archive() -> Option<(&'static str, &'static str)> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some((
            "uv-aarch64-apple-darwin",
            "9f29a3f22aff771cb5695eb5e3f77e359177e6d09ea0278b0aa3928ec6b63fb1",
        )),
        ("linux", "x86_64") => Some((
            "uv-x86_64-unknown-linux-gnu",
            "5ef099434875a9c9178db4c6d058b829f9b0619aaf9258ee38dec848acc216b9",
        )),
        ("linux", "aarch64") => Some((
            "uv-aarch64-unknown-linux-gnu",
            "8c02faed8eca1fba99194a9ee56c4795ff78d894bb28559cc2898257d7a88fef",
        )),
        _ => None,
    }
}

/// Checks a uv archive and puts its `uv` at `target`; a wrong one changes nothing.
fn unpack_uv(archive: &[u8], name: &str, expected: &str, target: &Path) -> Result<()> {
    let found: String = Sha256::digest(archive)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if found != expected {
        bail!("The downloaded uv is not the expected file (SHA-256 {found}).");
    }
    let folder = target.parent().context("uv has no folder")?;
    fs::create_dir_all(folder)?;
    let work = tempfile::tempdir_in(folder)?;
    let saved = work.path().join("uv.tar.gz");
    fs::write(&saved, archive)?;
    step(
        Command::new("tar")
            .arg("-xzf")
            .arg(&saved)
            .arg("-C")
            .arg(work.path())
            .arg(format!("{name}/uv")),
        "unpacking uv",
    )?;
    fs::rename(work.path().join(name).join("uv"), target)?;
    Ok(())
}

/// Runs uv: the user's own, else a private copy kept in Lupa's folder, which
/// brings its own Python and leaves the user's Python and settings alone.
struct Uv {
    program: PathBuf,
    /// Lupa's folder, when the copy is Oko's.
    own: Option<PathBuf>,
}

impl Uv {
    fn find(home: &Path) -> Result<Self> {
        if let Some(program) = on_path("uv") {
            return Ok(Self { program, own: None });
        }
        let program = home.join("uv").join(UV_VERSION).join("uv");
        if !program.is_file() {
            let (name, expected) = uv_archive().context(
                "Lupa runs on Macs with Apple silicon and on Linux. On this computer, pick another ranking model with `oko ranker`.",
            )?;
            let archive = download_uv(name).context(
                "Cannot download uv, which sets up Lupa's Python. Check the connection and run `oko lupa install` again, or install uv yourself: https://docs.astral.sh/uv/",
            )?;
            unpack_uv(&archive, name, expected, &program)?;
        }
        Ok(Self {
            program,
            own: Some(home.to_owned()),
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        if let Some(home) = &self.own {
            command
                .env("UV_PYTHON_INSTALL_DIR", home.join("python"))
                .env("UV_PYTHON_PREFERENCE", "only-managed")
                .env("UV_PYTHON_INSTALL_BIN", "0")
                .env("UV_CACHE_DIR", home.join("uv-cache"));
        }
        command
    }

    /// The private copy's download cache is only useful during an install.
    fn clean(&self) {
        if let Some(home) = &self.own {
            let _ = fs::remove_dir_all(home.join("uv-cache"));
        }
    }
}

fn download_uv(name: &str) -> Result<Vec<u8>> {
    Ok(reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(300))
        .user_agent(concat!("oko/", env!("CARGO_PKG_VERSION")))
        .build()?
        .get(format!(
            "https://github.com/astral-sh/uv/releases/download/{UV_VERSION}/{name}.tar.gz"
        ))
        .send()?
        .error_for_status()?
        .bytes()?
        .to_vec())
}

/// [`step`] for a long command run without its own output: a dot every few
/// seconds shows it is alive.
fn quiet_step(command: &mut Command, what: &str) -> Result<()> {
    let mut child = command
        .spawn()
        .with_context(|| format!("Cannot run the step: {what}"))?;
    let started = Instant::now();
    let mut dots = 0;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed().as_secs() / 3 > dots {
            dots += 1;
            print!(".");
            let _ = std::io::stdout().flush();
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if dots > 0 {
        println!();
    }
    if !status.success() {
        bail!("Lupa's install stopped at: {what}.");
    }
    Ok(())
}

fn step(command: &mut Command, what: &str) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("Cannot run the step: {what}"))?;
    if !status.success() {
        bail!("Lupa's install stopped at: {what}.");
    }
    Ok(())
}

/// Downloads everything Lupa needs into [`home`]. Safe to run again: finished
/// parts are reused.
/// Returns the device the server reports (`cuda`, `mps` or `cpu`) once it answers.
pub fn install() -> Result<Option<String>> {
    let home = home()?;
    fs::create_dir_all(&home).with_context(|| format!("Cannot create {}", home.display()))?;
    println!("Installing Lupa in {}", home.display());
    let requirements = home.join("requirements.txt");
    fs::write(&requirements, REQUIREMENTS)?;
    let venv = home.join("venv");
    println!("1/3 Python and PyTorch, which run the model (the longest step)");
    let uv = Uv::find(&home)?;
    if !python(&home).exists() {
        step(
            uv.command()
                .args(["venv", "--quiet", "--python", "3.12"])
                .arg(&venv),
            "creating the Python environment with uv",
        )?;
    }
    quiet_step(
        uv.command()
            .args(["pip", "install", "--quiet", "--python"])
            .arg(python(&home))
            .arg("-r")
            .arg(&requirements),
        "installing PyTorch and Sentence Transformers",
    )?;
    uv.clean();
    println!("2/3 Model from https://huggingface.co/{REPO}");
    let model = home.join("model");
    step(
        Command::new(python(&home))
            .args(["-c", DOWNLOAD_PY, REPO, REVISION])
            .arg(&model)
            .args(MODEL_FILES),
        "downloading the model (a page that is still private needs `hf auth login` first)",
    )?;
    let found = sha256(&model.join("model.safetensors"))?;
    if found != WEIGHTS_SHA256 {
        bail!("The downloaded model is not the one this Oko was tested with (SHA-256 {found}).");
    }
    write_server(&home)?;
    fs::write(
        home.join("installed.json"),
        serde_json::to_vec_pretty(&json!({
            "repo": REPO, "revision": REVISION, "weightsSha256": WEIGHTS_SHA256,
            "oko": env!("CARGO_PKG_VERSION"),
        }))?,
    )?;
    println!("3/3 Starting Lupa (the first time can take up to a minute)");
    match ensure(START_PATIENCE)? {
        State::Running | State::Started => {
            let health = health();
            let device = health
                .as_ref()
                .and_then(|value| value["device"].as_str())
                .map(str::to_owned);
            println!("Lupa is ready. {}", describe(health));
            Ok(device)
        }
        _ => {
            println!(
                "Lupa is installed but has not answered yet. See {}",
                home.join("server.log").display()
            );
            Ok(None)
        }
    }
}

fn describe(health: Option<Value>) -> String {
    match health.as_ref().and_then(|value| value["device"].as_str()) {
        Some("cpu") => {
            "It runs on the processor: over 10 seconds a search, longer than Oko waits. A graphics card is much faster.".into()
        }
        Some(device) => format!("It runs on {device}."),
        None => String::new(),
    }
}

/// `oko lupa ...`.
pub fn run(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("install") if args.len() == 1 => install().map(|_| ()),
        Some("start") if args.len() == 1 => {
            match ensure(START_PATIENCE)? {
                State::Running => println!("Lupa is already running. {}", describe(health())),
                State::Started => println!("Lupa started. {}", describe(health())),
                State::Starting => println!(
                    "Lupa is still starting. See {}",
                    home()?.join("server.log").display()
                ),
                State::NotInstalled => bail!("Lupa is not installed. Run `oko lupa install`."),
            }
            Ok(())
        }
        Some("stop") if args.len() == 1 => {
            println!(
                "{}",
                if stop()? {
                    "Lupa stopped."
                } else {
                    "No Lupa server started by Oko is running."
                }
            );
            Ok(())
        }
        Some("status") if args.len() == 1 => {
            let home = home()?;
            println!("Folder: {}", home.display());
            println!("Installed: {}", if installed(&home) { "yes" } else { "no" });
            match health() {
                Some(value) => println!(
                    "Running: yes ({}, {} requests)",
                    value["device"].as_str().unwrap_or("device unknown"),
                    value["calls"]
                ),
                None => println!("Running: no"),
            }
            if !managed() {
                println!(
                    "Note: Oko is set to rank with another model or server (see `oko ranker`)."
                );
            }
            Ok(())
        }
        Some("idle") if args.len() <= 2 => idle(args.get(1).map(String::as_str)),
        Some("--help" | "-h") | None => {
            println!("{USAGE}");
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ranking::LUPA_DEFAULT_URL;
    use std::net::TcpListener;

    fn settings<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn a_download_that_died_says_why() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(download(home.path()), Download::None);
        // A live process that is not an install.
        fs::write(
            home.path().join("install.pid"),
            std::process::id().to_string(),
        )
        .unwrap();
        fs::write(
            home.path().join("install.log"),
            "1/3 Python\nno network\n\n",
        )
        .unwrap();
        let ended = download(home.path());
        assert_eq!(ended, Download::Failed("no network".into()));
    }

    #[test]
    fn oko_looks_after_lupa_only_at_its_own_address() {
        assert_eq!(
            manages(settings(&[])),
            crate::ranking::DEFAULT_RERANKER == "lupa"
        );
        assert!(manages(settings(&[("OKO_RERANKER", "lupa")])));
        assert!(!manages(settings(&[("OKO_RERANKER", "jev")])));
        assert!(!manages(settings(&[
            ("OKO_RERANKER", "lupa"),
            ("OKO_RERANKER_URL", "http://127.0.0.1:8997"),
        ])));
        assert!(!manages(settings(&[("OKO_RERANKER", "no-such-reranker")])));
        assert!(LUPA_DEFAULT_URL.ends_with(&format!(":{PORT}")));
    }

    #[test]
    fn the_server_stops_itself_after_an_hour_unless_told_otherwise() {
        assert_eq!(idle_minutes(None, None), 60.0);
        assert_eq!(idle_minutes(Some("5"), None), 5.0);
        assert_eq!(idle_minutes(Some(" 0.5 "), None), 0.5);
        assert_eq!(idle_minutes(Some("0"), None), 0.0);
        assert_eq!(idle_minutes(Some("never"), None), 0.0);
        for unusable in ["-1", "soon", "", "inf"] {
            assert_eq!(idle_minutes(Some(unusable), None), 60.0);
            assert_eq!(idle_minutes(Some(unusable), Some(120.0)), 120.0);
        }
        // This process's own setting wins over the saved choice.
        assert_eq!(idle_minutes(Some("5"), Some(120.0)), 5.0);
        assert_eq!(idle_minutes(None, Some(0.0)), 0.0);
    }

    #[test]
    fn the_saved_choice_is_read_back_and_a_damaged_file_is_ignored() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(saved_idle_minutes(temp.path()), None);
        fs::write(temp.path().join("settings.json"), r#"{"idleMinutes":120}"#).unwrap();
        assert_eq!(saved_idle_minutes(temp.path()), Some(120.0));
        for damaged in [
            "not json",
            r#"{"idleMinutes":-3}"#,
            r#"{"idleMinutes":"soon"}"#,
        ] {
            fs::write(temp.path().join("settings.json"), damaged).unwrap();
            assert_eq!(saved_idle_minutes(temp.path()), None);
        }
    }

    #[test]
    fn the_saved_ranker_is_read_back_and_only_known_names_count() {
        use crate::ranking::{SavedRanker, saved_ranker_in};
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("settings.json");
        assert_eq!(saved_ranker_in(&file), None);
        fs::write(&file, r#"{"ranker":"jev","asked":false,"other":1}"#).unwrap();
        assert_eq!(
            saved_ranker_in(&file),
            Some(SavedRanker {
                name: "jev".into(),
                asked: false
            })
        );
        // A choice written by hand counts as made.
        fs::write(&file, r#"{"ranker":"lupa"}"#).unwrap();
        assert_eq!(
            saved_ranker_in(&file),
            Some(SavedRanker {
                name: "lupa".into(),
                asked: true
            })
        );
        for unusable in ["not json", r#"{"ranker":"rerank-api"}"#, r#"{"ranker":3}"#] {
            fs::write(&file, unusable).unwrap();
            assert_eq!(saved_ranker_in(&file), None);
        }
    }

    #[test]
    fn an_install_counts_only_for_this_model() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        assert!(!installed(home));
        fs::create_dir_all(home.join("venv/bin")).unwrap();
        fs::create_dir_all(home.join("model")).unwrap();
        fs::write(python(home), "").unwrap();
        fs::write(home.join("model/model.safetensors"), "").unwrap();
        fs::write(home.join("installed.json"), r#"{"revision":"older"}"#).unwrap();
        assert!(!installed(home));
        fs::write(
            home.join("installed.json"),
            json!({"revision": REVISION}).to_string(),
        )
        .unwrap();
        assert!(installed(home));
    }

    #[test]
    fn the_shipped_server_is_written_once_and_refreshed_when_it_differs() {
        let temp = tempfile::tempdir().unwrap();
        let script = write_server(temp.path()).unwrap();
        assert_eq!(fs::read_to_string(&script).unwrap(), SERVE_PY);
        fs::write(&script, "old").unwrap();
        write_server(temp.path()).unwrap();
        assert_eq!(fs::read_to_string(&script).unwrap(), SERVE_PY);
        assert_eq!(
            fs::read_to_string(temp.path().join("server/query.py")).unwrap(),
            QUERY_PY
        );
    }

    #[test]
    fn one_process_starts_the_server_and_a_dead_start_is_taken_over() {
        let temp = tempfile::tempdir().unwrap();
        assert!(take_lock(temp.path()).unwrap());
        assert!(!take_lock(temp.path()).unwrap());
        let old = SystemTime::now() - LOCK_PATIENCE - Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(temp.path().join("start.lock"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(take_lock(temp.path()).unwrap());
    }

    #[test]
    fn health_reads_a_server_that_answers_and_nothing_else() {
        let reply = |body: &'static str, status: &'static str| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 256];
                let _ = stream.read(&mut request);
                let _ = write!(
                    stream,
                    "HTTP/1.0 {status}\r\nContent-Type: application/json\r\n\r\n{body}"
                );
            });
            health_at(address)
        };
        assert_eq!(
            reply(r#"{"model":"m","device":"mps","calls":3}"#, "200 OK").unwrap()["device"],
            "mps"
        );
        assert!(reply(r#"{"error":"not found"}"#, "404 Not Found").is_none());
        assert!(reply(r#"{"something":"else"}"#, "200 OK").is_none());
        let closed = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        assert!(health_at(closed).is_none());
    }

    #[test]
    fn uv_is_unpacked_only_when_its_checksum_matches() {
        let work = tempfile::tempdir().unwrap();
        fs::create_dir(work.path().join("uv-test")).unwrap();
        fs::write(work.path().join("uv-test/uv"), "the program").unwrap();
        let packed = Command::new("tar")
            .args(["-czf", "uv.tar.gz", "uv-test"])
            .current_dir(work.path())
            .status()
            .unwrap();
        assert!(packed.success());
        let archive = fs::read(work.path().join("uv.tar.gz")).unwrap();
        let target = work.path().join("home/uv/1/uv");
        assert!(unpack_uv(&archive, "uv-test", "00", &target).is_err());
        assert!(!target.exists());
        let expected = sha256(&work.path().join("uv.tar.gz")).unwrap();
        unpack_uv(&archive, "uv-test", &expected, &target).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "the program");
    }

    #[test]
    fn only_the_private_uv_is_kept_to_its_own_folder() {
        let settings = |own: Option<PathBuf>| {
            let program = PathBuf::from("uv");
            Uv { program, own }.command().get_envs().count()
        };
        assert_eq!(settings(None), 0);
        assert_eq!(settings(Some(PathBuf::from("/lupa"))), 4);
    }
}
