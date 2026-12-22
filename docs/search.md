# Search reference

[← Back to Oko](../README.md)

## Code search

Oko discovers files with `rg --files`, reads UTF-8 text files up to 256 KiB
(files of a parsed language up to 1 MiB, indexed by their definitions only),
rejects binary/invalid UTF-8 content, and builds a deterministic shortlist.
Definitions the question names by identifier are always candidates; see
"Names" in [mcp.md](mcp.md).
Search splits snake_case and camelCase names, ignores common question words,
and matches English word forms using the Porter stemmer.

Candidates use BM25 with `k1=1.2` and `b=0.75`: uncommon query words carry
more weight, repeated words have diminishing returns, and document length is
normalized. Two rankings select up to 120 local candidates each: content/path
matches (`content + 0.3 * path`) and the same evidence boosted by function names.
Reciprocal rank fusion (`k=60`) merges their positions into a shortlist of up to
60 candidates. A bounded cross-file identifier hint favors referenced
declarations; this is a lexical heuristic, not a resolved call graph.
Identical source candidates are counted once. Final selection suppresses
same-file excerpts overlapping at least half the shorter range, while distinct
functions and the lightly overlapping windows of long functions remain eligible.
There is no blanket penalty for additional matches from the same file.
For normal implementation searches, up to 30 of the 60 slots are reserved for
matching source candidates from the same ranking applied to supported code files.
Remaining slots come from the broad ranking, with overlapping excerpts counted
once. This prevents documentation from crowding out all implementations while
preserving access to prose and unsupported file types. Files in conventional
test locations or with conventional test names (`tests/`, `__tests__/`,
`test_*.py`, `*.test.ts`, `*_test.go`, ...) do not take the reserved slots
unless the question mentions tests: they repeat the vocabulary of what they
exercise and outnumber it, and on replayed agent questions they held about a
third of the shortlist. They still compete in the broad ranking. General,
explanation, and lexical-only searches retain the broad ranking.
The last four slots go to short matching chunks (under 60 lines) that directly
adjoin one of the five strongest candidates in the same file. A helper a few
lines long has too few words to rank by itself, yet a question about its larger
neighbour often needs it. A neighbour must match the question; adjacency only
decides between otherwise weak candidates. On 169 replayed agent questions, when
the shortlist held 30 candidates, these two rules raised the share of expected
locations reaching the shortlist from 76% to 89% without lowering it for any
task.
Declaration hints cover common Rust, Python, JavaScript/TypeScript, Go, Java,
C#, C/C++, Kotlin and Swift syntax. Other syntax and non-code files retain
content/path search. No repository-specific paths or framework rules are used.

Term counts, path tokens, and symbol features are reused across searches when
their source contents are unchanged. Global statistics refresh when the corpus
changes. Ranking, previews, and returned context all use the same captured
snapshot for each request. Only selected chunks are cloned for ranking results.
Deep search retains full-snapshot statistics even
when filtering to source files. Scores are relevance values, not probabilities;
shortlist order reflects rank fusion while reported lexical scores retain the
underlying BM25 relevance. Compact previews prioritize declaration headers over
ordinary variable assignments and preserve a bounded multiline header prefix.
They also prioritize up to 12 contiguous lines of a query-matching control-flow
block, so nearby predicates and outcomes can survive the preview budget.
This is an indentation-based context hint, not a language parser; multiline
conditions and unsupported syntax use the existing preview selection.
Import lines are never preview evidence. In a section that holds several
definitions, the one whose body holds most of the question heads the preview;
outside it only declaration lines and lines naming part of the question are
shown, so a neighbour's long comment cannot make the section read as something
else. When the 60 candidates cannot all have full previews, the shortlist's
first 15 get the room and the rest keep their essentials (anchor, signature,
first body evidence, decision block). Connected files and further keyword
matches, which can only be named in a list, keep even shares of their whole
chunk: shaped like the shortlist, they fell out of the Agent Retrieval Bench's
top 20 on tests and ripple tasks.
Preview selection itself adds no model requests. Each Jev request keeps the
60-item, 48,000-byte budget (32,000 in 0.6.0: previews then averaged about
250 bytes and Jev rejected code it could not see). See the
[rank-fusion audit](../benchmarks/rank-fusion.md) for offline results and limits;
the [earlier shortlist audit](../benchmarks/shortlist.md) documents the prior design.

The earlier [BM25 validation](../benchmarks/bm25.md) scored 42/45 first-result hits and
45/45 top-five hits in both ordinary and deep modes on the existing fixture,
with medians of 1.35 s and 1.95 s respectively. These development results match
the earlier agent comparison on this fixture, not general accuracy parity.

Files in a parsed language (Python, Go, Rust, Ruby, Java, Kotlin,
JavaScript/TypeScript) are chunked along the definitions tree-sitter finds.
Each top-level or member definition starts a section, pulled up over the
comments, decorators and attributes above it. Sections under 20 lines merge with
the next, and sections over 120 lines are split. Definitions nested in a
function body do not start sections. A parsed file over 256 KiB (up to 1 MiB)
keeps only its functions, methods and class headers. Other files, and parsed
files with no definitions, use a declaration heuristic for sections of up to 120
lines and 40-line windows elsewhere. Results preserve source text, relative
paths, and inclusive 1-based line ranges.

With Lupa, the default ranker, the shortlist is ranked on your computer and
nothing is sent anywhere; see [lupa](lupa.md). Until Lupa is installed, `ask`
says so and returns keyword order. The request details below are for Jev
(`oko ranker jev`).

With Jev, normal `ask` sends the question and up to 60 shortlisted code chunks to
TypeSafe AI for an initial Jev request. Two more requests run at the same time,
so they add no wait beyond the slowest of the three:

- **Connected files.** Up to 30 chunks from files the shortlist lacks but that are
  one hop from its strongest matches or from a file the question names: the test
  or tested source by file name (`foo.rs` and `foo_test.rs`, `test_foo.py`,
  `Foo.spec.ts`), files that mention a distinctive name a match defines, and
  files that define one it mentions. Names defined in more than five files link
  nothing. These links are lexical, not parsed, and are built once per workspace
  snapshot. Jev judges them as connected code, because the implementation
  criteria exclude tests and callers by design.
- **Further keyword matches.** Up to 60 candidates after the shortlist.

Neither can change what is shown. Excerpts, possible matches and the recovery
request below are decided by the shortlist alone, and a slow or failed extra
request is ignored. Their candidates only join `retrieval.candidates` and the
list of other places an agent can open; a connected candidate's relevance is
scaled by 0.4 there, since it was judged by different criteria. On
[Agent Retrieval Bench](../scripts/benchmark-public/replay/arb.py) this raised
the share of needed files among the first twenty ranked from 0.42 to 0.61
without changing a single excerpt on 323 replayed agent questions (measured when
the shortlist and each request held 30 candidates).

A question that asks for tests ("where are the tests for…", "which tests
cover…") is judged by criteria that accept tests. A pasted failure log, a test
file name, or "do not change tests" does not count as asking.

If all shortlisted candidates are rejected, ordinary `ask` and
MCP search make at most one recovery request: up to eight leading candidates with
fuller previews plus up to eight previously unconsidered candidates. The original
question, intent, directory scope, and relevance threshold stay unchanged. MCP
reuses the captured snapshot and prepared index; recovery does not rescan files.
An identical-evidence retry is skipped. Genuine misses can still return nothing.
Deep mode retains its existing investigation budget; generic `rank` is unchanged.

With Jev, Oko never sends the full repository: at most 150 chunks per search, in
three requests. Each request is limited to 32,000 bytes before the model field is added. This is a byte budget, not a token count. Requests have
a 10-second timeout; HTTP errors are not retried. MCP retrieval metadata (written
to `OKO_METRICS_FILE`, not returned to the agent) includes
`attempts`, `recoveryCandidates`, and `recovered`. `requestBytes`, `previewMs`, and
`rerankMs` sum both attempts; `rankedCandidates` and `omittedCandidates` describe
the initial attempt. Recovery can therefore add one provider request and up to
another request timeout only on an empty first result.
With Jev, missing credentials or provider failures exit nonzero.

`--no-jev` skips the ranking model, Lupa or Jev, and returns lexical ranking. JSON goes to stdout;
diagnostics go to stderr. Intent-aware instructions refine the default code ranking.

## Jev-only investigation

```sh
oko ask --deep --max-steps 5 "Where is authentication handled?"
oko ask --deep --json "Where are optional values interpolated?"
```

`--deep` needs Jev as the ranker (`oko ranker jev`, or `OKO_RERANKER=jev` in the
environment). It adds a search/read/decision loop using the same
`TYPESAFE_API_KEY`.
No Codex, OpenCode, OpenAI or Anthropic connection is used. Normal `ask` remains
the fast single-pass path.

Oko proposes searches from the question's words and adjacent word pairs, with
source-code searches for implementation intent. It also offers nearby chunks
and definitions of symbols observed in results. Jev chooses the next offered
action or finishes, then reranks newly discovered evidence with existing results.
Jev selects typed actions: it does not generate arbitrary queries or shell commands.
This is a constrained investigation loop, not a full OpenCode-style coding agent.

`--max-steps N` optionally limits local search/read actions, including the initial
search. A step can require a ranking call and an action-selection call; JSON
reports the actual `jevCalls`. No step cap is imposed when omitted. The loop
also stops when Jev chooses to finish or all offered actions are exhausted.
Actions that expose the same evidence are deduplicated. An empty answer cannot
finish while untried actions remain; Jev must choose another action. Actions do
not repeat. Each provider call retains the existing ten-second timeout,
48 KB request budget and no automatic retries. No total wall-time or token-cost
budget is implemented. Use a step limit when bounding API use matters.

The repository is read once into a snapshot using the same ignored-file, UTF-8,
256 KiB file-size and chunking rules as ordinary search. Local actions only use
that snapshot; there are no edits, shell commands or reads of model-provided paths.
Progress goes to stderr. JSON includes `investigation` with steps, call count,
action trace, omitted candidates and stop reason. `complete` is true only when
Jev chooses to finish; a budget stop returns current findings with `complete:false`.
That flag is the controller's stopping decision, not proof the answer is correct.
`--deep` cannot be combined with `--no-jev` or used with generic `rank` inputs.

Run the synthetic live smoke benchmark with `node scripts/benchmark-investigation.mjs`
after building the release binary. It generates toy source and distractor docs,
uses Jev, and saves reports under `benchmarks/results/`. On September 18, 2026,
deep search found the expected function first in 3/3 repeats versus 0/3 for
single-pass search; median times were 1.17 s and 0.47 s respectively. Deep search
used two steps and three Jev calls per run, stopping with actions exhausted.
This is a development case, not a held-out accuracy evaluation.

For a real-repository comparison using only Jev:

```sh
node scripts/compare-investigation.mjs /path/to/repository /path/to/fixture.json
```

The fixture uses the same source-hashed expected locations as the agent comparison.
The runner compares ordinary search with five-step deep search over three repeats,
rotates execution order, and records accuracy, elapsed time, Jev calls and action
traces. Repository snippets are sent to Jev. Results are saved under
`benchmarks/results/deep-comparison-*/`; source and executable snapshots are
checked before and after the run.

[Real-repository validation](../benchmarks/jev-investigation.md): caching processed
words reduced deep mode's median time from 19.23 s to 1.82 s on the 15-question
fixture. The follow-up scored 34/45 first-result hits and 41/45 top-five hits
for deep mode versus 35/45 and 42/45 for ordinary search (1.19 s median).
Deep mode remains experimental; this optimization targets speed, not accuracy.

## Ranking intent

Both `ask` and `rank` accept `--intent implementation|explanation|general`:

For editing requests, implementation relevance means the existing code that needs
to change. A requested new heading, value, or behavior does not need to exist in
the source yet. Code mentioned only as something to leave unchanged is not the
edit target. This uses the same ranking call and preserves no-match results.

| Intent | Prefers | Default for |
|---|---|---|
| `implementation` | Code that performs the behavior or owns the requested edit, ahead of docs, examples, tests, or callers | `ask` |
| `explanation` | Evidence explaining or demonstrating how or why something works: code, configuration, docs, or comments; explanatory prose is not required | Explicit selection |
| `general` | Items that directly help answer all or part of the question | `rank` and the Rust library |

The command chooses the default; Oko does not ask AI to guess the intent.
Intent changes the instructions within the existing Jev request. For normal
code search, implementation intent also reserves source candidates as described
in [code search](search.md#code-search); supplied-item `rank` does not apply this source selection. Supplied-item ranking makes one call. Normal code search adds at most one
changed-evidence recovery call on an empty result, with the same per-request
32,000-byte budget. HTTP errors are not retried. Instructions and candidate text share that budget. No
file types are excluded from discovery. `--no-jev` makes
zero calls and bypasses intent-based ranking, preserving its existing results.

```sh
oko ask "where is authentication handled?" --intent general
oko rank --input articles.json "how does authentication work?" --intent explanation
```

For library callers, set `RankOptions.intent` to `RankingIntent::Implementation`,
`RankingIntent::Explanation`, or `RankingIntent::General` (the default). Existing
callers using `..Default::default()` keep general ranking. Full struct literals
must supply the new field. `prepare_request` retains general behavior;
`ranking::prepare_request_with_intent` exposes explicit request preparation.

Initial validation on 2026-09-18: code locations improved from 4/5 to 5/5 correct
first results in one live pass (1.19 s median), generic tickets remained 5/5, and
all four synthetic implementation/explanation checks passed. These are small
development smoke tests; the [three-repeat Codex comparison](benchmarks.md#compare-against-codex-cli) predates
intent support and has not been rerun with the new default.
