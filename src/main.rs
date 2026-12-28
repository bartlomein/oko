mod auth;
mod benchmark;
mod bundle;
mod config;
#[cfg(unix)]
mod desktop;
mod hook;
mod mcp;
mod setup;
mod update;

use anyhow::{Context, Result, bail};
use oko::ranking::{self, RankCallStats};
use oko::{RankOptions, RankingIntent, parse_items, rank_items, search};
use serde::Serialize;
use serde_json::json;
use std::{env, fs::File, io::Read, path::Path, time::Instant};

const USAGE: &str = "Usage: oko setup [--client codex|claude|opencode|pi|cursor|antigravity|all] [--root DIRECTORY] [--no-jev]\n       oko upgrade\n       oko mcp [--root DIRECTORY] [--no-jev]\n       oko auth login|status|logout\n       oko lupa install|start|stop|status|idle [MINUTES|never]\n       oko ranker [lupa|jev|clef|clef-2|clef-flash|openai|gemini]\n       oko ask [--deep [--max-steps N]] [--intent implementation|explanation|general|callers] [--json] [--no-jev] \"question\"\n       oko rank --input items.json [--intent general|implementation|explanation] [--json] [--no-jev] \"question\"\n       oko stats [--days N] [--json]\n       oko benchmark --repo /path/to/repository [--repeats 1]\n       oko benchmark-items [--repeats 1]\n\nEach command explains itself: oko setup --help, oko lupa --help, and so on.\nLupa, a model on this computer, ranks the results: oko lupa install (once), no key needed.\noko ranker jev uses TypeSafe's hosted Jev instead, which needs a key: oko auth login, TYPESAFE_API_KEY or .env.\n--intent defaults to implementation for ask, general for rank.\n--deep lets Jev choose further searches and reads; --max-steps optionally caps local actions.\n--no-jev skips intent-based reranking and uses lexical code search or preserves supplied item order.";

#[derive(Debug, PartialEq)]
struct Arguments {
    question: String,
    json: bool,
    offline: bool,
    input: Option<String>,
    intent: RankingIntent,
    deep: bool,
    max_steps: Option<usize>,
    /// `--intent callers`: list every use of the named definition.
    callers: bool,
}

fn parse_arguments(args: &[String]) -> Result<Arguments> {
    let command = args.first().map(String::as_str).unwrap_or("");
    if command != "ask" && command != "rank" {
        bail!(
            "{}",
            if command.is_empty() {
                "A command is required.".to_string()
            } else {
                format!("Unknown command: {command}")
            }
        );
    }
    let mut parsed = Arguments {
        question: String::new(),
        json: false,
        offline: false,
        input: None,
        deep: false,
        max_steps: None,
        callers: false,
        intent: if command == "ask" {
            RankingIntent::Implementation
        } else {
            RankingIntent::General
        },
    };
    let mut intent_seen = false;
    let mut question = vec![];
    let mut index = 1;
    while index < args.len() {
        let argument = &args[index];
        match argument.as_str() {
            "--intent" => {
                if intent_seen {
                    bail!("Provide --intent only once.");
                }
                index += 1;
                let value = args.get(index).context(
                    "--intent requires implementation, explanation, general, or callers.",
                )?;
                if value == "callers" && command == "ask" {
                    parsed.callers = true;
                    parsed.intent = RankingIntent::Implementation;
                } else {
                    parsed.intent = value.parse()?;
                }
                intent_seen = true;
            }
            "--deep" if command == "ask" => parsed.deep = true,
            "--max-steps" if command == "ask" => {
                if parsed.max_steps.is_some() {
                    bail!("Provide --max-steps only once.");
                }
                index += 1;
                let steps: usize = args
                    .get(index)
                    .context("--max-steps requires a positive integer.")?
                    .parse()
                    .context("--max-steps requires a positive integer.")?;
                if steps == 0 {
                    bail!("--max-steps must be greater than zero.");
                }
                parsed.max_steps = Some(steps);
            }
            "--json" => parsed.json = true,
            "--no-jev" => parsed.offline = true,
            "--input" if command == "rank" => {
                if parsed.input.is_some()
                    || args
                        .get(index + 1)
                        .is_none_or(|value| value.is_empty() || value.starts_with('-'))
                {
                    bail!("Provide --input exactly once, followed by a JSON file path.");
                }
                index += 1;
                parsed.input = Some(args[index].clone());
            }
            _ if argument.starts_with('-') => bail!("Unknown flag: {argument}"),
            _ => question.push(argument.clone()),
        }
        index += 1;
    }
    parsed.question = config::trim(&question.join(" ")).to_string();
    if parsed.question.is_empty() {
        bail!("A non-empty question is required.");
    }
    if command == "rank" && parsed.input.is_none() {
        bail!("oko rank requires --input items.json.");
    }
    if parsed.max_steps.is_some() && !parsed.deep {
        bail!("--max-steps requires --deep.");
    }
    if parsed.deep && parsed.offline {
        bail!("--deep uses Jev and cannot be combined with --no-jev.");
    }
    if parsed.deep && !parsed.offline && !oko::ranking::Backend::from_env()?.needs_typesafe_key() {
        bail!("--deep uses Jev; set OKO_RERANKER=jev to investigate.");
    }
    Ok(parsed)
}

/// The key a reranking search runs with. Only Jev needs a TypeSafe key; any
/// other backend gets a stand-in so the paths that insist on a key go ahead
/// (the rerank API sends `OKO_RERANKER_API_KEY` itself, never this value).
pub(crate) fn api_key(cwd: &Path) -> Result<Option<String>> {
    if !oko::ranking::Backend::from_env()?.needs_typesafe_key() {
        return Ok(Some(NO_TYPESAFE_KEY.into()));
    }
    auth::api_key(cwd)
}

const RANKER_USAGE: &str = "Usage: oko ranker          Show which model ranks your search results\n       oko ranker lupa     Use Lupa: free, runs on this computer\n       oko ranker jev      Use Jev: TypeSafe's hosted model, needs a key\n       oko ranker clef     Use Clef: Cloudflare's hosted model (clef-2: the newer one, clef-flash: the smaller one)\n       oko ranker openai   Use OpenAI's Decisions API\n       oko ranker gemini   Use Google's Gemini Decision 2\n\nThe choice is saved once and applies to every project. OKO_RERANKER in the environment wins over it.";

/// `oko ranker [NAME]`: show or save which model ranks the results.
fn ranker(args: &[String], cwd: &Path) -> Result<()> {
    let env = env::var("OKO_RERANKER")
        .ok()
        .filter(|value| !value.trim().is_empty());
    match args {
        [] => {
            let backend = oko::ranking::Backend::from_env()?;
            let from = if env.is_some() {
                "OKO_RERANKER in this shell"
            } else if oko::ranking::saved_ranker().is_some() {
                "your saved choice"
            } else {
                "the default"
            };
            println!("Ranker: {} ({from}).", backend.name());
            if oko::lupa::managed() && !oko::lupa::installed(&oko::lupa::home()?) {
                println!("Lupa is not installed yet: run `oko lupa install`.");
            }
            Ok(())
        }
        [name] if oko::ranking::SAVED_RANKERS.contains(&name.as_str()) => {
            oko::ranking::save_ranker(name, true)?;
            println!(
                "Saved. Oko now ranks with {}, in every project.",
                match name.as_str() {
                    "lupa" => "Lupa",
                    "jev" => "Jev",
                    "clef" => "Clef",
                    "clef-2" => "Clef 2",
                    "clef-flash" => "Clef-Flash",
                    "gemini" => "Gemini",
                    _ => "OpenAI",
                }
            );
            if env.is_some() {
                println!("Note: OKO_RERANKER is set in this shell and wins over the saved choice.");
            }
            if name == "lupa" && !oko::lupa::installed(&oko::lupa::home()?) {
                println!(
                    "Lupa is not installed yet: run `oko lupa install` (once per computer: about 1 GB on a Mac, 6 GB on Linux)."
                );
            }
            if name == "jev" && auth::api_key(cwd).ok().flatten().is_none() {
                println!("No TypeSafe key is saved yet: run `oko auth login`.");
            }
            let keys: &[&str] = match name.as_str() {
                "clef" | "clef-2" | "clef-flash" => {
                    &["CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_API_TOKEN"]
                }
                "openai" => &["OPENAI_API_KEY"],
                "gemini" => &["GEMINI_API_KEY"],
                _ => &[],
            };
            if !keys.is_empty() {
                println!(
                    "It reads {} from the environment, so set it where your coding agent starts too.",
                    keys.join(" and ")
                );
                for key in keys
                    .iter()
                    .filter(|key| env::var(key).map_or(true, |value| value.trim().is_empty()))
                {
                    println!("{key} is not set in this shell.");
                }
            }
            println!("Run `oko setup` again in your projects so their instructions match.");
            Ok(())
        }
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{RANKER_USAGE}");
            Ok(())
        }
        _ => bail!("{RANKER_USAGE}"),
    }
}

/// Before a search typed in a terminal: Lupa's server, started and waited for
/// when Oko looks after it. False when it cannot rank this search, which then
/// goes on in keyword order; this says why.
fn start_lupa() -> bool {
    if !oko::lupa::managed() || !oko::lupa::autostarts() {
        return true;
    }
    match oko::lupa::ensure(std::time::Duration::from_secs(90)) {
        Ok(oko::lupa::State::Running | oko::lupa::State::Started) => return true,
        Ok(oko::lupa::State::Starting) => {
            eprintln!("Notice: Lupa is still starting, so this search is in keyword order.");
        }
        Ok(oko::lupa::State::NotInstalled) => eprintln!(
            "Notice: Lupa is not installed, so this search is in keyword order. Run `oko lupa install` (once per computer: about 1 GB on a Mac, 6 GB on Linux)."
        ),
        Err(error) => {
            eprintln!(
                "Notice: Lupa could not be started ({error:#}); this search is in keyword order."
            );
        }
    }
    false
}

/// What `api_key` returns when the chosen reranker is not Jev.
pub(crate) const NO_TYPESAFE_KEY: &str = "not-needed";

fn read_items(path: &Path) -> Result<Vec<oko::RankItem>> {
    let mut bytes = vec![];
    File::open(path)
        .with_context(|| format!("Could not open {}", path.display()))?
        .take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 {
        bail!("JSON input exceeds the 1 MiB limit.");
    }
    let value = serde_json::from_str(&String::from_utf8_lossy(&bytes))
        .context("Input file must contain valid JSON.")?;
    parse_items(value)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodeResult {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub score: f64,
    pub text: String,
}

impl CodeResult {
    /// A chunk as a result with `score`.
    pub(crate) fn new(chunk: &oko::search::Chunk, score: f64) -> Self {
        Self {
            path: chunk.path.clone(),
            start_line: chunk.start_line,
            end_line: chunk.end_line,
            score,
            text: chunk.text.to_string(),
        }
    }
    /// A copy of the result as a chunk.
    pub(crate) fn to_chunk(&self) -> oko::search::Chunk {
        oko::search::Chunk {
            path: self.path.clone(),
            start_line: self.start_line,
            end_line: self.end_line,
            text: self.text.clone().into(),
            lexical_score: 0.0,
        }
    }
    /// The result as a chunk with its score, for building packets.
    pub(crate) fn into_scored_chunk(self) -> (oko::search::Chunk, f64) {
        (
            oko::search::Chunk {
                path: self.path,
                start_line: self.start_line,
                end_line: self.end_line,
                text: self.text.into(),
                lexical_score: 0.0,
            },
            self.score,
        )
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodeRankingStats {
    pub shortlisted_candidates: usize,
    pub ranked_candidates: usize,
    pub omitted_candidates: usize,
    /// Budgeted request JSON before transport adds its model field.
    pub request_bytes: usize,
    pub preview_ms: u64,
    /// Client-side reranking, including HTTP, provider wait, and response parsing.
    pub rerank_ms: u64,
    pub attempts: usize,
    pub recovery_candidates: usize,
    pub recovered: bool,
    /// Why results are in keyword order although Jev was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lexical_fallback: Option<&'static str>,
    /// Every candidate of the final ranking, best first: Jev's relevance for
    /// each, or keyword order without one. Shows whether missed code was
    /// judged irrelevant, fell just below the threshold, or was never
    /// shortlisted, and supplies the runners-up offered to the agent.
    pub candidates: Vec<CandidateScore>,
    /// The best candidates rated just below the relevance cutoff, with source,
    /// for a caller that has room to show them as lower-confidence matches.
    #[serde(skip)]
    pub runners_up: Vec<CodeResult>,
    /// Every request made to the reranker for this search.
    #[serde(rename = "jevCalls")]
    pub rank_calls: Vec<RankCallStats>,
    /// `score` when this reranker's final order is by score alone rather than
    /// shown excerpts first (`FinalOrder::shown_first`); absent for Jev.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_order: Option<&'static str>,
}

// Measured on 169 replayed agent questions: at 0.35, 11 of 30 added excerpts held
// expected code that was otherwise missing; at 0.2 it was 12 of 65.
const RUNNER_UP_FLOOR: f64 = 0.35;
const RUNNERS_UP: usize = 2;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CandidateScore {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    /// Proposed for its connection to the strongest matches, not by keywords.
    /// Its relevance is scaled by the reranker's `FinalOrder::connected_weight`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub connected: bool,
}

fn lexical_candidates(chunks: &[search::Chunk]) -> Vec<CandidateScore> {
    chunks
        .iter()
        .map(|chunk| CandidateScore {
            path: chunk.path.clone(),
            start_line: chunk.start_line,
            end_line: chunk.end_line,
            score: None,
            connected: false,
        })
        .collect()
}

/// A provider that is slow, unreachable, or overloaded says nothing about the
/// request, so keyword order can stand in. Rejections such as a bad key or a
/// malformed request must still reach the operator.
fn provider_unavailable(calls: &[RankCallStats]) -> Option<&'static str> {
    let last = calls.last().filter(|call| !call.success)?;
    match (last.error_class.as_deref()?, last.http_status) {
        ("timeout", _) => Some("timeout"),
        ("transport" | "response_read", _) => Some("unreachable"),
        ("http_status", Some(429 | 500..)) => Some("unavailable"),
        _ => None,
    }
}

/// Candidates judged beside the keyword shortlist, in requests of their own
/// that run while the shortlist is judged, so they add no wait. They never
/// reach the excerpts, the possible matches or the recovery call: what the
/// agent is shown is decided by the shortlist alone. The ones Jev rates
/// relevant are named in the list of other files.
#[derive(Default)]
pub(crate) struct Further {
    /// Files one hop from the strongest matches: tests, callers, definitions.
    pub connected: Vec<search::Chunk>,
    /// The keyword matches after the shortlist; the recovery call draws on them.
    pub keywords: Vec<search::Chunk>,
}

/// What one search judges beside its shortlist.
pub(crate) fn further_candidates(
    snapshot: &oko::search_cache::WorkspaceSnapshot,
    shortlist: &[search::Chunk],
    question: &str,
    intent: RankingIntent,
) -> Further {
    let _trace = oko::diagnostics::span("candidates.further", || {
        json!({
            "question": question, "intent": intent.name(), "shortlist": shortlist,
        })
    });
    // Chosen as the recovery call has always chosen them.
    let keywords = snapshot.rank_excluding(question, intent, shortlist);
    let mut connected = snapshot.connected_to(shortlist, question);
    oko::diagnostics::event("candidates.further.before_dedup", || {
        json!({
            "connected": connected, "keywords": keywords,
        })
    });
    connected.retain(|chunk| {
        !keywords.iter().any(|old| {
            (&old.path, old.start_line, old.end_line)
                == (&chunk.path, chunk.start_line, chunk.end_line)
        })
    });
    oko::diagnostics::event("candidates.further.selected", || {
        json!({
            "connected": connected, "keywords": keywords,
            "deduplication": "remove_connected_locations_already_in_keywords",
        })
    });
    Further {
        connected,
        keywords,
    }
}

/// The size of the request `backend` is sent for these items.
fn request_bytes(
    backend: &oko::ranking::Backend,
    question: &str,
    items: &[oko::RankItem],
    intent: RankingIntent,
) -> Result<usize> {
    let request = if backend.reads_whole_chunks() {
        oko::ranking::api_request(question, items, intent, "normal", None)
    } else {
        oko::ranking::prepare_request_with_intent(question, items, intent)?.0
    };
    Ok(serde_json::to_vec(&request)?.len())
}

/// Relevance of each of `chunks`, by index. A failed or slow request yields
/// nothing: these candidates are extra, and the search must not depend on them.
fn judge_beside(
    question: &str,
    chunks: &[search::Chunk],
    corpus: &[search::Chunk],
    key: Option<&str>,
    intent: RankingIntent,
    timeout: std::time::Duration,
    phase: &'static str,
) -> (Vec<(usize, f64)>, Vec<RankCallStats>) {
    let _trace = oko::diagnostics::span("ranking.beside", || {
        json!({
            "phase": phase, "question": question, "intent": intent.name(),
            "chunks": chunks, "timeoutMs": timeout.as_millis(),
        })
    });
    let mut calls = Vec::new();
    if chunks.is_empty() {
        oko::diagnostics::event("ranking.beside.skipped", || json!({"reason": "empty"}));
        return (Vec::new(), calls);
    }
    let judged = oko::ranking::Backend::from_env()
        .and_then(|backend| {
            oko::preview::items_for(&backend, chunks, || {
                oko::preview::listing_previews_with_context(question, chunks, corpus, intent)
            })
        })
        .and_then(|items| {
            ranking::rank_items_with_stats(
                question,
                &items,
                &RankOptions {
                    api_key: key.map(str::to_owned),
                    limit: ranking::MAX_ITEMS,
                    offline: false,
                    intent,
                    timeout,
                },
                phase,
                &mut calls,
            )
        })
        .map(|ranking| {
            ranking
                .judged
                .into_iter()
                .map(|(id, score)| (id.parse().expect("IDs generated locally"), score))
                .collect()
        });
    oko::diagnostics::event("ranking.beside.outcome", || {
        json!({
            "success": judged.is_ok(), "judged": judged.as_ref().ok(),
            "calls": calls,
            "errorPolicy": "failed_extra_candidates_do_not_change_primary_results",
        })
    });
    let judged = judged.unwrap_or_default();
    (judged, calls)
}

fn lexical_results(chunks: &[search::Chunk]) -> Vec<CodeResult> {
    chunks
        .iter()
        .take(search::RESULT_LIMIT)
        .map(|chunk| CodeResult::new(chunk, chunk.lexical_score))
        .collect()
}

/// How the shortlist is ordered.
pub(crate) enum Reranker {
    /// Keyword order only (`--no-jev`).
    Lexical,
    /// The configured reranker judges the shortlist.
    Model {
        key: Option<String>,
        /// How long to wait for each request before ranking by keywords
        /// instead. `None` waits the default timeout and reports provider
        /// failures, so measurements never mistake keyword order for Jev's.
        patience: Option<std::time::Duration>,
        /// When nothing passes, judge the first candidates again with fuller
        /// previews. A prefetch skips it: the agent searches itself anyway.
        recover: bool,
    },
}

pub(crate) fn rank_code_with_stats(
    question: &str,
    chunks: &[search::Chunk],
    corpus: &[search::Chunk],
    reranker: Reranker,
    intent: RankingIntent,
    further: impl FnOnce() -> Result<Further>,
) -> Result<(Vec<CodeResult>, CodeRankingStats)> {
    let _trace = oko::diagnostics::span("ranking.code", || {
        let (lexical, patience, recover) = match &reranker {
            Reranker::Lexical => (true, None, false),
            Reranker::Model {
                patience, recover, ..
            } => (false, *patience, *recover),
        };
        json!({
            "question": question, "intent": intent.name(), "shortlist": chunks,
            "corpusChunks": corpus.len(), "lexical": lexical,
            "patienceMs": patience.map(|value| value.as_millis()), "recover": recover,
            "resultLimit": search::RESULT_LIMIT,
            "runnerUpFloor": RUNNER_UP_FLOOR, "runnerUpLimit": RUNNERS_UP,
        })
    });
    let outcome = rank_code_with_stats_inner(question, chunks, corpus, reranker, intent, further);
    oko::diagnostics::event("ranking.code.outcome", || match &outcome {
        Ok((results, stats)) => json!({
            "success": true, "results": results, "stats": stats, "runnersUp": stats.runners_up,
        }),
        Err(_) => json!({"success": false, "errorClass": "code_ranking_failed"}),
    });
    outcome
}

fn rank_code_with_stats_inner(
    question: &str,
    chunks: &[search::Chunk],
    corpus: &[search::Chunk],
    reranker: Reranker,
    intent: RankingIntent,
    further: impl FnOnce() -> Result<Further>,
) -> Result<(Vec<CodeResult>, CodeRankingStats)> {
    let (offline, key, patience, recover) = match reranker {
        Reranker::Lexical => (true, None, None, false),
        Reranker::Model {
            key,
            patience,
            recover,
        } => (false, key, patience, recover),
    };
    if !offline
        && key
            .as_deref()
            .is_none_or(|key| config::trim(key).is_empty())
    {
        oko::diagnostics::event("ranking.code.rejected", || json!({"reason": "missing_key"}));
        bail!(
            "TYPESAFE_API_KEY is required for normal `oko ask`; run `oko auth login`, set it in the environment or .env; use `--no-jev` for explicit lexical-only benchmarking."
        );
    }
    let mut stats = CodeRankingStats {
        shortlisted_candidates: chunks.len(),
        ..Default::default()
    };
    let scored: Vec<(search::Chunk, f64)> = if offline {
        lexical_scored(chunks, &mut stats)
    } else {
        let (backend, items) = shortlist_items(question, chunks, corpus, intent, &mut stats)?;
        let rerank_started = Instant::now();
        let timeout = patience.unwrap_or(ranking::RANK_TIMEOUT);
        let further = further()?;
        oko::diagnostics::event("ranking.code.inputs", || {
            json!({
                "items": items, "connected": further.connected, "keywords": further.keywords,
                "timeoutMs": timeout.as_millis(),
            })
        });
        let run = RankRun {
            question,
            chunks,
            corpus,
            key: key.as_deref(),
            intent,
            timeout,
            patience,
        };
        let Judged {
            first,
            connected,
            keywords,
        } = judge_shortlist_and_beside(&run, &items, &further, &mut stats.rank_calls);
        let mut ranking = match first {
            Ok(ranking) => ranking,
            Err(error) => return fallback_after_failed_ranking(error, &run, rerank_started, stats),
        };
        stats.rerank_ms = rerank_started.elapsed().as_millis() as u64;
        stats.ranked_candidates = items.len().saturating_sub(ranking.omitted_count);
        stats.omitted_candidates = chunks.len().saturating_sub(stats.ranked_candidates);
        stats.attempts = usize::from(!items.is_empty());
        let mut selected = chunks.to_vec();
        let final_order = backend.final_order();
        oko::diagnostics::event("ranking.code.final_order", || {
            json!({
                "shownFirst": final_order.shown_first,
                "connectedWeight": final_order.connected_weight,
            })
        });
        if !final_order.shown_first {
            stats.final_order = Some("score");
        }
        // A recovery call replaces the ranking; what the first call judged still counts.
        let beside = judged_by_first_calls(
            &ranking,
            chunks,
            &further,
            &connected,
            &keywords,
            final_order.connected_weight,
        );
        oko::diagnostics::event("ranking.code.recovery_gate", || {
            json!({
                "selected": ranking.results.is_empty() && !items.is_empty() && recover,
                "hasAcceptedResults": !ranking.results.is_empty(),
                "hasItems": !items.is_empty(), "recoveryEnabled": recover,
            })
        });
        if ranking.results.is_empty() && !items.is_empty() && recover {
            match recover_ranking(&run, &backend, &items, &further.keywords, &mut stats)? {
                Recovery::Unchanged => {}
                Recovery::Replaced(recovered, recovery) => {
                    ranking = recovered;
                    selected = recovery;
                }
                Recovery::MissStands => return Ok((Vec::new(), stats)),
            }
        }
        stats.candidates =
            merged_candidates(&ranking, &selected, beside, final_order.connected_weight);
        stats.runners_up = runners_up(&ranking, &selected);
        accepted_in_order(ranking, &selected)
    };
    let results = scored
        .into_iter()
        .map(|(chunk, score)| CodeResult::new(&chunk, score))
        .collect();
    Ok((results, stats))
}

/// What every step of one reranked search reads: the question, its shortlist
/// and how the reranker is called.
struct RankRun<'a> {
    question: &'a str,
    chunks: &'a [search::Chunk],
    corpus: &'a [search::Chunk],
    key: Option<&'a str>,
    intent: RankingIntent,
    timeout: std::time::Duration,
    patience: Option<std::time::Duration>,
}

/// The shortlist's ranking, and the relevance by index of the connected and
/// further keyword candidates judged beside it.
struct Judged {
    first: Result<ranking::ItemRanking>,
    connected: Vec<(usize, f64)>,
    keywords: Vec<(usize, f64)>,
}

/// How a recovery attempt ended when it did not fail outright.
enum Recovery {
    /// The fuller previews held nothing new, so no second call was made.
    Unchanged,
    /// The second call's ranking, and the chunks its IDs index.
    Replaced(ranking::ItemRanking, Vec<search::Chunk>),
    /// The provider was unavailable: the search ends with no results.
    MissStands,
}

/// Keyword order without a reranker: every chunk is listed unscored and the
/// first ones are the results.
fn lexical_scored(
    chunks: &[search::Chunk],
    stats: &mut CodeRankingStats,
) -> Vec<(search::Chunk, f64)> {
    oko::diagnostics::event("ranking.code.branch", || json!({"branch": "lexical"}));
    stats.candidates = lexical_candidates(chunks);
    chunks
        .iter()
        .take(search::RESULT_LIMIT)
        .map(|chunk| (chunk.clone(), chunk.lexical_score))
        .collect()
}

/// What the configured reranker reads for the shortlist, with the request size
/// and the time building it took recorded in `stats`.
fn shortlist_items(
    question: &str,
    chunks: &[search::Chunk],
    corpus: &[search::Chunk],
    intent: RankingIntent,
    stats: &mut CodeRankingStats,
) -> Result<(oko::ranking::Backend, Vec<oko::RankItem>)> {
    let preview_started = Instant::now();
    let backend = oko::ranking::Backend::from_env()?;
    let items = oko::preview::items_for(&backend, chunks, || {
        oko::preview::ranking_previews_with_context(question, chunks, corpus, intent)
    })?;
    if !items.is_empty() {
        stats.request_bytes = request_bytes(&backend, question, &items, intent)?;
    }
    stats.preview_ms = preview_started.elapsed().as_millis() as u64;
    Ok((backend, items))
}

/// Judges the shortlist while two threads judge the candidates beside it, and
/// records the extra calls in `rank_calls` ahead of the shortlist's own.
fn judge_shortlist_and_beside(
    run: &RankRun,
    items: &[oko::RankItem],
    further: &Further,
    rank_calls: &mut Vec<RankCallStats>,
) -> Judged {
    let (question, corpus, intent, timeout) = (run.question, run.corpus, run.intent, run.timeout);
    let (beside_connected, beside_keywords) = (&further.connected, &further.keywords);
    let (first, beside) = std::thread::scope(|scope| {
        let key = run.key;
        let connected_context = oko::diagnostics::capture_context();
        let connected = scope.spawn(move || {
            let _context = oko::diagnostics::enter_context(connected_context);
            // The implementation criteria exclude tests and callers by
            // design; those are what a connection finds.
            let intent = RankingIntent::Related;
            judge_beside(
                question,
                beside_connected,
                corpus,
                key,
                intent,
                timeout,
                "connected",
            )
        });
        let keywords_context = oko::diagnostics::capture_context();
        let keywords = scope.spawn(move || {
            let _context = oko::diagnostics::enter_context(keywords_context);
            judge_beside(
                question,
                beside_keywords,
                corpus,
                key,
                intent,
                timeout,
                "further",
            )
        });
        let first = ranking::rank_items_with_stats(
            question,
            items,
            &RankOptions {
                api_key: key.map(str::to_owned),
                limit: ranking::MAX_ITEMS,
                offline: false,
                intent,
                timeout,
            },
            "normal",
            rank_calls,
        );
        let join =
            |handle: std::thread::ScopedJoinHandle<'_, _>| handle.join().expect("ranking thread");
        (first, [join(connected), join(keywords)])
    });
    let [(connected, connected_calls), (keywords, keyword_calls)] = beside;
    // Ahead of the shortlist's call: whether Jev was reachable is read from the last one.
    rank_calls.splice(0..0, connected_calls.into_iter().chain(keyword_calls));
    Judged {
        first,
        connected,
        keywords,
    }
}

/// When the shortlist's ranking failed: keyword order if the caller is patient
/// and the provider was unavailable, otherwise the error itself.
fn fallback_after_failed_ranking(
    error: anyhow::Error,
    run: &RankRun,
    rerank_started: Instant,
    mut stats: CodeRankingStats,
) -> Result<(Vec<CodeResult>, CodeRankingStats)> {
    let (chunks, patience) = (run.chunks, run.patience);
    stats.rerank_ms = rerank_started.elapsed().as_millis() as u64;
    stats.attempts = 1;
    let Some(reason) = patience.and(provider_unavailable(&stats.rank_calls)) else {
        oko::diagnostics::event("ranking.code.fallback", || {
            json!({
                "allowed": false, "patienceEnabled": patience.is_some(),
                "providerUnavailable": provider_unavailable(&stats.rank_calls),
                "calls": stats.rank_calls,
            })
        });
        return Err(error);
    };
    oko::diagnostics::event("ranking.code.fallback", || {
        json!({
            "allowed": true, "reason": reason, "selected": "lexical", "calls": stats.rank_calls,
        })
    });
    stats.lexical_fallback = Some(reason);
    stats.candidates = lexical_candidates(chunks);
    Ok((lexical_results(chunks), stats))
}

/// A judged chunk as a listed candidate. A connected one's relevance is scaled
/// by `connected_weight` to share the shortlist's scale.
fn listed(
    chunk: &search::Chunk,
    score: f64,
    connected: bool,
    connected_weight: f64,
) -> CandidateScore {
    CandidateScore {
        path: chunk.path.clone(),
        start_line: chunk.start_line,
        end_line: chunk.end_line,
        score: Some(if connected {
            score * connected_weight
        } else {
            score
        }),
        connected,
    }
}

/// The index a locally generated candidate ID stands for.
fn position(id: &str) -> usize {
    id.parse::<usize>().expect("IDs generated locally")
}

/// Everything the first round of calls judged, as listed candidates: the
/// shortlist, then the connected candidates, then the further keyword ones.
fn judged_by_first_calls(
    ranking: &ranking::ItemRanking,
    chunks: &[search::Chunk],
    further: &Further,
    connected: &[(usize, f64)],
    keywords: &[(usize, f64)],
    connected_weight: f64,
) -> Vec<CandidateScore> {
    let mut beside: Vec<CandidateScore> = ranking
        .judged
        .iter()
        .map(|(id, score)| listed(&chunks[position(id)], *score, false, connected_weight))
        .collect();
    beside.extend(
        connected.iter().map(|(index, score)| {
            listed(&further.connected[*index], *score, true, connected_weight)
        }),
    );
    beside.extend(
        keywords.iter().map(|(index, score)| {
            listed(&further.keywords[*index], *score, false, connected_weight)
        }),
    );
    beside
}

/// The second attempt when nothing was accepted: judges the first candidates
/// again with fuller previews, unless those previews hold nothing new.
fn recover_ranking(
    run: &RankRun,
    backend: &oko::ranking::Backend,
    items: &[oko::RankItem],
    further_keywords: &[search::Chunk],
    stats: &mut CodeRankingStats,
) -> Result<Recovery> {
    let (question, corpus, intent) = (run.question, run.corpus, run.intent);
    let recovery_started = Instant::now();
    let mut recovery: Vec<_> = run.chunks.iter().take(8).cloned().collect();
    recovery.extend(further_keywords.iter().take(8).cloned());
    let recovery_items = oko::preview::items_for(backend, &recovery, || {
        oko::preview::recovery_previews_with_context(question, &recovery, corpus, intent)
    })?;
    // Do not spend a second call on the same evidence with different IDs.
    let changed = recovery_items.iter().any(|candidate| {
        !items
            .iter()
            .any(|old| old.source == candidate.source && old.text == candidate.text)
    });
    oko::diagnostics::event("ranking.code.recovery_evidence", || {
        json!({
            "changed": changed, "chunks": recovery, "items": recovery_items,
            "decision": if changed { "rerank" } else { "skip_identical_evidence" },
        })
    });
    stats.preview_ms += recovery_started.elapsed().as_millis() as u64;
    if !changed {
        return Ok(Recovery::Unchanged);
    }
    stats.request_bytes += request_bytes(backend, question, &recovery_items, intent)?;
    stats.recovery_candidates = if backend.reads_whole_chunks() {
        recovery_items.len()
    } else {
        oko::ranking::prepare_request_with_intent(question, &recovery_items, intent)?
            .1
            .len()
    };
    let started = Instant::now();
    let recovered = ranking::rank_items_with_stats(
        question,
        &recovery_items,
        &RankOptions {
            api_key: run.key.map(str::to_owned),
            limit: ranking::MAX_ITEMS,
            offline: false,
            intent,
            timeout: run.timeout,
        },
        "recovery",
        &mut stats.rank_calls,
    );
    stats.rerank_ms += started.elapsed().as_millis() as u64;
    stats.attempts += 1;
    let ranking = match recovered {
        Ok(ranking) => ranking,
        // Jev already judged the first shortlist irrelevant; keyword
        // order must not overrule that, so the miss stands.
        Err(_)
            if run
                .patience
                .and(provider_unavailable(&stats.rank_calls))
                .is_some() =>
        {
            oko::diagnostics::event("ranking.code.recovery_failed", || {
                json!({
                    "reason": provider_unavailable(&stats.rank_calls),
                    "policy": "keep_primary_irrelevant_result", "calls": stats.rank_calls,
                })
            });
            return Ok(Recovery::MissStands);
        }
        Err(error) => {
            oko::diagnostics::event("ranking.code.recovery_failed", || {
                json!({
                    "policy": "propagate_error", "calls": stats.rank_calls,
                })
            });
            return Err(error);
        }
    };
    stats.recovered = !ranking.results.is_empty();
    Ok(Recovery::Replaced(ranking, recovery))
}

/// Every candidate of the final ranking, best first: what the final call
/// judged, then whatever else the first round judged that is not already listed.
fn merged_candidates(
    ranking: &ranking::ItemRanking,
    selected: &[search::Chunk],
    beside: Vec<CandidateScore>,
    connected_weight: f64,
) -> Vec<CandidateScore> {
    let mut candidates: Vec<CandidateScore> = ranking
        .judged
        .iter()
        .map(|(id, score)| listed(&selected[position(id)], *score, false, connected_weight))
        .collect();
    for candidate in beside {
        let seen = candidates.iter().any(|old| {
            (&old.path, old.start_line, old.end_line)
                == (&candidate.path, candidate.start_line, candidate.end_line)
        });
        if !seen {
            candidates.push(candidate);
        }
    }
    // Stable: at equal relevance the shortlist's own order stands.
    candidates.sort_by(|a, b| b.score.unwrap_or(0.0).total_cmp(&a.score.unwrap_or(0.0)));
    candidates
}

/// The best judged candidates that were not accepted but reached the
/// runner-up floor, with their source.
fn runners_up(ranking: &ranking::ItemRanking, selected: &[search::Chunk]) -> Vec<CodeResult> {
    let accepted: std::collections::HashSet<&str> = ranking
        .results
        .iter()
        .map(|item| item.id.as_str())
        .collect();
    ranking
        .judged
        .iter()
        .filter(|(id, score)| *score >= RUNNER_UP_FLOOR && !accepted.contains(id.as_str()))
        .take(RUNNERS_UP)
        .map(|(id, score)| {
            let chunk = &selected[id.parse::<usize>().expect("IDs generated locally")];
            CodeResult::new(chunk, *score)
        })
        .collect()
}

/// The accepted results as chunks, best first with ties in chunk order, cut
/// to the result limit.
fn accepted_in_order(
    ranking: ranking::ItemRanking,
    selected: &[search::Chunk],
) -> Vec<(search::Chunk, f64)> {
    let mut scored: Vec<_> = ranking
        .results
        .into_iter()
        .map(|item| {
            let index: usize = item.id.parse().expect("IDs generated locally");
            (selected[index].clone(), item.score)
        })
        .collect();
    scored.sort_by(|(a, a_score), (b, b_score)| {
        b_score
            .total_cmp(a_score)
            .then_with(|| search::compare_chunks(a, b))
    });
    oko::diagnostics::event("ranking.code.result_limit", || {
        json!({
            "orderedAccepted": scored,
            "resultLimit": search::RESULT_LIMIT,
            "discardedAfterLimit": scored.len().saturating_sub(search::RESULT_LIMIT),
        })
    });
    scored.truncate(search::RESULT_LIMIT);
    scored
}

fn snippet(text: &str) -> String {
    let lines: Vec<_> = text.split('\n').collect();
    let mut excerpt = lines.iter().take(8).copied().collect::<Vec<_>>().join("\n");
    if lines.len() > 8 {
        excerpt.push_str("\n…");
    }
    excerpt
}

fn run() -> Result<()> {
    let command_started = Instant::now();
    let args: Vec<String> = env::args().skip(1).collect();
    let cwd = env::current_dir()?;
    if args
        .first()
        .is_some_and(|arg| arg == "--help" || arg == "-h")
    {
        println!("{USAGE}");
        return Ok(());
    }
    if args.first().is_some_and(|arg| arg == "--version") {
        println!("oko {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args
        .first()
        .is_some_and(|arg| arg == "benchmark" || arg == "benchmark-items")
    {
        return benchmark::run(&args, &cwd);
    }
    if args.first().is_some_and(|arg| arg == "auth") {
        return auth::run(&args[1..], &cwd);
    }
    if args.first().is_some_and(|arg| arg == "mcp") {
        return mcp::run(&args[1..], &cwd);
    }
    if args.first().is_some_and(|arg| arg == "setup") {
        return setup::run(&args[1..], &cwd);
    }
    if args.first().is_some_and(|arg| arg == "lupa") {
        if matches!(&args[1..], [only] if only == "install") {
            let device = oko::lupa::install()?;
            return setup::without_graphics_card(&cwd, device.as_deref());
        }
        return oko::lupa::run(&args[1..]);
    }
    if args.first().is_some_and(|arg| arg == "ranker") {
        return ranker(&args[1..], &cwd);
    }
    if args.first().is_some_and(|arg| arg == "hook") {
        // The Claude Desktop bundle's hook: its running server does the work.
        #[cfg(unix)]
        if args.get(1).is_some_and(|arg| arg == "desktop-prompt") {
            desktop::hook();
            return Ok(());
        }
        // A prompt hook never waits for Lupa: it starts it for the next prompt.
        oko::lupa::autostart();
        if args.get(1).is_some_and(|arg| arg == "cursor-prompt") {
            return mcp::cursor_prompt(&args[2..], &cwd);
        }
        if args.get(1).is_some_and(|arg| arg == "antigravity-prompt") {
            return mcp::antigravity_prompt(&args[2..], &cwd);
        }
        return hook::run(&args[1..]);
    }
    if args.first().is_some_and(|arg| arg == "upgrade") {
        return update::run(&args[1..]);
    }
    if args.first().is_some_and(|arg| arg == "stats") {
        return oko::jev_log::run(&args[1..]);
    }
    let mut parsed =
        parse_arguments(&args).map_err(|error| anyhow::anyhow!("{error}\n\n{USAGE}"))?;
    // Deep mode asks Jev, whatever ranks ordinary searches.
    let without_lupa = !parsed.offline && !parsed.deep && !start_lupa();
    parsed.offline |= without_lupa;
    let offline_reason = if without_lupa {
        "Lupa is not running"
    } else {
        "--no-jev"
    };
    let key = if parsed.offline { None } else { api_key(&cwd)? };
    if let Some(input) = parsed.input {
        let items = read_items(&cwd.join(input))?;
        let ranking = rank_items(
            &parsed.question,
            &items,
            &RankOptions {
                api_key: key,
                offline: parsed.offline,
                intent: parsed.intent,
                ..Default::default()
            },
        )?;
        if ranking.omitted_count > 0 {
            eprintln!(
                "Notice: {} trailing items omitted to fit the request size budget.",
                ranking.omitted_count
            );
        }
        if parsed.json {
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"question": parsed.question, "ranking": ranking.method, "results": ranking.results, "omittedCount": ranking.omitted_count})
                )?
            );
        } else {
            println!(
                "Ranking: {}\nQuestion: {}\n",
                if ranking.method == "input" {
                    format!("input-order ({offline_reason})")
                } else {
                    ranking.method.clone()
                },
                parsed.question
            );
            if ranking.results.is_empty() {
                println!("No matching items.");
            }
            for (index, item) in ranking.results.iter().enumerate() {
                let source = item
                    .source
                    .as_ref()
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" ({s})"))
                    .unwrap_or_default();
                println!(
                    "{}. {}{} score={}\n{}\n",
                    index + 1,
                    item.id,
                    source,
                    item.score,
                    snippet(&item.text)
                );
            }
        }
    } else {
        if parsed.deep && key.is_none() {
            bail!("TYPESAFE_API_KEY is required for --deep investigation.");
        }
        let workspace = oko::search_cache::WorkspaceCache::new()
            .without_watching()
            .load(&cwd)?;
        let snapshot = workspace.snapshot;
        let mut investigation = None;
        let (results, retrieval) = if parsed.deep {
            let key = key
                .as_deref()
                .context("TYPESAFE_API_KEY is required for --deep investigation.")?;
            let mut provider_calls = Vec::new();
            let run = oko::investigate::investigate_snapshot_with(
                &parsed.question,
                &snapshot,
                parsed.intent,
                parsed.max_steps,
                |request| {
                    oko::ranking::call_jev_observed(request, key, "deep", &mut provider_calls)
                },
            )?;
            let results = run
                .results
                .iter()
                .map(|f| CodeResult::new(&f.chunk, f.score))
                .collect();
            let mut metadata = serde_json::to_value(&run)?;
            metadata.as_object_mut().unwrap().remove("results");
            metadata["providerCalls"] = serde_json::to_value(&provider_calls)?;
            let retrieval = Some(json!({
                "attempts": provider_calls.len(),
                "jevCalls": provider_calls,
            }));
            eprintln!(
                "Investigation: {} steps, {} Jev calls, stopped: {}",
                run.steps, run.rank_calls, run.stop_reason
            );
            investigation = Some(metadata);
            (results, retrieval)
        } else {
            let shortlist = if parsed.offline {
                snapshot.rank(&parsed.question)
            } else {
                snapshot.rank_with_intent(&parsed.question, parsed.intent)
            };
            // Same floor as the MCP server: named definitions lead the shortlist.
            let found =
                oko::floor::floor(&parsed.question, snapshot.navigation(), snapshot.chunks());
            if (parsed.callers
                || (oko::usages::asks_for_callers(&parsed.question)
                    && oko::usages::listing_can_stand_alone(&parsed.question)))
                && let Some(pin) = oko::floor::named_target(
                    &parsed.question,
                    snapshot.navigation(),
                    snapshot.chunks(),
                )
            {
                let pin = &pin;
                if parsed.json {
                    let listing = oko::usages::usages(
                        pin,
                        snapshot.navigation(),
                        &oko::usages::Scans::new(snapshot.chunks()),
                    );
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &json!({"question": parsed.question, "usages": listing})
                        )?
                    );
                } else {
                    let listing = oko::usages::listing(
                        pin,
                        snapshot.navigation(),
                        &oko::usages::Scans::new(snapshot.chunks()),
                        oko::usages::DEPENDENTS_BYTES,
                    );
                    print!("{}", listing.text);
                }
                return Ok(());
            }
            let shortlist = oko::floor::pinned_shortlist(&found.pins, shortlist);
            let (results, stats) = rank_code_with_stats(
                &parsed.question,
                &shortlist,
                snapshot.chunks(),
                if parsed.offline {
                    Reranker::Lexical
                } else {
                    Reranker::Model {
                        key,
                        patience: None,
                        recover: true,
                    }
                },
                parsed.intent,
                || {
                    Ok(further_candidates(
                        &snapshot,
                        &shortlist,
                        &parsed.question,
                        parsed.intent,
                    ))
                },
            )?;
            (results, Some(serde_json::to_value(stats)?))
        };
        let notice = if without_lupa {
            "Lupa is not running, so results are in keyword order."
        } else {
            "Lexical-only ranking requested via --no-jev."
        };
        // Without Lupa, `start_lupa` has already said so.
        if parsed.offline && !without_lupa {
            eprintln!("Notice: {notice}");
        }
        if parsed.json {
            let mut output = serde_json::json!({"question": parsed.question, "ranking": if parsed.offline { "lexical" } else { "jev" }, "reranker": if parsed.offline { None } else { oko::ranking::Backend::from_env().ok().map(|backend| backend.name()) }, "results": results});
            output["cache"] = serde_json::to_value(workspace.timings)?;
            if let Some(metadata) = investigation {
                output["investigation"] = metadata;
            }
            if let Some(stats) = retrieval {
                output["retrieval"] = stats;
            }
            output["timings"] = json!({
                "totalWallNs": command_started.elapsed().as_nanos() as u64,
                "totalMs": command_started.elapsed().as_millis() as u64,
            });
            if parsed.offline {
                output["notice"] = notice.into();
            }
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            println!(
                "Ranking: {}\nQuestion: {}\n",
                if parsed.offline {
                    format!("lexical-only ({offline_reason})")
                } else {
                    oko::ranking::Backend::from_env()
                        .map_or("jev", |backend| backend.name())
                        .to_owned()
                },
                parsed.question
            );
            if results.is_empty() {
                println!("No matching chunks.");
            }
            for (index, result) in results.iter().enumerate() {
                println!(
                    "{}. {}:{}-{} score={}",
                    index + 1,
                    result.path,
                    result.start_line,
                    result.end_line,
                    result.score
                );
                for line in snippet(&result.text).split('\n') {
                    println!("   {line}");
                }
                println!();
            }
        }
    }
    Ok(())
}

fn main() {
    if let Ok(cwd) = env::current_dir() {
        // SAFETY: nothing has started a thread yet.
        unsafe { bundle::choose_ranker(&env::args().skip(1).collect::<Vec<_>>(), &cwd) };
    }
    let outcome = {
        let _trace = oko::diagnostics::span("command", || {
            let command = env::args().nth(1);
            let name = match command.as_deref() {
                Some(
                    "ask" | "rank" | "mcp" | "hook" | "auth" | "setup" | "lupa" | "ranker"
                    | "upgrade" | "stats" | "benchmark" | "benchmark-items",
                ) => command.as_deref(),
                _ => None,
            };
            json!({"name": name, "version": env!("CARGO_PKG_VERSION")})
        });
        let outcome = run().and_then(|()| {
            // The server and the hook answer again by themselves. A one-shot
            // command has printed its answer already.
            let answers_again = matches!(env::args().nth(1).as_deref(), Some("mcp" | "hook"));
            if !answers_again && oko::search::text_failures() > 0 {
                bail!(
                    "Part of Oko's saved index could not be read, so this answer may be \
                     incomplete. The saved index repairs itself: run the command again."
                );
            }
            Ok(())
        });
        oko::diagnostics::event("command.outcome", || json!({"success": outcome.is_ok()}));
        outcome
    };
    if let Err(error) = outcome {
        oko::diagnostics::flush();
        eprintln!("Error: {error:#}");
        std::process::exit(1);
    }
    update_notice(&env::args().skip(1).collect::<Vec<_>>());
    oko::diagnostics::flush();
}

/// After a command typed in a terminal: "Oko X is out" when a newer release
/// exists, checked at most once a day. Never for the server, hooks or
/// upgrade, whose output another program reads.
fn update_notice(args: &[String]) {
    use std::io::IsTerminal;
    // Local-only mode makes no network calls.
    let quiet = args
        .iter()
        .any(|arg| arg == "--quiet" || arg == "--json" || arg == "--no-jev");
    let program = matches!(
        args.first().map(String::as_str),
        Some("mcp" | "hook" | "upgrade" | "benchmark" | "benchmark-items")
    );
    if quiet || program || !std::io::stderr().is_terminal() {
        return;
    }
    update::refresh(std::time::Duration::from_millis(1500));
    if let Some(notice) = update::notice() {
        eprintln!("\n{notice}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }
    #[test]
    fn arguments_and_errors() {
        assert_eq!(
            parse_arguments(&args(&["ask", "where", "is", "it?", "--json"]))
                .unwrap()
                .question,
            "where is it?"
        );
        assert!(parse_arguments(&args(&["rank", "q"])).is_err());
        assert!(parse_arguments(&args(&["ask", "--input", "x", "q"])).is_err());
        assert!(parse_arguments(&args(&["rank", "--input", "a", "--input", "b", "q"])).is_err());
        assert!(
            parse_arguments(&args(&["rank", "--input", "a", "q", "--no-jev"]))
                .unwrap()
                .offline
        );
    }
    #[test]
    fn bounded_json() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("items.json");
        std::fs::write(&path, "not JSON").unwrap();
        assert!(read_items(&path).is_err());
        std::fs::write(&path, vec![b'x'; 1024 * 1024 + 1]).unwrap();
        assert!(read_items(&path).unwrap_err().to_string().contains("1 MiB"));
    }
}
