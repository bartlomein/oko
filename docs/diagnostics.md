# Local diagnostic capture

Set `OKO_DIAGNOSTICS_DIR` on an Oko process built from this source to capture why
code reached, or disappeared from, an answer. Capture is off unless this variable
is set. It does not change ranking policies, response limits, or the Lupa fitting
switch. It works with Lupa, Jev, and local keyword search.

```sh
OKO_DIAGNOSTICS_DIR="$HOME/.local/state/oko/diagnostics" oko mcp --root /path/to/project
```

For an MCP client, add that environment variable to the **Oko server's existing
environment** and restart its server. Preserve its other settings. A separately
launched hook process also needs the variable. An already running server will not
pick up a later environment change. Unset the variable and restart to stop capture.

The variable enables sensitive local diagnostics, separate from the existing Jev
usage log. Files can contain complete prompts, source code, file paths, session
identifiers, candidate documents, and answers. Configured provider keys,
authorization headers, raw provider error messages, and environment dumps are not
recorded. Secrets already present in a question or source file **can be captured**.
Do not publish these files without reviewing them.

## What gets captured

1. **Input and retrieval:** normalized questions, routing decisions, source chunk
   hashes, keyword and focused shortlists, pinned names, extra candidates, and
   recovery/fallback decisions.
2. **Ranking:** exact generated ranking request bodies, safe backend policy,
   candidate identities and text, every normalized score, accepted results,
   request-budget omissions, response hashes, status, and timings. Provider
   responses retain ranking fields only; arbitrary echoed fields are omitted.
3. **Context construction:** winners, pins and runners-up; complete packet snapshots
   including normally private state; budget iterations; dropped excerpts; growth
   trials; refill trials; and notes removed to fit. Growth and refill are recorded
   separately from the byte cap.
4. **Session memory:** before/after state, expiration, duplicate-prompt decisions,
   listing suppression, excerpt stubs, and whether concurrent searches forbid
   stubbing. Multiple questions and parallel ranking workers share their request's
   trace; separate MCP requests have separate traces.
5. **Outputs and lifecycle:** exact successful MCP result values and their byte
   lengths/hashes, hook stdout where emitted by the Rust process, prompt-hook
   wrapping, errors, and request/command completion. Error result text is omitted;
   its hash and length remain.

`mcp.return` means the value was returned to Oko's MCP transport. It does **not**
prove the client received, retained, or showed it to the agent. Rust hook stdout
capture likewise does not prove client consumption. JavaScript client-side hook
delivery and the agent's later reads, edits, success, and total token usage need
the client's own logs. Response bytes are not a token count.

## Storage and limits

Each process creates a new `oko-<session>/events.jsonl` under the chosen directory.
On Unix, the process directory is private (`0700`), and its file is `0600`.
Oko does not change permissions on an existing parent directory or overwrite an
existing capture file. The capture destination itself cannot be a symlink.

| Setting | Default | Accepted values |
| --- | --- | --- |
| `OKO_DIAGNOSTICS_DIR` | unset / off | Local directory; empty also disables |
| `OKO_DIAGNOSTICS_MAX_BYTES` | 134217728 (128 MiB) | 65536 through 1073741824 bytes per process |
| `OKO_DIAGNOSTICS_EVENT_MAX_BYTES` | 8388608 (8 MiB) | 1024 through 33554432 bytes, additionally capped by the process limit |

The writer allows up to 1024 queued events and 64 MiB of queued serialized data,
so bursts of small fitting events have room without allowing unbounded memory.
It never waits for disk writes during an event.
Serialization and hashing still run on the caller, so enabled capture affects
timings. Use it to diagnose behavior; compare speed/token performance later with
the same capture settings in both arms, or with capture off.

Oversized events, a full queue, and file limits produce explicit loss/incomplete
records. Reaching the process cap stops capture for that process; it does not stop
search. I/O/configuration failures leave search working and issue a brief stderr
warning. Normal exit waits at most two seconds for a checkpoint. Forced termination
or disk failure can leave the last event or request incomplete.

The cap applies **per process**, not across all runs. Old captures are never
automatically removed. Review disk usage and remove captures you no longer need.

## Inspect a capture

From this source checkout:

```sh
python3 scripts/inspect-diagnostics.py "$HOME/.local/state/oko/diagnostics"
python3 scripts/inspect-diagnostics.py /path/to/events.jsonl --json
```

The inspector reads only the paths supplied, or their immediate
`oko-*/events.jsonl` children. Its summary does not print prompts or source code.
Exit status is `0` for a complete capture, `2` for incomplete, and `1` for invalid.
An actively running capture without a final checkpoint is expected to be incomplete.

An intact file is not enough: check loss counters, missing event sequences, open
spans, and a matching `mcp.return` for every `mcp.received.begin`. A receipt span
ends before the asynchronous search starts. A checkpoint covers events received
before it, not unfinished work or future events.

## Diagnosis and replay limits

Find one request's `trace`, inspect `ranking.outcome` and `context.build_input`,
then compare `context.fit.begin`, fitting/growth/refill events, `context.final`,
and `mcp.return`. This separates retrieval misses, low scores, dropped context,
and session suppression. Binary hashes identify the executable used; candidate
text and hashes identify the source evidence used.

The packet snapshots retain the private state needed to investigate and recreate
fitting, growth, and refill. This is a diagnostic capture format, not a standalone
replay command. A replay of retrieval or initial context construction also needs
the matching repository snapshot: hashes cannot reconstruct missing file contents.
Do not treat a capture with losses as a full record, or use real-work diagnostic
code as model-training data.
