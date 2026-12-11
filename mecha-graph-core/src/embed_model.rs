//! The embedding models this crate knows, keyed by the configured name
//! (`MECHA_GRAPH_EMBED_MODEL`, else `[llm] embed_model`), and the two things
//! that follow from the name and are silently wrong when they do not:
//!
//! - **how an input is worded** ([`PromptStyle`]) — every model family was
//!   trained on its own prompt convention, and the wrong one still returns a
//!   vector of the right width, just a worse one;
//! - **where its cosine thresholds sit** ([`CosineThresholds`]) — a cosine
//!   scale is a property of one model (nomic put unrelated text at 0.56,
//!   Qwen3 at 0.28), so a threshold measured on one model means something
//!   else on the next.
//!
//! Both used to be harrier's, hard-coded. The table makes them follow the
//! model, and the rule it carries is the important part: **an unset
//! threshold is never filled in from another model's scale.** A model whose
//! entry is `None` for a threshold (or a model the table does not know) has
//! every stage that needs that threshold *skipped*, loudly, until the owner
//! measures it on their own store and sets it in the config file. Harrier's
//! number on another model's scale would not fail; it would auto-reject,
//! auto-fold and auto-group on a line nobody drew.

use crate::embed::PromptStyle;
use crate::integrations::LlmConfig;
use serde::Serialize;
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

/// What the embedder is called when nothing is configured. Not in the table,
/// so an unconfigured install gets harrier's prompt wording and no
/// thresholds — see [`known_model`].
pub const DEFAULT_EMBED_MODEL: &str = "embed";

/// The model this store was built on, and the one the others' thresholds
/// are matched to (Qwen3-style prompts, 1024 dims).
pub const HARRIER: &str = "harrier-oss-v1-0.6b";
/// EmbeddingGemma 2 (768 dims): `title: … | text: …` documents and
/// `task: … | query: …` queries. Thresholds rate-matched to harrier's
/// (see `EMBEDDINGGEMMA_2_THRESHOLDS`).
pub const EMBEDDINGGEMMA_2: &str = "embeddinggemma-2";
/// WeMM-Embedding-Omni-5B (2560 dims), served by stock llama-server with
/// `--pooling last`: a chat-template prompt ending in `<embedding>`.
/// Thresholds rate-matched to harrier's (see `WEMM_OMNI_5B_THRESHOLDS`).
pub const WEMM_OMNI_5B: &str = "wemm-embedding-omni-5b";

/// Every cosine threshold calibrated on an embedding model's scale.
///
/// `None` means "not measured for this model": the stage that reads it is
/// skipped, never run on a borrowed number. Co-occurrence statistics (NPMI,
/// Adamic–Adar, resource allocation) are not here — they are counts, not
/// cosines, and do not move when the embedder does.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize)]
pub struct CosineThresholds {
    /// Same-subject cosine at or above which a candidate is a duplicate
    /// (precheck's semantic dedup, the rejection memory's paraphrase match,
    /// and `dedupe-facts`' default floor).
    pub dup: Option<f64>,
    /// The "similar" line: precheck flags the band `[flag, dup)` for review,
    /// and the review queue's within-class groups and `--like` cascades use
    /// it as their floor (shared on purpose — see `similar.rs`).
    pub flag: Option<f64>,
    /// Precheck's triage fold: same subject, predicate and object, cosine in
    /// `[restatement, dup)`, folds into the existing fact as an observation.
    pub restatement: Option<f64>,
    /// The cross-class grouping floor (`review --groups --across-classes`).
    pub global_group: Option<f64>,
    /// The kNN linker's floor on MEAN-CENTERED cosine between node centroids
    /// of episode vectors. Centering removes the corpus-wide component, but
    /// what is left is still that model's geometry, so it is model-bound.
    pub knn: Option<f64>,
}

/// One threshold, by name — for config keys, env vars and messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Threshold {
    Dup,
    Flag,
    Restatement,
    GlobalGroup,
    Knn,
}

impl Threshold {
    pub const ALL: [Threshold; 5] = [
        Threshold::Dup,
        Threshold::Flag,
        Threshold::Restatement,
        Threshold::GlobalGroup,
        Threshold::Knn,
    ];

    /// The `[llm]` key in `~/.mecha-graph/config.toml` that overrides it.
    pub fn config_key(self) -> &'static str {
        match self {
            Threshold::Dup => "embed_dup_threshold",
            Threshold::Flag => "embed_flag_threshold",
            Threshold::Restatement => "embed_restatement_threshold",
            Threshold::GlobalGroup => "embed_global_group_threshold",
            Threshold::Knn => "embed_knn_threshold",
        }
    }

    /// The environment variable that overrides it (and the config file).
    pub fn env_var(self) -> &'static str {
        match self {
            Threshold::Dup => "MECHA_GRAPH_EMBED_DUP_THRESHOLD",
            Threshold::Flag => "MECHA_GRAPH_EMBED_FLAG_THRESHOLD",
            Threshold::Restatement => "MECHA_GRAPH_EMBED_RESTATEMENT_THRESHOLD",
            Threshold::GlobalGroup => "MECHA_GRAPH_EMBED_GLOBAL_GROUP_THRESHOLD",
            Threshold::Knn => "MECHA_GRAPH_EMBED_KNN_THRESHOLD",
        }
    }

    /// What it decides, for a message that has to say what was skipped.
    pub fn what(self) -> &'static str {
        match self {
            Threshold::Dup => "duplicate threshold",
            Threshold::Flag => "similar/grouping threshold",
            Threshold::Restatement => "restatement (fold) threshold",
            Threshold::GlobalGroup => "cross-class grouping threshold",
            Threshold::Knn => "kNN link threshold",
        }
    }

    fn config_value(self, cfg: &LlmConfig) -> Option<f64> {
        match self {
            Threshold::Dup => cfg.embed_dup_threshold,
            Threshold::Flag => cfg.embed_flag_threshold,
            Threshold::Restatement => cfg.embed_restatement_threshold,
            Threshold::GlobalGroup => cfg.embed_global_group_threshold,
            Threshold::Knn => cfg.embed_knn_threshold,
        }
    }
}

impl CosineThresholds {
    pub fn get(&self, t: Threshold) -> Option<f64> {
        match t {
            Threshold::Dup => self.dup,
            Threshold::Flag => self.flag,
            Threshold::Restatement => self.restatement,
            Threshold::GlobalGroup => self.global_group,
            Threshold::Knn => self.knn,
        }
    }

    fn slot(&mut self, t: Threshold) -> &mut Option<f64> {
        match t {
            Threshold::Dup => &mut self.dup,
            Threshold::Flag => &mut self.flag,
            Threshold::Restatement => &mut self.restatement,
            Threshold::GlobalGroup => &mut self.global_group,
            Threshold::Knn => &mut self.knn,
        }
    }

    /// The thresholds that are unset, in [`Threshold::ALL`] order.
    pub fn unset(&self) -> Vec<Threshold> {
        Threshold::ALL
            .into_iter()
            .filter(|t| self.get(*t).is_none())
            .collect()
    }
}

/// What the table knows about one model.
#[derive(Debug, Clone, Copy)]
pub struct KnownModel {
    pub name: &'static str,
    pub style: PromptStyle,
    pub thresholds: CosineThresholds,
    /// Where `calibrate-groups` starts its cosine sweep, in hundredths —
    /// the instrument that re-opens a stage switched off for want of a
    /// threshold must be able to see where this model puts near-repeats.
    pub sweep_from_pct: u32,
    /// The width the thresholds were measured at. A truncated (Matryoshka)
    /// width is another cosine scale, so at any other `embed_dims` the
    /// table's lines do not apply and the model counts as unmeasured.
    pub native_dims: usize,
    /// The passage cap (characters) the lines were measured at, and the
    /// cap used when `embed_max_chars` is not set. A longer cap is another
    /// input, so another vector for every long episode; and the kNN linker
    /// centres over all centroids, so it moves every centred cosine, not
    /// only the long nodes' (review of #32).
    pub max_chars: usize,
}

/// The sweep start for a model whose scale has not been measured: low
/// enough to hold paraphrases on a Qwen3-like scale (same claim ~0.69,
/// unrelated ~0.28), where harrier's 0.80 would show nothing at all.
pub const UNMEASURED_SWEEP_FROM_PCT: u32 = 50;

/// Where calibration sweeps start for `name`, in hundredths. Keyed on
/// (model, width) like the statement lines it calibrates: a known model at
/// a width its lines were not measured at is swept as unmeasured, so the
/// instrument that re-opens its stages can see a compressed scale. The
/// passage cap is not in the key: it moves only the kNN line, which the
/// sweep does not calibrate.
pub fn calibration_sweep_from_pct(name: &str, dims: usize) -> u32 {
    known_model(name)
        .filter(|m| m.native_dims == dims)
        .map_or(UNMEASURED_SWEEP_FROM_PCT, |m| m.sweep_from_pct)
}

/// The table entry for `name` if all its lines hold here: at the width and
/// the passage cap they were measured at. Another width is another scale
/// for every line. Another cap reaches only the kNN line: it is other text
/// for every long episode, and through the centring every centred cosine;
/// the statement lines compare sentences no cap touches, so
/// [`resolve_thresholds`] keeps them (review of #32).
pub fn measured(name: &str, dims: usize, max_chars: usize) -> Option<&'static KnownModel> {
    known_model(name).filter(|m| m.native_dims == dims && m.max_chars == max_chars)
}

/// The passage cap in force: the environment, else `[llm] embed_max_chars`,
/// else the model's own measured cap, else 24,000. One answer for the
/// embedder and the thresholds, so the two cannot disagree.
pub fn resolve_max_chars(
    model: &str,
    cfg: &LlmConfig,
    env: impl Fn(&str) -> Option<String>,
) -> usize {
    // A cap that is not a positive whole number is refused with a warning
    // and treated as absent, as a threshold outside [-1, 1] is: now that the
    // cap gates the lines, a silent fall-through is the wrong way to be
    // quiet (review of #32).
    let usable = |what: &str, v: Option<usize>, raw: &str| match v {
        Some(n) if n > 0 => Some(n),
        _ => {
            warn_once(&format!("{what}={raw}"), || {
                format!("mecha-graph: {what}={raw:?} is not a positive character count — ignored")
            });
            None
        }
    };
    env("MECHA_GRAPH_EMBED_MAX_CHARS")
        .and_then(|raw| usable("MECHA_GRAPH_EMBED_MAX_CHARS", raw.trim().parse().ok(), &raw))
        .or(cfg
            .embed_max_chars
            .and_then(|n| usable("[llm] embed_max_chars", Some(n), &n.to_string())))
        .or(known_model(model).map(|m| m.max_chars))
        .unwrap_or(DEFAULT_MAX_CHARS)
}

/// The passage cap every store was embedded at before a model could carry
/// its own. A store's recorded identity names its cap only when it is not
/// this, so a store written before the cap was recorded reads as written at
/// it (`Embedder::index_identity`).
pub const DEFAULT_MAX_CHARS: usize = 24_000;

/// Harrier's thresholds: today's numbers, exactly, so a harrier store
/// behaves as it did before the table existed. The calibration that chose
/// each lives beside its constant (`precheck.rs`, `similar.rs`,
/// `linkers.rs`); the kNN floor predates harrier (set on the nomic store on
/// 2026-08-03) and was carried across the migration unchanged.
pub const HARRIER_THRESHOLDS: CosineThresholds = CosineThresholds {
    dup: Some(crate::precheck::SEMANTIC_DUP_THRESHOLD),
    flag: Some(crate::precheck::SEMANTIC_FLAG_THRESHOLD),
    restatement: Some(crate::precheck::RESTATEMENT_THRESHOLD),
    global_group: Some(crate::similar::GLOBAL_GROUP_THRESHOLD),
    knn: Some(crate::linkers::KNN_SIM_THRESHOLD),
};

/// Unmeasured: every stage that reads a cosine threshold is skipped until
/// the owner sets one (`[llm] embed_*_threshold`).
const UNMEASURED: CosineThresholds = CosineThresholds {
    dup: None,
    flag: None,
    restatement: None,
    global_group: None,
    knn: None,
};

/// EmbeddingGemma 2's and WeMM-Omni-5B's, rate-matched to harrier's on the
/// owner's graph (2026-12-11): each line passes the share harrier's passes.
/// The statement lines by the share of 4,000 candidate statements whose
/// nearest other clears the line (Document wording, as precheck embeds
/// them); kNN by the share of same-type centroid pairs, over 362 nodes built
/// from 22,649 episodes. Harrier passes 1.4%, 8.8% and 27.7% of statements
/// at dup, restatement and flag, and 25.8% of kNN pairs. Each model's
/// lines hold at its own `max_chars` (the cap the episodes were embedded at).
/// The two restatement lines are both 0.921 by measurement, not by copy:
/// 0.9214 each, recomputed from the vectors.
///
/// Both sweep from 0.80, as harrier does: their flag lines (0.875, 0.858)
/// sit above it, so `calibrate-groups` shows the band in force. Re-measure a
/// flag line below 0.80 and the sweep start must move with it, or the curve
/// reads as "no near-repeats". The sweep steps in hundredths, so it can
/// check these lines only to ±0.01. The method and its limits are in
/// docs/EMBEDDING-RESEARCH.md §Other models.
const EMBEDDINGGEMMA_2_THRESHOLDS: CosineThresholds = CosineThresholds {
    dup: Some(0.975),
    flag: Some(0.875),
    restatement: Some(0.921),
    global_group: Some(0.921),
    knn: Some(0.146),
};
const WEMM_OMNI_5B_THRESHOLDS: CosineThresholds = CosineThresholds {
    dup: Some(0.976),
    flag: Some(0.858),
    restatement: Some(0.921),
    global_group: Some(0.921),
    knn: Some(0.123),
};

pub const KNOWN_MODELS: &[KnownModel] = &[
    KnownModel {
        name: HARRIER,
        style: PromptStyle::Qwen3,
        thresholds: HARRIER_THRESHOLDS,
        sweep_from_pct: 80,
        native_dims: 1024,
        max_chars: 24_000,
    },
    KnownModel {
        name: EMBEDDINGGEMMA_2,
        native_dims: 768,
        style: PromptStyle::EmbeddingGemma,
        thresholds: EMBEDDINGGEMMA_2_THRESHOLDS,
        sweep_from_pct: 80,
        // A choice, not a limit: 24,000 characters would fit the server's
        // 8,192-token batch too. 8,000 mirrors mecha's own passage clip and
        // is what the bake-off and the calibration ran at; the owner kept it
        // on 2026-12-11, having weighed it: 112 of 22,666 episodes (0.5%)
        // run past it, and one vector of a 24,000-character episode is a
        // blur of it anyway — splitting long episodes is the fix for them,
        // not a longer cap. Raising it means measuring these lines again. A
        // passage past it is recorded as a cap clip, never silently partial.
        max_chars: 8_000,
    },
    KnownModel {
        name: WEMM_OMNI_5B,
        native_dims: 2560,
        style: PromptStyle::Wemm,
        thresholds: WEMM_OMNI_5B_THRESHOLDS,
        sweep_from_pct: 80,
        max_chars: 24_000,
    },
];

/// The table's entry for a configured model name, matched exactly — a name
/// is an identity here, and a near-miss is reported as unknown rather than
/// guessed at.
pub fn known_model(name: &str) -> Option<&'static KnownModel> {
    KNOWN_MODELS.iter().find(|m| m.name == name)
}

/// The prompt style for a configured model name. An unknown name keeps the
/// Qwen3/harrier wording, which is what every store was built with before
/// this table, and says so once per process per name.
pub fn style_for(name: &str) -> PromptStyle {
    match known_model(name) {
        Some(m) => m.style,
        None => {
            warn_once(name, || {
                format!(
                    "mecha-graph: embedding model '{name}' is not one this build knows \
                     ({}) — using harrier/Qwen3 prompt wording, and no cosine thresholds: \
                     the semantic stages stay off until [llm] embed_*_threshold is set",
                    KNOWN_MODELS
                        .iter()
                        .map(|m| m.name)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            });
            PromptStyle::Qwen3
        }
    }
}

/// Print `msg` the first time `key` is seen in this process.
pub(crate) fn warn_once(key: &str, msg: impl FnOnce() -> String) {
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let first = WARNED
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .map(|mut s| s.insert(key.to_string()))
        .unwrap_or(true);
    if first {
        eprintln!("{}", msg());
    }
}

/// The configured model name: `MECHA_GRAPH_EMBED_MODEL`, else
/// `[llm] embed_model`, else [`DEFAULT_EMBED_MODEL`].
pub fn configured_model(cfg: &LlmConfig) -> String {
    std::env::var("MECHA_GRAPH_EMBED_MODEL")
        .ok()
        .or_else(|| cfg.embed_model.clone())
        .unwrap_or_else(|| DEFAULT_EMBED_MODEL.to_string())
}

/// The thresholds in force for `model` at `dims`: per threshold, the
/// environment variable, else the config file's `[llm]` key, else the
/// table — and an unknown model's table entry is all `None`, as is a known
/// model's at any width or passage cap but the ones its lines were measured
/// at ([`measured`]). `env` is a parameter so tests do not have to mutate
/// the process environment.
///
/// A value that is not a number in `[-1, 1]` is refused with a warning and
/// treated as absent, so it falls through to the next source rather than
/// becoming a threshold nothing can reach (or everything can).
pub fn resolve_thresholds(
    model: &str,
    dims: usize,
    cfg: &LlmConfig,
    env: impl Fn(&str) -> Option<String>,
) -> CosineThresholds {
    let cap = resolve_max_chars(model, cfg, &env);
    let mut out = known_model(model)
        .filter(|m| m.native_dims == dims)
        .map(|m| m.thresholds)
        .unwrap_or(UNMEASURED);
    // The one line a passage cap moves: episodes are long, statements are
    // not (see [`measured`]).
    if measured(model, dims, cap).is_none() {
        out.knn = None;
    }
    for t in Threshold::ALL {
        let from_env = env(t.env_var()).and_then(|raw| match raw.trim().parse::<f64>() {
            Ok(v) if valid(v) => Some(v),
            _ => {
                // Once per bad value: `Embedder::default()` resolves on every
                // construction, and the TUI builds one per verdict.
                warn_once(&format!("{}={raw}", t.env_var()), || {
                    format!(
                        "mecha-graph: {}={raw:?} is not a cosine in [-1, 1] — ignored",
                        t.env_var()
                    )
                });
                None
            }
        });
        let from_cfg = t.config_value(cfg).and_then(|v| {
            if valid(v) {
                Some(v)
            } else {
                warn_once(&format!("{}={v}", t.config_key()), || {
                    format!(
                        "mecha-graph: [llm] {} = {v} is not a cosine in [-1, 1] — ignored",
                        t.config_key()
                    )
                });
                None
            }
        });
        if let Some(v) = from_env.or(from_cfg) {
            *out.slot(t) = Some(v);
        }
    }
    // The lines precheck reads are an ORDER, not five numbers: the dup arm
    // is tested first, so a flag line at or above the dup line is never
    // reached, and a restatement band [restatement, dup) at or above it is
    // empty. Either way a lane reports zeros forever while looking
    // configured — so an inverted line is refused back to unset, which
    // turns the lane off loudly (and auto-accept with it) instead.
    // Harrier's constants were ordered by their literals; five hand-set
    // keys on a new scale are not (found on review).
    if let Some(dup) = out.dup {
        for t in [Threshold::Flag, Threshold::Restatement] {
            if let Some(v) = out.get(t).filter(|v| *v >= dup) {
                warn_once(&format!("order:{}={v}>={dup}", t.config_key()), || {
                    format!(
                        "mecha-graph: {} {v} is not below {} {dup} — the lane could never \
                             fire, so it is treated as unset (check [llm] / the env vars)",
                        t.config_key(),
                        Threshold::Dup.config_key()
                    )
                });
                *out.slot(t) = None;
            }
        }
    }
    out
}

fn valid(v: f64) -> bool {
    v.is_finite() && (-1.0..=1.0).contains(&v)
}

/// The one message every skipped stage prints: which model, which
/// threshold, what was skipped, and exactly what to set — and, for a known
/// model at a width its lines were not measured at, that the width is why
/// (found on review: the docs give harrier a dup line, and a message that
/// says it has none at 512 dims hides the cure).
pub fn unset_message(
    model: &str,
    dims: usize,
    max_chars: usize,
    t: Threshold,
    skipped: &str,
) -> String {
    // Only when the native width has this line: telling someone to
    // re-embed at a width that is just as unmeasured is a full rebuild for
    // the same message back (found on review).
    // Every mismatch at once: naming only the first costs a full rebuild
    // to learn the second (review of #32).
    let width = match known_model(model).filter(|m| m.thresholds.get(t).is_some()) {
        Some(m) => {
            let mut off = Vec::new();
            if m.native_dims != dims {
                off.push(format!(
                    "{dims} dims (measured at {}: set [llm] embed_dims = {})",
                    m.native_dims, m.native_dims
                ));
            }
            if m.max_chars != max_chars && t == Threshold::Knn {
                off.push(format!(
                    "a {max_chars}-character passage cap (measured at {}: unset [llm] \
                     embed_max_chars and MECHA_GRAPH_EMBED_MAX_CHARS, or set them to {})",
                    m.max_chars, m.max_chars
                ));
            }
            if off.is_empty() {
                String::new()
            } else {
                format!(
                    " at {} — re-embed after the change, or measure here",
                    off.join(" and ")
                )
            }
        }
        None => String::new(),
    };
    format!(
        "embedding model '{model}' has no calibrated {}{width} — {skipped} skipped rather than \
         run on another model's cosine scale. Measure it on this store, then set \
         [llm] {} in ~/.mecha-graph/config.toml (or {})",
        t.what(),
        t.config_key(),
        t.env_var()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    /// The width cure is named only where it cures: a measured model at
    /// another width is told its own (harrier 1024, WeMM 2560); a name the
    /// table does not know has no width to be told.
    #[test]
    fn the_width_cure_is_named_only_where_it_cures() {
        let h = unset_message(HARRIER, 768, 24_000, Threshold::Dup, "x");
        assert!(h.contains("embed_dims = 1024"), "{h}");
        let w = unset_message(WEMM_OMNI_5B, 1024, 24_000, Threshold::Dup, "x");
        assert!(w.contains("embed_dims = 2560"), "{w}");
        let u = unset_message("some-new-embedder", 1024, 24_000, Threshold::Dup, "x");
        assert!(!u.contains("embed_dims ="), "{u}");
    }

    #[test]
    fn the_table_names_exactly_three_models() {
        let names: Vec<&str> = KNOWN_MODELS.iter().map(|m| m.name).collect();
        assert_eq!(
            names,
            [
                "harrier-oss-v1-0.6b",
                "embeddinggemma-2",
                "wemm-embedding-omni-5b"
            ]
        );
        assert_eq!(known_model(HARRIER).unwrap().style, PromptStyle::Qwen3);
        assert_eq!(
            known_model(EMBEDDINGGEMMA_2).unwrap().style,
            PromptStyle::EmbeddingGemma
        );
        assert_eq!(known_model(WEMM_OMNI_5B).unwrap().style, PromptStyle::Wemm);
    }

    /// Harrier's entry is today's numbers, exactly — the guarantee that a
    /// harrier store behaves as it did before thresholds followed the model.
    #[test]
    fn harrier_keeps_todays_numbers() {
        let t = resolve_thresholds(HARRIER, native(HARRIER), &LlmConfig::default(), no_env);
        assert_eq!(t.dup, Some(0.97));
        assert_eq!(t.flag, Some(0.83));
        assert_eq!(t.restatement, Some(0.90));
        assert_eq!(t.global_group, Some(0.90));
        assert_eq!(t.knn, Some(0.15));
        assert!(t.unset().is_empty());
    }

    /// A name the table does not know borrows no one's scale.
    #[test]
    fn unknown_models_and_off_native_widths_have_no_thresholds() {
        for model in ["embed", "Harrier-OSS-v1-0.6B"] {
            let t = resolve_thresholds(model, native(model), &LlmConfig::default(), no_env);
            assert_eq!(t, CosineThresholds::default(), "{model}");
            assert_eq!(t.unset(), Threshold::ALL.to_vec(), "{model}");
        }
        for (model, off) in [
            (HARRIER, 768),
            (EMBEDDINGGEMMA_2, 512),
            (WEMM_OMNI_5B, 1024),
        ] {
            let t = resolve_thresholds(model, off, &LlmConfig::default(), no_env);
            assert_eq!(t, CosineThresholds::default(), "{model} at {off}");
        }
    }

    /// Harrier's calibration sweep is the one it always had; a model whose
    /// scale is unknown is swept from low enough to see its near-repeats.
    #[test]
    fn the_calibration_sweep_follows_the_model() {
        assert_eq!(calibration_sweep_from_pct(HARRIER, 1024), 80);
        assert_eq!(
            calibration_sweep_from_pct(HARRIER, 512),
            50,
            "another width"
        );
        for model in [EMBEDDINGGEMMA_2, WEMM_OMNI_5B] {
            assert_eq!(
                calibration_sweep_from_pct(model, native(model)),
                80,
                "{model}"
            );
        }
        assert_eq!(calibration_sweep_from_pct("embed", 768), 50, "unknown");
    }

    /// The other two carry their own measured lines at their own width —
    /// never harrier's — every line set, and each ordered as the refusal
    /// rule needs (flag and restatement under dup). At another width they
    /// are unmeasured, like harrier.
    #[test]
    fn the_measured_models_carry_their_own_lines() {
        for model in [EMBEDDINGGEMMA_2, WEMM_OMNI_5B] {
            let t = resolve_thresholds(model, native(model), &LlmConfig::default(), no_env);
            assert!(t.unset().is_empty(), "{model}: {t:?}");
            assert_ne!(t, HARRIER_THRESHOLDS, "{model}");
            let dup = t.dup.unwrap();
            assert!(
                t.flag.unwrap() < dup && t.restatement.unwrap() < dup,
                "{model}"
            );
            let off = resolve_thresholds(model, 1024, &LlmConfig::default(), no_env);
            assert_eq!(off.unset().len(), Threshold::ALL.len(), "{model} at 1024");
        }
    }

    /// The width a model's lines were measured at, or the default for an
    /// unknown name.
    fn native(model: &str) -> usize {
        known_model(model).map_or(768, |m| m.native_dims)
    }

    /// A cap that is not a positive whole number is ignored, not obeyed
    /// silently, and `0` never empties every input (review of #32).
    #[test]
    fn a_cap_that_is_not_a_count_is_ignored() {
        let env = |v: &'static str| {
            move |k: &str| (k == "MECHA_GRAPH_EMBED_MAX_CHARS").then(|| v.to_string())
        };
        let d = LlmConfig::default();
        assert_eq!(resolve_max_chars(HARRIER, &d, env("8,000")), 24_000);
        assert_eq!(resolve_max_chars(HARRIER, &d, env("0")), 24_000);
        assert_eq!(resolve_max_chars(HARRIER, &d, env("16000")), 16_000);
        let zero = LlmConfig {
            embed_max_chars: Some(0),
            ..LlmConfig::default()
        };
        assert_eq!(resolve_max_chars(EMBEDDINGGEMMA_2, &zero, no_env), 8_000);
    }

    /// A known model at a passage cap its lines were not measured at is
    /// unmeasured, exactly as at another width, and the message names the
    /// cap as the reason (review of #32). Its own cap, set explicitly, is
    /// still measured.
    #[test]
    fn another_passage_cap_is_another_scale() {
        let cfg = LlmConfig {
            embed_max_chars: Some(24_000),
            ..LlmConfig::default()
        };
        // Only the kNN line reads episode vectors; the statement lines
        // compare sentences no cap touches, and stay (review of #32).
        let t = resolve_thresholds(EMBEDDINGGEMMA_2, 768, &cfg, no_env);
        assert_eq!(t.knn, None);
        assert_eq!(t.dup, EMBEDDINGGEMMA_2_THRESHOLDS.dup);
        assert_eq!(t.global_group, EMBEDDINGGEMMA_2_THRESHOLDS.global_group);
        assert_eq!(calibration_sweep_from_pct(EMBEDDINGGEMMA_2, 768), 80);
        let flag = unset_message(EMBEDDINGGEMMA_2, 768, 24_000, Threshold::Flag, "x");
        assert!(!flag.contains("passage cap"), "{flag}");
        let env = |k: &str| (k == "MECHA_GRAPH_EMBED_MAX_CHARS").then(|| "8000".to_string());
        assert_eq!(
            resolve_max_chars(EMBEDDINGGEMMA_2, &cfg, env),
            8_000,
            "env wins"
        );
        assert!(resolve_thresholds(EMBEDDINGGEMMA_2, 768, &cfg, env)
            .knn
            .is_some());
        let m = unset_message(EMBEDDINGGEMMA_2, 768, 24_000, Threshold::Knn, "x");
        assert!(m.contains("measured at 8000"), "{m}");
        assert_eq!(
            resolve_max_chars(EMBEDDINGGEMMA_2, &LlmConfig::default(), no_env),
            8_000
        );
        assert_eq!(
            resolve_max_chars(HARRIER, &LlmConfig::default(), no_env),
            24_000
        );
    }

    /// A known model at a width its lines were not measured at is
    /// unmeasured: a truncated width is another cosine scale.
    #[test]
    fn another_width_is_another_scale() {
        let no_env = |_: &str| None;
        assert_eq!(
            resolve_thresholds(HARRIER, 1024, &LlmConfig::default(), no_env),
            HARRIER_THRESHOLDS
        );
        let t = resolve_thresholds(HARRIER, 512, &LlmConfig::default(), no_env);
        assert_eq!(t.unset().len(), Threshold::ALL.len(), "{t:?}");
        // An owner's measured override still applies at that width.
        let cfg = LlmConfig {
            embed_dup_threshold: Some(0.95),
            ..Default::default()
        };
        assert_eq!(
            resolve_thresholds(HARRIER, 512, &cfg, no_env).dup,
            Some(0.95)
        );
    }

    /// A flag or restatement line at or above the dup line could never
    /// fire; it is refused back to unset, so its lane goes off loudly.
    #[test]
    fn an_inverted_line_is_refused_to_unset() {
        let cfg = LlmConfig {
            embed_dup_threshold: Some(0.88),
            embed_flag_threshold: Some(0.90),
            embed_restatement_threshold: Some(0.88),
            ..Default::default()
        };
        let t = resolve_thresholds(EMBEDDINGGEMMA_2, native(EMBEDDINGGEMMA_2), &cfg, |_| None);
        assert_eq!((t.dup, t.flag, t.restatement), (Some(0.88), None, None));
        let ordered = LlmConfig {
            embed_dup_threshold: Some(0.88),
            embed_flag_threshold: Some(0.70),
            embed_restatement_threshold: Some(0.80),
            ..Default::default()
        };
        let t = resolve_thresholds(EMBEDDINGGEMMA_2, native(EMBEDDINGGEMMA_2), &ordered, |_| {
            None
        });
        assert_eq!(
            (t.dup, t.flag, t.restatement),
            (Some(0.88), Some(0.70), Some(0.80))
        );
        // Harrier's own lines pass their own check.
        assert_eq!(
            resolve_thresholds(HARRIER, native(HARRIER), &LlmConfig::default(), |_| None),
            HARRIER_THRESHOLDS
        );
    }

    #[test]
    fn an_unknown_model_keeps_the_qwen3_wording() {
        assert_eq!(style_for("some-new-embedder"), PromptStyle::Qwen3);
    }

    /// Config sets a threshold per key; the environment beats the config;
    /// what neither sets stays as the table has it.
    #[test]
    fn config_and_env_override_one_threshold_at_a_time() {
        let cfg = LlmConfig {
            embed_dup_threshold: Some(0.91),
            embed_flag_threshold: Some(0.70),
            ..LlmConfig::default()
        };
        // A name with no table entry, so "unset stays unset" is visible.
        let t = resolve_thresholds("embed", native("embed"), &cfg, |k| {
            (k == "MECHA_GRAPH_EMBED_FLAG_THRESHOLD").then(|| "0.72".to_string())
        });
        assert_eq!(t.dup, Some(0.91), "from the config file");
        assert_eq!(t.flag, Some(0.72), "the env var beats the file");
        assert_eq!(t.restatement, None, "unset stays unset");
        assert_eq!(t.global_group, None);
        assert_eq!(t.knn, None);

        // An override on harrier moves only that one number.
        let h = resolve_thresholds(HARRIER, native(HARRIER), &cfg, no_env);
        assert_eq!(h.dup, Some(0.91));
        assert_eq!(h.restatement, Some(0.90));
    }

    /// A value no cosine can be is refused, and falls through to the next
    /// source instead of becoming a threshold.
    #[test]
    fn an_impossible_value_is_ignored() {
        let cfg = LlmConfig {
            embed_dup_threshold: Some(1.5),
            embed_knn_threshold: Some(0.2),
            ..LlmConfig::default()
        };
        let t = resolve_thresholds(HARRIER, native(HARRIER), &cfg, |k| {
            (k == "MECHA_GRAPH_EMBED_KNN_THRESHOLD").then(|| "high".to_string())
        });
        assert_eq!(t.dup, Some(0.97), "1.5 refused, table value kept");
        assert_eq!(t.knn, Some(0.2), "unparsable env refused, config used");
    }

    #[test]
    fn the_unset_message_names_the_model_and_both_ways_to_set_it() {
        let m = unset_message(
            EMBEDDINGGEMMA_2,
            768,
            8_000,
            Threshold::Restatement,
            "the fold lane",
        );
        assert!(m.contains("embeddinggemma-2"));
        assert!(m.contains("embed_restatement_threshold"));
        assert!(m.contains("MECHA_GRAPH_EMBED_RESTATEMENT_THRESHOLD"));
        assert!(m.contains("the fold lane"));
        assert!(
            !m.contains("dims"),
            "at its native width the width is not the cause"
        );
        // A known model at another width is told the width is why.
        let m = unset_message(HARRIER, 512, 24_000, Threshold::Dup, "semantic dedup");
        assert!(
            m.contains("at 512 dims") && m.contains("embed_dims = 1024"),
            "{m}"
        );
    }

    /// Every threshold has its own config key and env var, and the config
    /// key really is a field `[llm]` parses.
    #[test]
    fn every_threshold_key_parses_from_the_llm_table() {
        let mut toml_text = String::from("[llm]\n");
        for (i, t) in Threshold::ALL.iter().enumerate() {
            toml_text.push_str(&format!("{} = 0.{}\n", t.config_key(), i + 1));
        }
        let cfg: crate::integrations::Config = toml::from_str(&toml_text).unwrap();
        for (i, t) in Threshold::ALL.iter().enumerate() {
            let want = format!("0.{}", i + 1).parse::<f64>().unwrap();
            assert_eq!(t.config_value(&cfg.llm), Some(want), "{}", t.config_key());
        }
    }
    /// The sweep must start at or below every line it calibrates, or
    /// `calibrate-groups` shows an empty curve that reads as "no
    /// near-repeats" (review of #32).
    #[test]
    fn every_sweep_starts_at_or_below_its_model_s_lines() {
        for m in KNOWN_MODELS {
            let from = f64::from(m.sweep_from_pct) / 100.0;
            for line in [
                m.thresholds.flag,
                m.thresholds.restatement,
                m.thresholds.global_group,
                m.thresholds.dup,
            ]
            .into_iter()
            .flatten()
            {
                assert!(from <= line, "{}: sweep from {from} above {line}", m.name);
            }
        }
    }
}
