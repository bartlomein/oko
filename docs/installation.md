# Installation and upgrades

[← Back to Oko](../README.md)

## Homebrew

```sh
brew install bartlomein/tap/oko
```

macOS and Linux, on ARM64 and x64. The formula, in
[bartlomein/homebrew-tap](https://github.com/bartlomein/homebrew-tap), installs
the release archive: Oko with its bundled ripgrep, which stays private to Oko.
`oko setup` keeps its own copy for the projects it connects, so after
`brew upgrade oko`, run `oko upgrade` to refresh them.

## Claude Desktop (MCP Bundle)

Each release includes `oko-vX-macos.mcpb`, which Claude Desktop installs:
open it, install it, then add your project folders under **Configure** and save.
Oko does not search until you add one. Add each project separately so Oko only
has to scan the project you're searching. With several, Claude names the project
each search is for. When you save, Oko
downloads [Lupa](https://huggingface.co/bartlomein/lupa-68m), its free local
reranker (about 1 GB, once, Apple silicon only). Until it is ready, results come in
keyword order and Claude says how far the download is. To use a hosted ranker
instead, type its name in the Ranker field before you save (`jev`, `openai`,
`gemini` or `clef`) and paste its key in the API key field. For Clef, the key is
your Cloudflare account ID and token, written `ACCOUNT_ID:TOKEN`. If an older
version saved your TypeSafe key, Oko keeps ranking with Jev until you type `lupa`
in the Ranker field. To change rankers later, change that field and save: `lupa`
downloads Lupa if it is not there yet. Oko is also listed
in the official [MCP Registry](https://registry.modelcontextprotocol.io) as
`io.github.bartlomein/oko`. macOS only for now.

It works in Claude Desktop's chats and Code chats, for those folders only. In a
Code chat, Oko adds what it finds to a code question before Claude starts. For
that, saving adds a prompt hook to `.claude/settings.local.json` in each folder,
unless `oko setup` already connected it. The hook does nothing while Claude
Desktop is closed or after you remove Oko. For Claude Code in a terminal, Codex,
Cursor, OpenCode, Pi and Antigravity, use `oko setup`.

## Install script

```sh
curl -fsSL https://raw.githubusercontent.com/bartlomein/oko/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
```

To inspect the script before running it:

```sh
curl -fsSL https://raw.githubusercontent.com/bartlomein/oko/main/install.sh -o install-oko.sh
less install-oko.sh
sh install-oko.sh
```

The installer defaults to `v1.1.0`, the release it was published with. A draft or
private release is not anonymously downloadable.

To select a version or custom absolute installation paths, set these variables
on the `sh` process (not on `curl`):

```sh
curl -fsSL https://raw.githubusercontent.com/bartlomein/oko/main/install.sh |
  OKO_VERSION=v1.1.0 sh
```

| Variable | Default | Purpose |
| --- | --- | --- |
| `OKO_VERSION` | `v1.1.0` | Published release to download; the `v` prefix is optional. |
| `OKO_INSTALL_DIR` | `~/.local/share/oko` | Version directories containing binaries and license notices. |
| `OKO_BIN_DIR` | `~/.local/bin` | Directory containing the `oko` symlink. |

The installer checks HTTPS downloads against the release’s `SHA256SUMS`, checks
that the binaries run, then switches the `oko` symlink. Failed downloads or
validation leave the previous version active. Existing unmanaged executables or
symlinks are not overwritten: move your previous Oko installation yourself, or
choose another `OKO_BIN_DIR`. The bundled ripgrep remains beside Oko; your existing
`rg` command is unchanged. Previous successful installations remain under
`OKO_INSTALL_DIR/releases`.

The installer does not download Lupa, request a key, configure coding clients,
or edit shell startup files. It prints a PATH command if needed. Add that line
to your shell configuration and run it in your current terminal. No root access
is required.

Lupa, the model that ranks results, is a separate download: `oko setup` offers
it the first time, and `oko lupa install` does the same by hand. It is free,
runs on your computer and needs no account or key. Until it is installed,
searches still work and come back in keyword order. See [lupa](lupa.md).

## Manual download

Download the matching archive and `SHA256SUMS` from
[GitHub Releases](https://github.com/bartlomein/oko/releases):

| Computer | Archive suffix |
| --- | --- |
| macOS Apple Silicon | `aarch64-apple-darwin` |
| macOS Intel | `x86_64-apple-darwin` |
| Linux x64 | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | `aarch64-unknown-linux-gnu` |

In the download directory, substitute your chosen filename:

```sh
archive=oko-v1.1.0-aarch64-apple-darwin.tar.gz
grep "  ${archive}$" SHA256SUMS | shasum -a 256 -c - &&
tar -xzf "$archive" &&
"./${archive%.tar.gz}/oko" --version
```

On Linux without `shasum`, use `sha256sum -c -`. Continue only after checksum
verification reports `OK`. Keep the extracted folder in a permanent location;
each archive includes Oko, its companion `rg`, and license notices. You can add
that folder to PATH or invoke Oko using its full path.

## Build from source

Install [Rust](https://rustup.rs/) and [ripgrep](https://github.com/BurntSushi/ripgrep#installation),
then run:

```sh
git clone https://github.com/bartlomein/oko.git
cd oko
cargo install --path . --bin oko --locked
oko --version
oko ask "where are search candidates ranked?" --no-jev
```

The repository pins its Rust toolchain in `rust-toolchain.toml`. If `oko` is not
found, ensure Cargo’s bin directory (`~/.cargo/bin` by default) is on PATH.
A private repository requires GitHub access; public cloning will work after the
repository is made public.

Next, run `oko lupa install` to download Lupa, the ranking model
([lupa](lupa.md)), or keep using `--no-jev`. To use TypeSafe's hosted Jev
instead, run `oko ranker jev` and `oko auth login` to save your TypeSafe key.
Return to the [quick start](../README.md#quick-start).

## Upgrade

```sh
oko upgrade
```

`oko upgrade` finds the latest release on GitHub, downloads it, and checks it
the way the install script does (the archive against the release's
`SHA256SUMS`, no paths outside its folder, the right version). Then it:

1. points the `oko` command the install script put on your PATH at the new
   release (other installations are left for you to update the way you
   installed them);
2. replaces the copy `oko setup` installed, which every connected project runs,
   so they all use the new version from their next session;
3. reruns the new version's setup, quietly, on every project set up with that
   copy, with the same tools and options, so new hooks and guidance reach them.
   Setup lists each project it sets up in `projects.json` beside that copy; a
   project whose folder is gone is dropped from the list.

Start new agent sessions afterwards; open ones keep the old version until
restarted. With the Jev ranker on macOS, the first run of the new copy may ask
to read your saved TypeSafe key: choose **Always Allow**. Saved credentials are
separate from the binary. If you used Oko with Jev before Lupa became the
default, you stay on Jev; the next `oko setup` you run asks once whether to
switch. Projects set up before 0.7.1 are not on the list: they use the new copy
anyway, but rerun `oko setup` in each once so later upgrades refresh them too.
For a copy set up with `--install-dir`, run `oko upgrade --install-dir` with the
same directory.

**Update notice.** At most once a day, Oko asks GitHub for the latest release
number, nothing else, and says when a newer one is out: after a command you
run in a terminal, and in Claude Code at the start of a session. A failed check
stays silent. There is no check in CI, with `--no-jev`, or with
`OKO_NO_UPDATE_CHECK=1`.

Without `oko upgrade` (before 0.7.1, or for a manual installation): rerun the
install script, then run `oko setup` (with the same `--client`) in each
configured project. For a source installation, update your checkout, rerun
`cargo install`, then rerun setup.

### Prompt hook

`oko setup` also installs a prompt hook (for OpenCode, a small plugin in
`.opencode/plugins/`): when you ask a code question, Oko's answer is in the agent's
context before its first turn, so it skips a round of searching. Other prompts get
nothing. `--no-prefetch` leaves it out. See [the MCP guide](mcp.md) for how it
decides.

### Upgrading to 1.1.0

Run `oko upgrade` (with Homebrew, run `brew upgrade oko` first). For Claude
Desktop, open the new `.mcpb` from [GitHub Releases](https://github.com/bartlomein/oko/releases/latest).

Oko now keeps the index for each folder in a local SQLite file. The first
search after upgrading rebuilds that folder's index once. This can take longer
on large projects. Later searches use less memory and can reuse the index
after a restart. You can leave your existing cache in place.

The [saved index limit](configuration.md#memory) is 4 GiB per folder. If a
folder is too large to index in full, the answer says how many files Oko
left out.

### Upgrading to 1.0.4

Run `oko upgrade` (with Homebrew, run `brew upgrade oko` first). New: Oko's
index has a [memory budget](configuration.md#memory), a quarter of the
computer's memory by default. A very large folder used to fill the machine's
memory; now it is searched in part, and the answer says how much was left out.
Lockfiles, source maps, minified bundles and binary files are no longer read.
Nothing changes for a normal project.

### Upgrading to 1.0.3

Run `oko upgrade` (with Homebrew, run `brew upgrade oko` first). New: Antigravity,
in the app and the `agy` command. Run `oko setup --client antigravity` in a
project, trust the folder if Antigravity asks, and start a new chat. Setup writes
`.agents/mcp_config.json` and `.agents/hooks.json`. Nothing changes for the other
coding tools or Claude Desktop.

### Upgrading to 1.0.2

This release is about [Claude Desktop](#claude-desktop-mcp-bundle). Download the new
`.mcpb` file, open it, add your project folders and save.

- **No key needed.** Oko ranks with Lupa, which downloads when you save.
- **Several folders** instead of one.
- **Code chats** get what Oko finds before Claude starts.
- **Already using Jev there:** a saved key keeps working. Type `lupa` in the Ranker
  field to switch. If Oko stops using Jev after the update, type `jev` and your key.

Nothing changes for the other coding tools. `oko upgrade` (with Homebrew, run
`brew upgrade oko` first) brings them to this version.

### Upgrading to 1.0.1

Run `oko upgrade` (with Homebrew, run `brew upgrade oko` first). It refreshes the
projects you already set up.

- **OpenCode 2 works in full.** `oko setup --client opencode` now covers OpenCode 1
  and 2: Oko answers a code question before the agent's first turn, and its search
  tool is listed directly.
- **Projects with an `opencode.jsonc`** can be set up. That file is left as it is;
  Oko's entry goes in `.opencode/opencode.json`.

Nothing changes for the other coding tools.

### Upgrading to 1.0.0

Run `oko upgrade`. Oko now ranks with [Lupa](lupa.md), a small open model that
runs on your computer: free, no key, and your code is not sent anywhere to be
ranked.

- **New to Oko:** `oko setup` offers to download Lupa (once per computer).
- **Already using Jev:** nothing changes when you upgrade. You stay on Jev, and
  the next `oko setup` you run yourself asks once whether to switch.
  `oko ranker lupa` and `oko ranker jev` switch at any time.
- **Claude Desktop bundle:** still ranks with Jev and asks for a TypeSafe key.

New commands: `oko lupa install|start|stop|status|idle` and `oko ranker`
([commands](commands.md)).

### Upgrading to 0.9.1

Run `oko upgrade`. Nothing changes for coding tools set up with `oko setup`.
New: Homebrew (`brew install bartlomein/tap/oko`), and a macOS MCP Bundle for
Claude Desktop, listed in the official MCP Registry.

### Upgrading to 0.9.0

Run `oko upgrade`. The answer added to a prompt now covers prompts that ask for
several things at once ("where A, where B, and where C"): each part is judged on
its own as well as the whole, so a part's code is less often missed. This adds
one Jev request per part, for such prompts only. Searches between edits re-check
the workspace faster on large repositories. No setup changes.

### Upgrading to 0.8.0

Run `oko upgrade`. New: Cursor. Run `oko setup --client cursor` in a project,
then in Cursor open Customize > MCPs, click oko and turn it on (Cursor adds a
project's MCP servers switched off). Setup writes `.cursor/mcp.json`,
`.cursor/hooks.json`, `.cursor/rules/oko.mdc` and `.cursor/cli.json`. When the
TypeSafe account runs out of credit, Oko now says so plainly instead of a bare
HTTP 402 error. Existing clients keep their setup.

### Upgrading to 0.7.3

Run `oko upgrade`. New: `oko stats` shows what Jev ranking has cost on this
machine (requests, input tokens and price, by day, phase and workspace), from
a local log that holds no questions or code. `OKO_NO_JEV_LOG=1` turns the log
off. Nothing else changes in your configuration.

### Upgrading to 0.7.2

Run `oko upgrade`. Pi 1.0 or later is now supported: run
`oko setup --client pi` in a Pi project to install native MCP configuration,
guidance and the prompt extension. Existing clients keep their setup.

### Upgrading to 0.7.1

Reinstall once with the install script, then rerun `oko setup` in each project:
that lists the project for `oko upgrade`, which from now on does both steps in
one command. Nothing else changes in your configuration.

### Upgrading to 0.7.0

Reinstall, then rerun `oko setup` in each project. Setup now adds the prompt
hook described above, so a code question is answered before the agent's first
turn. In Codex, the first session after setup shows **Hooks need review**:
choose **Trust all and continue** (or use `/hooks` later); Codex asks once per
project. For OpenCode, setup writes `.opencode/plugins/oko-prefetch.js` and adds
it to `.gitignore`. Codex needs 0.148 or later for the hook; setup leaves it out for an older one.
Claude Code needs version 2.1.284 or later for the hook to
run before the first turn of a `claude -p` session. `--no-prefetch` leaves the
hook out. The guidance gains one line: an agent that already has Oko's answer
starts from it instead of searching again.

### Upgrading to 0.6.1

Reinstall, then rerun `oko setup` in each project. The guidance setup writes
changed: agents answer from Oko's excerpts when they cover the question, and ask
Oko for unshown code by name in `symbols` instead of reading whole files.
Nothing else changes in your configuration.

### Upgrading to 0.6.0

Reinstall, then rerun `oko setup` in each project. For Claude Code, setup now
also writes `.claude/settings.local.json` (machine-local, gitignored): an allow
rule for Oko's search and hooks that tell the agent and its subagents that Oko
is loaded and remind a grep for code; `--no-hooks` skips them, and your own
settings in that file are kept. The search tool gains `symbols` (named
definitions, whole), `questions` (several at once) and `mode` (`usages`,
`enumerate`, `unused`); agents discover them from the tool description, and
nothing needs configuring.

### Upgrading to 0.5.1

Reinstall, then rerun `oko setup` in each project that uses Claude Code. Setup
now registers Oko with `"alwaysLoad": true`, so Claude Code loads the search
tool at startup instead of hiding it behind a tool search, and the managed
instructions gain one line: when an agent hands code search to a subagent, it
tells the subagent to use Oko, because subagents do not see project
instructions. Searches sent at the same time now run in parallel, up to four
at once, instead of all but one failing with "Another search is running".

### Upgrading to 0.5.0

Nothing to reconfigure: reinstall, then start a new agent session (rerun
`oko setup` per project if you want it to use the new binary right away). Every
search now makes three Jev requests at once instead of one: the shortlist,
files connected to its strongest matches, and the next keyword matches. Jev
usage per search is about three times what it was, and the wait is the slowest
of the three requests rather than their sum. What the agent is shown is
unchanged; the list of other places worth opening is better. A question that
asks for tests ("where are the tests for X") now returns tests. Each Jev
request carries an `x-oko-phase` header.

### Upgrading to 0.4.0

Rerun setup in each connected project so it uses the new binary and the updated
search guidance: `oko setup` for Codex, `oko setup --client claude` for Claude
Code, `oko setup --client opencode` for OpenCode, or `--client all`. If you
connected Claude Code or OpenCode by hand, run setup once: it takes over the
existing Oko connection, leaves your other settings alone, and adds the guidance
that makes sessions faster in our [benchmark](../README.md#results). Nothing
else changes for existing users.

### Upgrading to 0.3.0

Coding agents need no changes: they read the search tool's text, which is now
smaller. The MCP `search` result is plain text and no longer includes
`structuredContent`, timings, or retrieval metadata. A script that calls the MCP
tool itself and parses that JSON must set `OKO_METRICS_FILE` and read the JSON
line Oko appends there for each search; see the
[MCP reference](mcp.md#timings-and-retrieval-metadata). `oko ask --json` is
unchanged. Rerun `oko setup` in each configured project so Codex uses the new
binary and the updated search guidance in `AGENTS.md`.

## Remove Oko

### From one project

1. In `AGENTS.md` or `CLAUDE.md` (or `AGENTS.override.md`), delete everything
   from `<!-- oko:search:start -->` to `<!-- oko:search:end -->`.
2. Remove what setup added for your tool. If a file holds nothing of your own,
   delete the whole file.

   | Tool | Remove |
   | --- | --- |
   | Claude Code | Run `claude mcp remove --scope local oko` in the project. In `.claude/settings.local.json`: the hooks that mention `oko` and the `mcp__oko__search` permission |
   | Codex | In `.codex/config.toml`: the `[mcp_servers.oko]` and `[mcp_servers.oko.env]` sections and the `UserPromptSubmit` hook with `server = "oko"` |
   | OpenCode | The `oko` entry in `opencode.json` (or `.opencode/opencode.json`), and `.opencode/plugins/oko-prefetch.js` |
   | Pi | The `oko` entry in `.pi/mcp.json`, and `.pi/extensions/oko-prefetch.js` |
   | Cursor | The `oko` entries in `.cursor/mcp.json`, `.cursor/hooks.json` and `.cursor/cli.json`, and `.cursor/rules/oko.mdc` |
   | Antigravity | The `oko` entries in `.agents/mcp_config.json` and `.agents/hooks.json` |

3. Delete the project's entry from `projects.json`, or the next `oko upgrade`
   sets it up again. The file is in `~/Library/Application Support/oko/bin` on
   macOS and `~/.local/share/oko/bin` on Linux.
4. If you like, delete the lines marked `# Oko:` and the paths under them from
   `.gitignore`. Keep `/.env` if you have such a file.

### From your computer

Remove it from your projects first. If you saved a TypeSafe key, run
`oko auth logout`. Then stop Lupa:

```sh
oko lupa stop
```

Delete Oko's folders. They hold Lupa, setup's copy of Oko, your settings and the
search cache:

- macOS: `~/Library/Application Support/oko` and `~/Library/Caches/oko`
- Linux: `~/.local/share/oko`, `~/.config/oko` and `~/.cache/oko`

Last, remove the command itself. With Homebrew, run `brew uninstall oko`. With
the install script, delete `~/.local/bin/oko` and `~/.local/share/oko`.

## Troubleshooting

| Problem | Fix |
| --- | --- |
| `oko: command not found` | Add the installation directory to PATH, or invoke the executable by its full path. |
| macOS blocks the executable | The builds are unsigned. Use [Apple’s per-app approval steps](https://support.apple.com/en-us/102445). |
| Searches come back in keyword order | Lupa is not installed or is still starting. Check `oko lupa status`; run `oko lupa install`. See [lupa](lupa.md). |
| Lupa is slow | Without a graphics card Lupa takes over 10 seconds a search, longer than Oko waits. Switch to Jev with `oko ranker jev` (needs a TypeSafe key). |
| Missing TypeSafe key | Only with the Jev ranker (`oko ranker` shows which is in use). Run `oko auth login`; check `oko auth status` for an overriding shell or `.env` value. |
| Credential store unavailable on Linux | Only with the Jev ranker. Set `TYPESAFE_API_KEY` in the server environment or the project’s ignored `.env`. See [configuration](configuration.md). |
| Could not run `rg --files` | Keep the bundled `rg` beside Oko, or install ripgrep on PATH. Check whether `OKO_RIPGREP` overrides that location. |

## Without changing PATH

You can run the extracted executable directly:

```sh
/absolute/path/to/extracted/oko setup --root /absolute/path/to/project
```

Setup copies Oko and ripgrep to a stable user directory, so its connection
survives deleting the download. Setup does not add an `oko` command to PATH.
Manual client configurations must point to a permanent executable location.

## Platform support

Release CI builds and tests macOS Apple Silicon, macOS Intel, Linux x64, and Linux
ARM64. The Linux binaries require glibc 2.35+; they are not Alpine/musl binaries.
Windows downloads are not provided. See [release details](releasing.md) for the
exact runner baselines and package checks.
