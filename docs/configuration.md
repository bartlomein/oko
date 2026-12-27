# Configuration

[← Back to Oko](../README.md)

## Ranking model

Lupa ranks Oko's search results by default. It is free, runs on your computer
and needs no account or key. `oko setup` offers to download it the first time;
see [lupa](lupa.md) for installing it, turning it on and off, and its settings.

```sh
oko ranker       # Show which model ranks your results
oko ranker jev   # Use TypeSafe's hosted Jev (needs a key, below)
oko ranker clef  # Use Cloudflare's hosted Clef (or clef-2, the newer one, or clef-flash, the smaller one)
oko ranker openai # Use OpenAI's Decisions API
oko ranker gemini # Use Google's Gemini Decision 2
oko ranker lupa  # Back to Lupa
```

The choice is saved once and applies to every project; `OKO_CONFIG_DIR` moves
the folder it is saved in. `OKO_RERANKER=jev` (or any other name
above) in the environment wins over the saved choice. `OKO_RERANKER=rerank-api` with `OKO_RERANKER_URL`
points Oko at any server that speaks the Cohere/Jina rerank API.

Clef, OpenAI and Gemini read their keys from the environment, and Oko does not save
them. Set them where your coding agent starts, not only in one terminal:

| Ranker | Needs |
|---|---|
| `clef`, `clef-2`, `clef-flash` | `CLOUDFLARE_ACCOUNT_ID` and `CLOUDFLARE_API_TOKEN` (a token that may run Workers AI) |
| `openai` | `OPENAI_API_KEY` |
| `gemini` | `GEMINI_API_KEY` (a Google AI Studio key) |

All are paid services billed by their provider. `oko stats` counts Jev only.

## Configuration

A TypeSafe AI key is needed only when Jev is the ranker; Lupa needs none.
Manage your saved key:

```sh
oko auth login   # Save a key, or replace the saved key
oko auth status  # Show whether a key is configured and its active source
oko auth logout  # Delete the saved key from this computer
```

Login uses hidden terminal input; do not pass keys as command arguments. Status
never displays the key. Login and status do not validate it with TypeSafe; the
next Jev request checks whether it works. Logout deletes the local saved copy,
not the key at TypeSafe. Revoke a key through TypeSafe when needed.

Saved keys use macOS Keychain, Windows Credential Manager, or Linux Secret
Service. Linux needs an available, unlocked Secret Service and session D-Bus.
If secure storage is unavailable, Oko reports an error and never saves a
plaintext fallback. For headless servers and CI, supply `TYPESAFE_API_KEY` through
the environment or an ignored `.env` instead.

Credential priority is **shell environment > current directory `.env` > saved
OS credential**. An explicitly empty environment or `.env` value disables
lower-priority credentials. Login/logout do not edit these overrides; remove
them yourself when switching to a saved key. `--no-jev` bypasses credential
loading entirely.

For project-specific configuration, copy `.env.example` to `.env` and set
`TYPESAFE_API_KEY`. Values are literal, without `$VARIABLE` expansion. Oko only
loads `.env` from the directory you run it from, not its installation folder.
This repository ignores `.env` and `.env.*` except `.env.example`; ensure your
other projects ignore their `.env` files too.

For Jev, `TYPESAFE_BASE_URL` and `TYPESAFE_DEFAULT_MODEL` may be set in the
process environment. Their defaults are `https://api.typesafe.ai` and `jev-latest`.
These two settings are not read from `.env`.

Code search automatically caches prepared search data in the operating system's
user-cache directory, outside the repository. The first search builds the cache;
later CLI invocations and MCP searches reuse it. MCP also retains the latest
search scope in memory. Every search still discovers eligible files, so deletions,
renames, ignore-rule changes, and branch changes are reconciled with the current
workspace. Different search directories have separate cache identities.
Larger scopes use up to four file readers. Unchanged files reuse cached chunk
boundaries, and an unchanged workspace also reuses corpus ranking statistics.
File preparation also uses up to four workers for larger scopes. JavaScript and
TypeScript syntax facts are cached per file; edits invalidate those facts, while
relationships are resolved against the current snapshot. Fresh-process
disk loading runs alongside the source scan; memory reuse skips disk loading.
The first request in a process reads and hashes current files, even when a disk
cache exists. Repeated searches in the same MCP process can reuse captured source
for unchanged files on supported local macOS/Linux filesystems: filesystem events
flag changes, while file identity, size, modification time, and Unix change time
are checked on every request. Changed or
uncertain files are read again. Watcher failures and periodic verification trigger
full content checks (at least every 30 seconds when queried); unsupported metadata
uses full checks as well. Remote or unrecognized filesystems and other platforms
retain full reads. Watcher events alone are never proof that a file is unchanged.
Each request uses one captured
snapshot for ranking and returned snippets. Cache format upgrades rebuild once.
The default location is `~/Library/Caches/oko/search` on macOS,
`$XDG_CACHE_HOME/oko/search` (or `~/.cache/oko/search`) on Linux, and
`%LOCALAPPDATA%\oko\search` on Windows.

Set `OKO_CACHE_DIR` in the process environment to choose the cache directory, or
`OKO_NO_CACHE=1` to bypass memory and disk reuse. These settings are not read from
`.env`. Set `OKO_NO_WATCH=1` to retain preparation caching but read and hash all
files on every request, for example on an unusual or remote filesystem. One-shot
CLI searches already use this full-verification path without starting a watcher.
A cache directory override inside the searched directory uses memory reuse only, so Oko
does not add cache files to the repository it is searching. Cache files contain
source-derived search features and identifiers; keep the directory private.
They are disposable: missing, incompatible, damaged, or
unwritable caches fall back to preparing current files. Caching does not change
ranking or remove ranking requests.

An MCP server prepares its root in the background at startup so the first search
is a memory hit; set `OKO_NO_PREWARM=1` to defer that work to the first search.
See [startup preparation](mcp.md#startup-preparation).

## Memory

Oko keeps its index of a folder in memory. The index may take up to a quarter
of the computer's memory, and never less than 1 GiB; the folders of one server
share that amount. A normal project is far below it, and nothing changes.

A folder that does not fit is searched in part. Kept first: code in a language
Oko parses, then other text, then data files, then installed libraries
(`node_modules`, `.venv`, `venv`, `site-packages`, `__pycache__`); within each,
files nearer the top of the folder. The first line of an answer says how many
files were left out, so the agent knows to use grep for the rest. Searching a
subfolder (`directory`) gives that subfolder the whole budget.

Set `OKO_MEMORY_BUDGET_MB` in the process environment to change the amount, in
MiB; `0` removes the limit. It is not read from `.env`. The amount is an
estimate of what the index takes (about 6 bytes for each byte of source, plus
90 KiB a file), not a hard cap on the process: in a folder of millions of
files, listing the files takes memory and time of its own on every search.

Set `OKO_JEV_TIMEOUT_MS` (500–10000, default 4000 with Jev) to change how long
an MCP search waits for the ranking model before returning labelled keyword
matches instead; see the [MCP reference](mcp.md).

Set `OKO_NO_UPDATE_CHECK=1` to stop the daily check for a newer release and its
notice (see [upgrading](installation.md#upgrade)); CI environments and
`--no-jev` never check.

`oko stats [--days N] [--json]` sums the Jev requests this machine made in the
last N days (default 30, UTC) by day, phase and workspace: calls, failures, input
tokens and their cost at TypeSafe's list price ($0.042 per million input tokens;
output is free). The log is one JSON Lines file per month in `jev-log` under the
user cache directory's `oko` folder, holding each request's time, workspace path,
phase, status, duration and token counts, never the question, code or key.
`OKO_JEV_LOG_DIR` moves it; `OKO_NO_JEV_LOG=1` turns it off.

Set `OKO_METRICS_FILE` for an MCP server to append one JSON line per completed
search with timings, retrieval metadata, and the structured result packet; see the
[MCP reference](mcp.md#timings-and-retrieval-metadata). The agent-visible tool
result contains source evidence only. The file includes source excerpts and the
question, so keep it private. This setting is not read from `.env`.

JSON cache timings distinguish preparation reuse (`reusedFiles`, `rebuiltFiles`)
from source I/O (`readFiles`, `reusedContents`). `readFiles` counts paths attempted,
including files rejected by the text/size checks. `validation` and
`validationReason` explain whether a request checked all contents or reused
unchanged captures. These fields help distinguish cold-start cost from repeated
MCP searches.

For a local release build instead of installation, run
`cargo build --release --locked --bin oko`. The executable is
`target/release/oko` (`oko.exe` on Windows). Build separately for each operating
system and architecture. Code search uses `OKO_RIPGREP`, then an `rg` binary
beside Oko, then `rg` on PATH; supplied-item
ranking does not. `oko setup --client claude` runs the `claude` command from PATH;
set `OKO_CLAUDE` to use another path. Node.js is only needed for optional developer benchmark runners.
