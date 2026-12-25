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
you ask your agent about your code, Oko has already found the relevant source,
so the agent spends fewer rounds searching and reading files it does not need.

The ranking is done by [Lupa](https://huggingface.co/bartlomein/lupa-68m), a
small open model that runs on your own computer. No account, no key, and your
code is not sent anywhere to be ranked.

<p align="center">
  <img alt="Bar chart. The same coding agent alone and with Oko and Lupa on SWE-bench Verified, ContextBench and SWE-bench Multilingual. Bugs fixed stays about level; tokens per bug fall 26 to 35 percent; tool calls per bug fall 52 to 62 percent." src="docs/images/lupa-results.png" width="900">
  <br>
  <sub>1,285 bugs from three public benchmarks, the same agent with and without Oko. <a href="#results">Results</a> · <a href="https://huggingface.co/datasets/bartlomein/lupa-68m-eval-runs">Every run</a></sub>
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

Lupa wants an Apple-silicon Mac or Linux with an NVIDIA card. Without a graphics
card it is too slow, and Oko says so; see [Lupa](docs/lupa.md).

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

### Earlier results, with the Jev ranker

Before Lupa, Oko ranked with [Jev](https://typesafe.ai/), TypeSafe AI's hosted
model, which is still available (`oko ranker jev`). These were measured with Jev
on Oko 0.9 and earlier. The same task given to the same coding tool twice, once
with its own search and once with Oko, in the same run. Means per session.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/agent-sessions-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="docs/images/agent-sessions-light.svg">
    <img alt="Bar chart: with Oko and the Jev ranker, Claude Code spends 47% less time, 44% fewer tokens and 89% fewer tool calls; Codex 26%, 43% and 80%; OpenCode 47%, 43% and 87%; Pi 51%, 33% and 85%; Cursor 6%, 40% and 65%." src="docs/images/agent-sessions-light.svg" width="760">
  </picture>
  <br>
  <sub>Nine coding tasks on Astro, HTTPX and ripgrep, three runs each. <a href="docs/benchmark-results.md#agent-sessions">Method</a></sub>
</p>

| Coding tool | Time | Tokens | Tool calls | Tasks passed (without → with) |
| --- | --- | --- | --- | --- |
| Claude Code | **47% less**<br><sub>12.1 → 6.4 s</sub> | **44% less**<br><sub>24,271 → 13,627</sub> | **89% less**<br><sub>3.5 → 0.4</sub> | 19 → 20 of 20 |
| Codex | **26% less**<br><sub>13.8 → 10.2 s</sub> | **43% less**<br><sub>45,395 → 26,004</sub> | **80% less**<br><sub>3.0 → 0.6</sub> | 20 → 20 of 20 |
| OpenCode | **47% less**<br><sub>18.0 → 9.6 s</sub> | **43% less**<br><sub>13,196 → 7,528</sub> | **87% less**<br><sub>3.7 → 0.5</sub> | 21 → 21 of 21 |
| Pi | **51% less**<br><sub>16.7 → 8.2 s</sub> | **33% less**<br><sub>9,737 → 6,495</sub> | **85% less**<br><sub>3.6 → 0.5</sub> | 20 → 21 of 21 |
| Cursor | **6% less**<br><sub>52.3 → 49.2 s</sub> | **40% less**<br><sub>182,940 → 109,520</sub> | **65% less**<br><sub>8.0 → 2.8</sub> | 26 → 24 of 27 |

<sub>Models: Claude Sonnet 5.5 (Claude Code), GPT-6.1 Sol (Codex, OpenCode, Pi), Grok 4.7 High (Cursor), at their default or low effort. Cursor's row is from its own run on the previous release; the others are from October 2026. Each tool counts tokens its own way, so compare within a row. Small benchmark; your results will vary. [Method, per-task results and caveats](docs/benchmark-results.md#agent-sessions) · [raw data](benchmarks/published/).</sub>

### Other benchmarks, with the Jev ranker

| Benchmark | What it tests | Oko | Best comparison |
| --- | --- | --- | --- |
| [Sense's agent benchmark](docs/benchmark-results.md#senses-agent-benchmark-against-sense) | Six multi-step tasks, Claude Opus 4.7, run against Sense the same evening | Found **88%** of the locations to cite, at **half the cost** | Sense: 63% |
| [Agent Retrieval Bench](docs/benchmark-results.md#agent-retrieval-bench) | 345 tasks: find the files a developer needs next | Right file ranked first most often: **0.40**, [checked by the benchmark's maintainers](https://github.com/eyuansu62/agent-retrieval-bench/blob/main/docs/community_results.md#oko) | Best published method: 0.24 |
| [SWE-Explore](docs/benchmark-results.md#swe-explore) | 848 real issues: rank the code fixing agents needed | One search ranks it within the range of agents that explore for many turns: **0.82** | Agents: 0.72–0.95 |

## Where Oko helps less

- **Without a graphics card, Lupa is too slow.** A search takes over 10 seconds on a processor alone, longer than Oko waits. `oko lupa install` says so and points you to Jev.
- **It saves tokens, not always fixes.** On SWE-bench Multilingual with GPT-6.2 Sol the fix rate was 2.4 points lower with Oko.
- **Agents that already search with few calls have less to save.** Gemini 4 Neon in Google's `agy` saved 17–20% of tokens, against 26–35% for GPT-6.2 Sol in opencode. In smaller tests with other agents and models the saving was smaller, and in some there was none.
- **Cursor's own search is already fast,** so Oko saves less time there: mostly tokens and tool calls.
- **Duplicated code can mislead it.** When two files hold identical copies of a function, Oko may show the wrong one first; one Astro edit task in our benchmark fails this way.
- **Big changes across many files:** one search returns five places, so an issue touching many files still needs the agent's own exploring.

## Use it from your terminal

```sh
oko ask "where is authentication handled?"
oko ask "how are retries handled?" --json
oko stats                     # what ranking has cost you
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
| See every benchmark and how it was run | [Benchmark results](docs/benchmark-results.md) |
| Know what leaves my machine | [Privacy](docs/privacy.md) |

## Contributing

Bug reports and ideas are welcome: [open an issue](https://github.com/bartlomein/oko/issues)
with your OS and `oko --version`, without keys or private code. To build and
test, see [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[MIT](LICENSE). Dependency attributions are in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
