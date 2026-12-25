<p align="center">
  <img src="docs/images/oko.png" alt="Oko: a pixel-art eye with a blue iris" width="200">
</p>

<h1 align="center">Oko</h1>

<p align="center">
  <strong>Help your coding agent find code faster and use fewer tokens.</strong>
</p>

<p align="center">
  <a href="https://github.com/bartlomein/oko/actions/workflows/ci.yml"><img src="https://github.com/bartlomein/oko/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/bartlomein/oko/releases/latest"><img src="https://img.shields.io/github/v/release/bartlomein/oko" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/bartlomein/oko" alt="MIT license"></a>
</p>

Oko gives Claude Code, Codex, Cursor, OpenCode and Pi a better code search. When
you ask your agent about your code, Oko searches first and hands it the best
matches, so the agent spends fewer rounds searching and reading files.

The ranking is done by [Lupa](https://huggingface.co/bartlomein/lupa-68m), a
small open model that runs on your own computer. No account, no key, and your
code is not sent anywhere to be ranked. You can also rank with Jev, OpenAI,
Gemini or Clef, using [your own key](docs/configuration.md#ranking-model).

<p align="center">
  <img alt="Bar chart. GPT-6.2 Sol in opencode, alone and with Oko and Lupa, on SWE-bench Verified, ContextBench and SWE-bench Multilingual. Bugs fixed stays about level; tokens per bug fall 26 to 35 percent; tool calls per bug fall 52 to 62 percent." src="docs/images/lupa-results.png" width="900">
  <br>
  <sub>1,285 bugs from three public benchmarks, GPT-6.2 Sol in opencode. <a href="#results">Results</a> · <a href="https://huggingface.co/datasets/bartlomein/lupa-68m-eval-runs">Every run</a></sub>
</p>

- **Cheaper:** 26–35% fewer tokens and 18–22% lower cost per bug with GPT-6.2 Sol; 17–20% and 10–12% with Gemini 4 Neon.
- **Fewer detours:** 52–62% fewer tool calls with GPT-6.2 Sol, 22–24% with Gemini 4 Neon.
- **Same fixes:** level on SWE-bench Verified; with GPT-6.2 Sol, 4 points higher on ContextBench and 2.4 points lower on SWE-bench Multilingual; no measurable change with Gemini.
- **Local and free:** search and ranking both run on your machine ([privacy](docs/privacy.md)).

## Quick start

```sh
brew install bartlomein/tap/oko
cd your-project
oko setup --client claude     # or codex, cursor, opencode, pi, all
```

Without Homebrew: `curl -fsSL https://raw.githubusercontent.com/bartlomein/oko/main/install.sh | sh`.

Then use your coding tool as usual. The first setup offers to download Lupa,
once per computer (about 1 GB on a Mac, about 6 GB on Linux). Setup connects
your tool to Oko for this project and checks the connection. Run it once per
project; `oko upgrade` keeps everything current (with Homebrew, run
`brew upgrade oko` first).

Lupa needs an Apple-silicon Mac, or Linux with an NVIDIA card. AMD cards aren't
supported yet. Without a supported card, Oko still works with a hosted ranker or
in keyword order; see [Lupa](docs/lupa.md).

<details>
<summary><strong>Codex:</strong> approve Oko's hook once</summary>

The first time you open the project, Codex shows **Hooks need review**. Choose
**Trust all and continue**. If you skipped it, `/hooks` brings it back.
</details>

<details>
<summary><strong>Cursor:</strong> turn Oko on once</summary>

Cursor adds a project's tools switched off. Open **Customize > MCPs**, click
**oko** and turn it on.
</details>

<details>
<summary><strong>Pi:</strong> trust the project</summary>

Pi 1.0 or later. Trust the project when Pi asks, then check `/mcp`.
[Pi setup](docs/clients.md#pi-10-by-hand).
</details>

<details>
<summary><strong>Claude Code, OpenCode:</strong> nothing more to do</summary>

Start a new session after setup.
</details>

<details>
<summary>Platforms, manual install, no-key mode</summary>

macOS (Apple Silicon and Intel) and Linux (ARM64 and x64, glibc 2.35+). The
installer puts `oko` in `~/.local/bin`; add it to your `PATH` if needed.
[Other install options](docs/installation.md) · [Connect a tool by hand](docs/clients.md) ·
[Configuration](docs/configuration.md). To search with no ranking model at all,
add `--no-jev`: keyword order only.
</details>

## Results

The same agent ran each bug twice: alone, and with Oko and Lupa. Each cell is
agent alone → with Oko.

**GPT-6.2 Sol in opencode**

| Benchmark | Bugs fixed | Tokens per bug | Tool calls per bug | Cost per bug |
| --- | --- | --- | --- | --- |
| **SWE-bench Verified** (495 bugs) | 400 → 399 (80.8% → 80.6%) | 79,114 → 53,295 (−33%) | 13.7 → 5.3 (−62%) | 6.2¢ → 4.8¢ (−22%) |
| **ContextBench** (500 bugs, 8 languages) | 297 → 317 (59.4% → 63.4%) | 130,137 → 95,781 (−26%) | 16.4 → 7.9 (−52%) | 8.8¢ → 7.3¢ (−18%) |
| **SWE-bench Multilingual** (290 bugs, average of two runs) | 447 → 433 of 580 tries (77.1% → 74.7%) | 106,159 → 69,370 (−35%) | 15.2 → 6.8 (−55%) | 7.5¢ → 5.9¢ (−22%) |

<sub>opencode 1.18.34 with GPT-6.2 Sol at medium effort, read, glob, grep and edit only, one attempt per bug, December 2026. Our own runs, not leaderboard entries. Setup, limits and how each number is counted are on the <a href="https://huggingface.co/bartlomein/lupa-68m">Lupa model page</a>; every session is in the <a href="https://huggingface.co/datasets/bartlomein/lupa-68m-eval-runs">evaluation runs dataset</a>.</sub>

**Gemini 4 Neon in agy**

| Benchmark | Bugs fixed | Tokens per bug | Tool calls per bug | Cost per bug |
| --- | --- | --- | --- | --- |
| **SWE-bench Verified** (500 bugs) | 433 → 431 (86.6% → 86.2%) | 629k → 514k (−18%) | 22.8 → 17.4 (−24%) | 57.0¢ → 50.4¢ (−12%) |
| **ContextBench** (499 bugs) | 282 → 282 (56.5% → 56.5%) | 715k → 593k (−17%) | 25.7 → 20.1 (−22%) | 61.8¢ → 55.5¢ (−10%) |
| **SWE-bench Multilingual** (299 bugs) | 251 → 248 (83.9% → 82.9%) | 619k → 496k (−20%) | 23.8 → 18.1 (−24%) | 55.2¢ → 48.9¢ (−11%) |

<sub>agy 1.6.2 with `gemini-4-neon-medium`, no web, a shell that can only look at files, one attempt per bug, December 2026. Our own runs.</sub>

Results from Oko 0.9 and earlier are in [older benchmarks](docs/benchmark-results.md).

**Limits:** agents that already search with few calls have less to save, and in
smaller tests some agent and model pairs saved nothing. Changes that touch many
files still need the agent's own exploring.

## Use it from your terminal

```sh
oko ask "where is authentication handled?"
oko ask "how are retries handled?" --json
oko stats                     # what Jev ranking has cost you
```

More in [search options](docs/search.md).

## Commands

| Command | What it is for |
| --- | --- |
| `oko setup` | Connect Oko to a coding tool in a project |
| `oko lupa install` | Download Lupa, the local ranking model (once per computer) |
| `oko lupa status` · `start` · `stop` · `idle` | See or control Lupa; it starts and stops by itself |
| `oko ranker` · `oko ranker jev` | Show or switch the ranking model: Lupa (default), Jev, Clef, OpenAI or Gemini |
| `oko ask "question"` | Search a project from the terminal |
| `oko rank --input items.json "question"` | Rank documents of your own |
| `oko upgrade` | Install the latest Oko release |
| `oko auth login` · `status` · `logout` | Save or remove a TypeSafe key (only for the Jev ranker) |
| `oko stats` | What Jev ranking has cost you |

Every command and its options: [Commands](docs/commands.md), or `oko --help`.

## How it works

Oko searches your project locally (keywords, symbols and file structure), then
asks [Lupa](docs/lupa.md), a small model running on your machine, which of the
candidates actually answer the question, and returns those excerpts with exact
line numbers. Oko starts Lupa when a search needs it and Lupa stops itself after
an hour without one. `oko setup` connects it to your tool as an MCP server, adds short
guidance to the instructions your tool reads, and installs a hook that answers a
code question as you send it.
[What setup changes](docs/mcp.md#set-up-a-project) · [Privacy](docs/privacy.md).

## Documentation

| I want to… | Guide |
| --- | --- |
| Install, upgrade or troubleshoot | [Installation](docs/installation.md) |
| See every command and its options | [Commands](docs/commands.md) |
| Connect a tool by hand, or understand the MCP tool | [Client setup](docs/clients.md) · [MCP reference](docs/mcp.md) |
| Install, start or stop Lupa, the local ranking model | [Lupa](docs/lupa.md) |
| Configure keys, `.env` or caching | [Configuration](docs/configuration.md) |
| Capture ranking, response-fitting and session-memory decisions locally | [Diagnostic capture](docs/diagnostics.md) |
| Search from the terminal, or rank my own documents | [Search](docs/search.md) · [Document ranking](docs/ranking.md) |
| See benchmarks of Oko 0.9 and earlier | [Older benchmarks](docs/benchmark-results.md) |
| Know what leaves my machine | [Privacy](docs/privacy.md) |

## Contributing

Bug reports and ideas are welcome: [open an issue](https://github.com/bartlomein/oko/issues)
with your OS and `oko --version`, without keys or private code. To build and
test, see [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[MIT](LICENSE). Dependency attributions are in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
