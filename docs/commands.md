# Commands

[← Back to Oko](../README.md)

Every Oko command, with the help text the tool itself prints. This page is generated
(`scripts/render-commands.py`); to change it, change the help text.

| Command | What it is for | More |
| --- | --- | --- |
| [`oko setup`](#oko-setup) | Connect Oko to a coding tool in a project | [mcp](mcp.md#set-up-a-project) |
| [`oko lupa`](#oko-lupa) | Install, start or stop Lupa, the local ranking model | [lupa](lupa.md) |
| [`oko ranker`](#oko-ranker) | Show or switch the model that ranks results: Lupa, Jev, Clef or OpenAI | [configuration](configuration.md#ranking-model) |
| [`oko upgrade`](#oko-upgrade) | Install the latest Oko release | [installation](installation.md) |
| [`oko auth`](#oko-auth) | Save or remove a TypeSafe key (only for the Jev ranker) | [configuration](configuration.md) |
| [`oko stats`](#oko-stats) | What Jev ranking has cost you | [configuration](configuration.md) |
| [`oko mcp`](#oko-mcp) | The server your coding tool talks to | [mcp](mcp.md) |
| [`oko ask`](#oko) | Search a project from the terminal | [search](search.md) |
| [`oko rank`](#oko) | Rank documents of your own | [ranking](ranking.md) |
| [`oko benchmark`](#oko) | Time search on a repository | [benchmarks](benchmarks.md) |

## oko

```text
Usage: oko setup [--client codex|claude|opencode|pi|cursor|antigravity|all] [--root DIRECTORY] [--no-jev]
       oko upgrade
       oko mcp [--root DIRECTORY] [--no-jev]
       oko auth login|status|logout
       oko lupa install|start|stop|status|idle [MINUTES|never]
       oko ranker [lupa|jev|clef|clef-2|clef-flash|openai|gemini]
       oko ask [--deep [--max-steps N]] [--intent implementation|explanation|general|callers] [--json] [--no-jev] "question"
       oko rank --input items.json [--intent general|implementation|explanation] [--json] [--no-jev] "question"
       oko stats [--days N] [--json]
       oko benchmark --repo /path/to/repository [--repeats 1]
       oko benchmark-items [--repeats 1]

Each command explains itself: oko setup --help, oko lupa --help, and so on.
Lupa, a model on this computer, ranks the results: oko lupa install (once), no key needed.
oko ranker jev uses TypeSafe's hosted Jev instead, which needs a key: oko auth login, TYPESAFE_API_KEY or .env.
--intent defaults to implementation for ask, general for rank.
--deep lets Jev choose further searches and reads; --max-steps optionally caps local actions.
--no-jev skips intent-based reranking and uses lexical code search or preserves supplied item order.
```

## oko setup

```text
Usage: oko setup [--client codex|claude|opencode|pi|cursor|antigravity|all] [--root DIRECTORY]
                 [--no-jev] [--no-instructions] [--no-hooks] [--no-prefetch]
                 [--install-dir DIRECTORY] [--quiet]

Set up Oko in the chosen project (default: current directory) for one or more
coding tools (default: codex; separate several with commas, or use all).
Installs a stable copy, checks MCP, then connects each tool:
  codex     updates .codex/config.toml
  claude    runs `claude mcp add-json --scope local` (needs the claude command)
  opencode  updates opencode.json (OpenCode 1 and 2)
  pi        updates .pi/mcp.json (Pi 1.0+)
  cursor    updates .cursor/mcp.json, .cursor/hooks.json and .cursor/cli.json
  antigravity  updates .agents/mcp_config.json and .agents/hooks.json
Adds a managed search section to the instructions each tool reads (AGENTS.md,
and CLAUDE.md for Claude Code) unless --no-instructions is set.
For Claude Code it also adds hooks and a permission rule in
.claude/settings.local.json so the agent and its subagents know Oko is loaded.
For all six it adds a prompt hook through which Oko answers a code question
before the agent's first turn (--no-prefetch skips that one; --no-hooks skips
every hook).
--no-jev sets up local-only search without credentials or network calls.
--install-dir overrides the per-user application bin directory; `oko upgrade`
refreshes every project set up with the copy there.
--quiet prints only errors.
```

## oko lupa

```text
Usage: oko lupa install        Download Lupa (once per computer: about 1 GB on a Mac, 6 GB on Linux) and start it
       oko lupa start          Start Lupa's server if it is not running
       oko lupa stop           Stop the server Oko started
       oko lupa status         Say whether Lupa is installed and running
       oko lupa idle [MINUTES|never]
                               Show or set how long Lupa stays on without a search (default 60)

Lupa is the local model that ranks Oko's search results. Oko starts it by itself when a search needs it, and it stops itself after an hour without a search.
```

## oko ranker

```text
Usage: oko ranker          Show which model ranks your search results
       oko ranker lupa     Use Lupa: free, runs on this computer
       oko ranker jev      Use Jev: TypeSafe's hosted model, needs a key
       oko ranker clef     Use Clef: Cloudflare's hosted model (clef-2: the newer one, clef-flash: the smaller one)
       oko ranker openai   Use OpenAI's Decisions API
       oko ranker gemini   Use Google's Gemini Decision 2

The choice is saved once and applies to every project. OKO_RERANKER in the environment wins over it.
```

## oko upgrade

```text
Usage: oko upgrade [--install-dir DIRECTORY]

Installs the latest Oko release: downloads it, verifies its checksum, replaces
the `oko` command the installer put on your PATH and the copy `oko setup`
installed (default: the per-user application bin directory, or --install-dir),
then refreshes every project set up with that copy. Start new agent sessions
afterwards; open ones keep the old version until restarted.
```

## oko auth

```text
Usage: oko auth login
       oko auth status
       oko auth logout

Login securely prompts for a TypeSafe AI key and replaces the saved key.
Priority: environment > current directory .env > OS credential store.
Logout removes the saved copy only; revoke the key through TypeSafe if needed.
```

## oko stats

```text
Usage: oko stats [--days N] [--json]

Summarises the Jev requests this machine made in the last N days (default 30, UTC days):
calls, failures, input tokens and their cost at TypeSafe's list price, by day,
phase and workspace. The log holds no questions, code or keys.
OKO_JEV_LOG_DIR moves it; OKO_NO_JEV_LOG=1 turns logging off.
```

## oko mcp

```text
Usage: oko mcp [--root DIRECTORY] [--no-jev]

Starts a local MCP server over stdin/stdout. Root defaults to the current directory.
Searches are restricted to that workspace. Credentials come from the server environment,
the root's .env, or the OS credential store. --no-jev is local-only mode.
The workspace is prepared in the background at startup; set OKO_NO_PREWARM=1 to wait for the first search.
Set OKO_METRICS_FILE to append per-search timings and retrieval metadata as JSON lines.
```
