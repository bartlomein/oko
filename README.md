<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/oko-dark.svg">
    <img src="docs/images/oko-light.svg" alt="Oko, a green eye with a terminal prompt inside angle brackets" width="200">
  </picture>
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

Oko gives Claude Code, Codex, Cursor, OpenCode, Pi and Antigravity a better code search. When
you ask your agent about your code, Oko searches first and hands it the best
matches, so the agent spends fewer rounds searching and reading files.

The ranking is done by [Lupa](https://huggingface.co/bartlomein/lupa-68m), a
small open model that runs on your own computer. No account, no key, and your
code is not sent anywhere to be ranked. You can also rank with Jev, OpenAI,
Gemini or Clef, using [your own key](docs/configuration.md#ranking-model).

**[Try the demo](https://huggingface.co/spaces/bartlomein/lupa-demo)**

<p align="center">
  <img alt="Bar chart. GPT-6.2 Sol in opencode, alone and with Oko and Lupa, on SWE-bench Verified, ContextBench and SWE-bench Multilingual. Bugs fixed stays about level; tokens per bug fall 26 to 35 percent; tool calls per bug fall 52 to 62 percent." src="docs/images/lupa-results.png" width="900">
  <br>
  <sub>1,285 bugs from three public benchmarks, GPT-6.2 Sol in opencode. <a href="#results">Results</a> · <a href="https://huggingface.co/datasets/bartlomein/lupa-68m-eval-runs">Every run</a></sub>
</p>

With GPT-6.2 Sol, the agent used 26–35% fewer tokens and 52–62% fewer tool calls,
and each bug cost 18–22% less. It fixed about as many bugs on SWE-bench Verified
(399 against 400), 4 points more on ContextBench and 2.4 points fewer on SWE-bench
Multilingual. With Gemini 4 Neon the savings were smaller: 17–20% of tokens.

## Quick start

```sh
brew install bartlomein/tap/oko
```

Homebrew asks you to confirm any tool outside its main list. Type `y` to continue.

```sh
cd your-project
oko setup --client opencode     # or claude, codex, cursor, pi, antigravity, all
```

Without Homebrew: `curl -fsSL https://raw.githubusercontent.com/bartlomein/oko/main/install.sh | sh`.

**Using the Claude Desktop app?** You don't need a terminal. Download the `.mcpb`
file from the [latest release](https://github.com/bartlomein/oko/releases/latest),
open it, pick your project folders and save. It works in chats and Code chats, on
a Mac. [More about it](docs/installation.md#claude-desktop-mcp-bundle)

Then use your coding tool as usual. The first setup offers to download Lupa,
once per computer (about 1 GB on a Mac, about 6 GB on Linux). Setup connects
your tool to Oko for this project and checks the connection. Run it once per
project; `oko upgrade` keeps everything current (with Homebrew, run
`brew upgrade oko` first).

Lupa needs an Apple-silicon Mac, or Linux with an NVIDIA card. AMD cards aren't
supported yet. Without a supported card, Oko still works with a hosted ranker or
in keyword order; see [Lupa](docs/lupa.md).

Setup adds an MCP connection, a short section in `AGENTS.md` or `CLAUDE.md`, and a
hook that searches when you send a code question.
[What it changes](docs/mcp.md#set-up-a-project) · [How to remove it](docs/installation.md#remove-oko)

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
<summary><strong>Antigravity:</strong> trust the folder</summary>

Works in the app and the `agy` command. Trust the project's folder when
Antigravity asks, then start a new chat.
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
<summary>Platforms, manual install, keyword-only mode</summary>

macOS (Apple Silicon and Intel) and Linux (ARM64 and x64, glibc 2.35+). The
installer puts `oko` in `~/.local/bin`; add it to your `PATH` if needed.
[Other install options](docs/installation.md) · [Connect a tool by hand](docs/clients.md) ·
[Configuration](docs/configuration.md). For keyword order with no
ranking model at all, run setup with `--no-jev`.
</details>

## Example

In the source of [Requests](https://github.com/psf/requests), an agent asks Oko
"where is the netrc password looked up?" The first result, shortened here:

```text
src/requests/utils.py:231-280 (complete definition)
231  def get_netrc_auth(
232      url: _t.UriType, raise_errors: bool = False
233  ) -> tuple[str, str] | None:
234      """Returns the Requests tuple auth for a given url from netrc."""
…
248          netrc_path = None
249  
250          for f in netrc_locations:
251              loc = os.path.expanduser(f)
252              if os.path.exists(loc):
253                  netrc_path = loc
254                  break
…
266          try:
267              _netrc = netrc(netrc_path).authenticators(host)
268              if _netrc and any(_netrc):
269                  # Return with login / password
270                  login_i = 0 if _netrc[0] else 1
271                  return (_netrc[login_i] or "", _netrc[2] or "")
…
```

The agent gets the code itself with real line numbers, so it can often skip opening
the file. You can run the same search from your terminal:

```sh
oko ask "where is the netrc password looked up?"
```

More in [search options](docs/search.md).

## Results

The same agent worked on the same bugs alone, and with Oko and Lupa.

<details>
<summary><strong>Full numbers</strong></summary>

Each cell is agent alone → with Oko.

**GPT-6.2 Sol in opencode**

| Benchmark | Bugs fixed | Tokens per bug | Tool calls per bug | Cost per bug |
| --- | --- | --- | --- | --- |
| **SWE-bench Verified** (495 bugs) | 400 → 399 (80.8% → 80.6%) | 79,113 → 53,294 (−33%) | 13.7 → 5.3 (−62%) | 6.2¢ → 4.8¢ (−22%) |
| **ContextBench** (500 bugs, 8 languages) | 297 → 317 (59.4% → 63.4%) | 130,137 → 95,781 (−26%) | 16.4 → 7.9 (−52%) | 8.8¢ → 7.3¢ (−18%) |
| **SWE-bench Multilingual** (290 bugs, average of two runs) | 447 → 433 of 580 tries (77.1% → 74.7%) | 106,159 → 69,370 (−35%) | 15.2 → 6.8 (−55%) | 7.5¢ → 5.9¢ (−22%) |

<sub>opencode 1.18.34 with GPT-6.2 Sol at medium effort, read, glob, grep and edit only, one attempt per bug in each run, December 2026. Percentages use unrounded values. Our own runs, not leaderboard entries. Setup, limits and how each number is counted are in <a href="https://huggingface.co/datasets/bartlomein/lupa-68m-eval-runs/blob/main/EVALUATION.md">how Lupa was tested</a>; every session is in the <a href="https://huggingface.co/datasets/bartlomein/lupa-68m-eval-runs">evaluation runs dataset</a>.</sub>

**Gemini 4 Neon in agy**

| Benchmark | Bugs fixed | Tokens per bug | Tool calls per bug | Cost per bug |
| --- | --- | --- | --- | --- |
| **SWE-bench Verified** (500 bugs) | 433 → 431 (86.6% → 86.2%) | 629k → 514k (−18%) | 22.8 → 17.4 (−24%) | 57.0¢ → 50.4¢ (−12%) |
| **ContextBench** (499 bugs) | 282 → 282 (56.5% → 56.5%) | 715k → 593k (−17%) | 25.7 → 20.1 (−22%) | 61.8¢ → 55.5¢ (−10%) |
| **SWE-bench Multilingual** (299 bugs) | 251 → 248 (83.9% → 82.9%) | 619k → 496k (−20%) | 23.8 → 18.1 (−24%) | 55.2¢ → 48.9¢ (−11%) |

<sub>agy 1.6.2 with `gemini-4-neon-medium`, no web, a shell that can only look at files, one attempt per bug, December 2026. Our own runs.</sub>
</details>

Results from Oko 0.9 and earlier are in [older benchmarks](docs/benchmark-results.md).

**Limits:** agents that already search with few calls have less to save, and in
smaller tests some agent and model pairs saved nothing. With Claude Code and
Opus 5.5, on 500 bugs, it made 18% fewer tool calls but wasn't really faster or
cheaper. Changes that touch many files still need the agent's own exploring.

## Commands

| Command | What it is for |
| --- | --- |
| `oko setup` | Connect Oko to a coding tool in a project |
| `oko ask "question"` | Search a project from the terminal |
| `oko ranker` | Show or switch the ranking model |
| `oko lupa status` | See whether Lupa is installed and running |
| `oko upgrade` | Install the latest Oko release |

[All commands](docs/commands.md), or `oko --help`.

## How it works

Oko searches your project locally (keywords, symbols and file structure), then
asks [Lupa](docs/lupa.md) (or another ranking model you pick) which of the
candidates actually answer the question, and returns those excerpts with exact
line numbers. Oko starts Lupa when a search needs it and Lupa stops itself after
an hour without one. `oko setup` connects it to your tool as an MCP server, adds short
guidance to the instructions your tool reads, and installs a hook that answers a
code question as you send it.
[What setup changes](docs/mcp.md#set-up-a-project).

<p align="center">
  <a href="https://tyrpien.com/videos/oko-lupa.mp4"><img src="docs/images/oko-lupa-demo.png" width="680" alt="Play the 16-second demo of Oko finding code with BM25 and Lupa ranking the matches for the agent"></a>
</p>

## Documentation

[Installation](docs/installation.md) · [Commands](docs/commands.md) ·
[Client setup](docs/clients.md) · [MCP reference](docs/mcp.md) · [Lupa](docs/lupa.md) ·
[Configuration](docs/configuration.md) · [Search](docs/search.md)

## Contributing

Bug reports and ideas are welcome: [open an issue](https://github.com/bartlomein/oko/issues)
with your OS and `oko --version`, without keys or private code. To build and
test, see [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[MIT](LICENSE). Dependency attributions are in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
