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

This downloads about 1 GB, once per computer, into one folder that every
project shares. It needs [uv](https://docs.astral.sh/uv/) or Python 3.10 or
newer; Oko makes a Python environment of its own and does not touch yours.
Running the command again is safe: finished parts are reused.

| | |
|---|---|
| macOS with an Apple chip | Runs on the Mac's GPU. |
| Linux with an NVIDIA card | Runs on the card. |
| No graphics card | Runs on the processor, which is slow. Oko tells you when this is the case. |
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

To use another ranker instead, set `OKO_RERANKER` where your coding agent
starts: `jev` for TypeSafe's hosted Jev (needs a key, see
[configuration](configuration.md)), or `rerank-api` with `OKO_RERANKER_URL` for
any server that speaks the Cohere/Jina rerank API. With a server URL of your
own, Oko installs, starts and stops nothing.

## Settings

| Setting | What it does |
|---|---|
| `OKO_LUPA_IDLE_MINUTES` | Minutes without a search before Lupa stops, for this one process. Wins over `oko lupa idle`. `0` is never. |
| `OKO_LUPA_AUTOSTART=0` | Oko never starts Lupa by itself; use `oko lupa start`. |
| `OKO_LUPA_HOME` | The folder Lupa is installed in. Default: `oko/lupa` under your user data folder. |

## What is in the folder

`venv/` (Python and PyTorch), `model/` (the weights, checked against a known
SHA-256 after download), `server/` (the script Oko runs), `server.log` (what
the server printed last time it started) and `settings.json` (your `idle`
choice). Deleting the folder removes Lupa; `oko lupa install` brings it back.

The server listens on `127.0.0.1:8732` only and makes no network calls.
