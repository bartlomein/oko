# Lupa

[← Back to Oko](../README.md)

Lupa is the model that ranks Oko's search results. It is free, open
(Apache-2.0) and runs on your computer: your code is not sent anywhere to be
ranked. Oko downloads it once and starts it when a search needs it.

## Install

`oko setup` offers the download the first time. You can also run it yourself:

```sh
oko lupa install
```

This downloads once per computer, into one folder that every project shares:
about 1 GB on a Mac, about 6 GB on Linux (PyTorch's NVIDIA libraries are most
of it). Nothing has to be installed first: Oko uses your
[uv](https://docs.astral.sh/uv/) if you have it, and otherwise downloads a
private copy that brings its own Python. It does not touch your Python.
Running the command again is safe: finished parts are reused.

| | |
|---|---|
| macOS with an Apple chip | Runs on the Mac's GPU: about a second a search. |
| Linux with an NVIDIA card | Runs on the card: a fraction of a second a search. |
| No graphics card, or an AMD or Intel one on Linux | Runs on the processor: 10 to 15 seconds a search on a fast desktop, longer than Oko waits, so most searches come back in keyword order. `oko lupa install` says so; with a TypeSafe key saved it switches you to Jev, and without one it tells you how. |
| Windows | Not supported yet. |

## On and off

You do not start or stop Lupa yourself.

- **On:** the first search starts it. Loading takes about ten seconds; a search
  typed in a terminal waits for it, and an agent's first prompt goes on without
  it and finds it running on the next one.
- **Off:** it stops itself after an hour without a search, and the next search
  starts it again.

To change the hour:

```sh
oko lupa idle        # show the current choice
oko lupa idle 120    # stay on for two hours without a search
oko lupa idle never  # stay on until `oko lupa stop`
```

The choice is saved for every project and applies at once.

For control by hand:

```sh
oko lupa status  # installed? running? on which device?
oko lupa start
oko lupa stop
```

## Without Lupa

Until Lupa is installed, searches still work and come back in keyword order.
`oko ask` and `oko setup` say so; nothing fails.

An agent is told the same thing in its search results, with the one command
to pass on to you.

## Lupa or Jev

```sh
oko ranker       # show which model ranks your results
oko ranker jev   # TypeSafe's hosted Jev (needs a key, see configuration)
oko ranker lupa  # back to Lupa
```

The choice is saved once and applies to every project, including agents that
are already running. Run `oko setup` again in a project afterwards so its
instructions match the ranker.

If you used Oko with Jev before Lupa became the default, nothing changes when
you upgrade: you stay on Jev, and the next `oko setup` you run yourself asks
once whether you want to switch.

Clef, OpenAI and Gemini work too, with your own keys: see
[configuration](configuration.md#ranking-model).

`OKO_RERANKER` in the environment wins over the saved choice. It also takes
`rerank-api` with `OKO_RERANKER_URL`, for any server that speaks the
Cohere/Jina rerank API ([configuration](configuration.md)). With a server URL
of your own, Oko installs, starts and stops nothing.

## Settings

| Setting | What it does |
|---|---|
| `OKO_LUPA_IDLE_MINUTES` | Minutes without a search before Lupa stops, for this one process. Wins over `oko lupa idle`. `0` is never. |
| `OKO_LUPA_DEVICE` | `cuda`, `mps` or `cpu`: where Lupa runs, instead of its own pick. |
| `OKO_LUPA_AUTOSTART=0` | Oko never starts Lupa by itself; use `oko lupa start`. |
| `OKO_LUPA_HOME` | The folder Lupa is installed in. Default: `oko/lupa` under your user data folder. |
| `OKO_CONFIG_DIR` | The folder `oko ranker` saves its choice in. Default: `oko` under your user configuration folder. |

## What is in the folder

`venv/` (Python and PyTorch), `model/` (the weights, checked against a known
SHA-256 after download), `server/` (the script Oko runs), `server.log` (what
the server printed last time it started) and `settings.json` (your `idle`
choice). If you had no uv, also `uv/` and `python/`, Oko's private copies. Deleting the folder removes Lupa; `oko lupa install` brings it back.

The server listens on `127.0.0.1:8732` only and makes no network calls.
