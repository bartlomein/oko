//! Settings read from the environment: how long to wait for a reranker, and
//! what a prompt's answer does with spare room.
use super::*;

/// OKO_JEV_TIMEOUT_MS, between half a second and the provider's own timeout.
/// It bounds whichever reranker is chosen; a model served on this machine,
/// which reads whole chunks, gets the provider's full timeout by default.
pub(super) fn rank_patience() -> Duration {
    let default = match oko::ranking::Backend::from_env() {
        // Hosted decision models get Jev's patience.
        Ok(oko::ranking::Backend::Jev | oko::ranking::Backend::Decisions(_)) | Err(_) => {
            JEV_PATIENCE
        }
        Ok(oko::ranking::Backend::Api(_)) => oko::ranking::RANK_TIMEOUT,
    };
    std::env::var("OKO_JEV_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or(default, |ms| {
            Duration::from_millis(ms.clamp(500, oko::ranking::RANK_TIMEOUT.as_millis() as u64))
        })
}

/// The prompt hook's wait for each ranking call, OKO_PREFETCH_TIMEOUT_MS
/// overriding: Jev and the hosted decision models keep 2.5 s, a model served on this machine gets
/// [`PREFETCH_LOCAL_PATIENCE`].
pub(super) fn prefetch_patience() -> Duration {
    let default = match oko::ranking::Backend::from_env() {
        Ok(oko::ranking::Backend::Api(_)) => PREFETCH_LOCAL_PATIENCE,
        _ => PREFETCH_PATIENCE,
    };
    std::env::var("OKO_PREFETCH_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or(default, |ms| {
            Duration::from_millis(ms.clamp(500, oko::ranking::RANK_TIMEOUT.as_millis() as u64))
        })
}

/// Whether a prompt's answer that fits with room to spare shows more of the
/// chunks the ranker chose (`grow_into_spare_room`): on unless
/// `OKO_PREFETCH_GROW=0`.
pub(super) fn prefetch_grow() -> bool {
    grows(std::env::var("OKO_PREFETCH_GROW").ok().as_deref())
}

pub(super) fn grows(setting: Option<&str>) -> bool {
    setting.is_none_or(|value| value.trim() != "0")
}

/// Whether a prompt's answer shows again the picks its size fit dropped
/// (`put_back_dropped`), into the room left after growing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refill {
    /// The answer as the fit left it.
    Off,
    /// Grow first, then put back into what is left.
    AfterGrowing,
}

/// `OKO_PREFETCH_REFILL`, read for a prompt's answer.
pub(super) fn prefetch_refill() -> Refill {
    refills(
        std::env::var("OKO_PREFETCH_REFILL").ok().as_deref(),
        oko::ranking::Backend::from_env().ok().as_ref(),
    )
}

/// For a model served over the rerank API (`lupa`, `rerank-api`): on unless
/// the setting is `0`. Jev is never refilled,
/// whatever the setting: it accepts two or so candidates a list, so its fit
/// has almost nothing to drop, and its answers stay as they are.
pub(super) fn refills(setting: Option<&str>, backend: Option<&oko::ranking::Backend>) -> Refill {
    if !matches!(backend, Some(oko::ranking::Backend::Api(_))) {
        return Refill::Off;
    }
    match setting.map(str::trim) {
        Some("0") => Refill::Off,
        _ => Refill::AfterGrowing,
    }
}

/// Whether a prompt's answer opens with the header that sends a follow-up to
/// the files (`oko::prefetch::LOCAL_HEADER`): for a model served over the
/// rerank API (`lupa`, `rerank-api`), unless `OKO_PREFETCH_READ_HINT=0`.
pub(super) fn prefetch_read_hint() -> bool {
    read_hints(
        std::env::var("OKO_PREFETCH_READ_HINT").ok().as_deref(),
        oko::ranking::Backend::from_env().ok().as_ref(),
    )
}

/// Jev keeps its header whatever the setting: it was written for Jev's
/// answers, which seldom lack a part.
pub(super) fn read_hints(setting: Option<&str>, backend: Option<&oko::ranking::Backend>) -> bool {
    matches!(backend, Some(oko::ranking::Backend::Api(_)))
        && setting.is_none_or(|value| value.trim() != "0")
}

/// Only a successful Lupa judgement may recover positively scored helper
/// evidence for the initial hook. Other backends and lexical fallback retain
/// their existing packets, including when Lupa is configured but disabled.
pub(super) fn lupa_helper_threshold(
    backend: Option<&oko::ranking::Backend>,
    judged: bool,
    local_only: bool,
) -> Option<f64> {
    match backend {
        Some(oko::ranking::Backend::Api(api)) if api.name == "lupa" && judged && !local_only => {
            Some(api.threshold)
        }
        _ => None,
    }
}

/// Lupa's raw-score bar for answering a prompt that the reader calls "not code".
///
/// The reader turns away many plain-English code requests ("zero-size channel panics on
/// creation"), and each one costs the agent a search of its own. With Lupa as the ranker such a
/// prompt is searched anyway, and the answer is sent only when Lupa's best raw score reaches
/// this bar, so chat and chores stay quiet.
// 10 on the scale Lupa's server returns, which sits about 15 above a bare logit.
pub(super) const LUPA_OPEN_GATE: f64 = 10.0;

/// The bar from an optional `OKO_LUPA_OPEN_GATE` value. Unset keeps the default, a finite
/// number replaces it, and anything else (`off`) closes the gate again.
pub(super) fn open_gate_bar(setting: Option<&str>) -> Option<f64> {
    match setting {
        None => Some(LUPA_OPEN_GATE),
        Some(value) => value
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|bar| bar.is_finite()),
    }
}

/// The open gate exists only where Lupa's own judgement is in use: not for other backends and
/// not offline.
pub(super) fn lupa_open_gate(local_only: bool) -> Option<f64> {
    lupa_helper_threshold(
        oko::ranking::Backend::from_env().ok().as_ref(),
        true,
        local_only,
    )?;
    open_gate_bar(std::env::var("OKO_LUPA_OPEN_GATE").ok().as_deref())
}

/// Whether the best judged score clears the bar. Scores are probabilities: the sigmoid of
/// Lupa's raw score.
pub(super) fn clears_open_gate(best: f64, bar: f64) -> bool {
    best >= 1.0 / (1.0 + (-bar).exp())
}

/// Prose edit recognition is confined to an active Lupa backend. A generic
/// rerank API, hosted backend, invalid configuration or offline mode retains
/// the shared reader, including every early rejection and parsed field.
pub(super) fn read_prefetch_prompt(
    prompt: &str,
    backend: Option<&oko::ranking::Backend>,
    local_only: bool,
) -> std::result::Result<oko::prefetch::Prompt, &'static str> {
    if !local_only && matches!(backend, Some(oko::ranking::Backend::Api(api)) if api.name == "lupa")
    {
        let parsed = oko::prefetch::read_for_lupa(prompt)?;
        if parsed.code_shaped && !oko::prefetch::read(prompt)?.code_shaped {
            diagnostics::event(
                "prefetch.lupa_edit_request",
                || json!({"question": parsed.question, "recognized": true}),
            );
        }
        Ok(parsed)
    } else {
        oko::prefetch::read(prompt)
    }
}
