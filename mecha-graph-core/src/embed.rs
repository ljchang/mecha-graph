//! Embedding client: an OpenAI-compatible `/v1/embeddings` server (llama-server).
//!
//! Replaced the ollama client on 2026-08-20, alongside the chat path — see
//! [`crate::llm`] for why the box stopped running two inference engines.
//!
//! Three things here are load-bearing and were not obvious:
//!
//! **The dimension is configuration, not a constant.** It used to be a
//! `const EMBED_DIMS: usize = 768` beside a `FLOAT[768]` baked into the `vec0`
//! DDL — two copies of one fact, and the constant was read by nothing, so only
//! the DDL was real. [`ensure_vec_dims`] makes the table the single source of
//! truth: it reads the declared width back out of `sqlite_master` and rebuilds
//! the vector tables when it disagrees with the configured model.
//!
//! **Changing the embedder invalidates every stored vector, silently.** There
//! is no version marker inside a vector and no way to tell a nomic 768 from a
//! Qwen3-truncated 768 by looking at one. So the (model, instruction, dims)
//! triple is recorded in `embed_meta` at write time and checked by
//! [`stored_identity_problem`] — another identity, or vectors with none
//! recorded — so `mecha-graph embed` refuses to add to them ([`why_not_add_to`]),
//! precheck skips its semantic tiers, and search drops
//! its vector arm ([`stored_vectors_note`]): a mismatch is an error, not a
//! slow drift in what a cosine means. The
//! "instruction" is the prompt style's wording ([`PromptStyle::index_identity`]).
//!
//! **Cosine scales are not comparable across models, and thresholds encode
//! one.** Measured on identical text — the same claim in different words,
//! versus unrelated text:
//!
//!   nomic-embed-text-v1.5   same 0.8650   unrelated 0.5579   gap 0.3071
//!   Qwen3-Embedding-0.6B    same 0.6926   unrelated 0.2786   gap 0.4140
//!
//! `precheck::SEMANTIC_DUP_THRESHOLD` was 0.93 — a number that only meant
//! "duplicate" on nomic's compressed scale, where even unrelated text sits at
//! 0.56. Carried onto a model whose genuine paraphrases score 0.69, it would
//! silently stop matching anything. Recalibration is part of a model change,
//! not an optimisation to do afterwards — so the thresholds, and the prompt
//! wording, now follow the configured model through
//! [`crate::embed_model`], and a model with no measured threshold has the
//! stage that needs it skipped rather than run on another model's number.

use crate::error::{Error, Result};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::time::Duration;

/// Where the embedding server listens. Deliberately NOT :8080 — that is the
/// chat model, and llama-server serves one model per process.
pub const DEFAULT_EMBED_URL: &str = "http://127.0.0.1:8081";

/// How long [`Embedder::available`] waits for `/health`: a cold start of the
/// on-demand server (model load, then its health gate) fits well inside it,
/// and a server that is genuinely down still answers "no" in bounded time.
pub const AVAILABLE_TIMEOUT: Duration = Duration::from_secs(20);

/// What [`Embedder::health_within`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbedHealth {
    /// `/health` answered 2xx.
    Ready,
    /// Nothing that could become an embedding server: start one.
    Absent(String),
    /// Something is there and did not come good in time: do not start a
    /// second one over it — look at the one that is there.
    Failing(String),
    /// The configured URL cannot be used at all: fix the setting
    /// (`MECHA_GRAPH_EMBED_URL`, `[llm] embed_url`).
    Misconfigured(String),
}

/// Fallback when nothing is configured. 768 is what the store already holds
/// (nomic-embed-text-v1.5), so an unconfigured install keeps working.
pub const DEFAULT_EMBED_DIMS: usize = 768;

/// What an embedding is *for*. The old signature was `is_query: bool`, which is
/// this enum with two variants and no room for the third.
///
/// `Dedup` exists because `precheck` compares statement against statement —
/// symmetric semantic similarity — while embedding both sides as retrieval
/// *documents*. A `search_document:` representation is trained to make a
/// passage findable by a query, not to place two phrasings of one claim close
/// together, which is plausibly why the duplicate threshold has to sit as high
/// as it does. Instruction-aware models can express the difference; nomic's two
/// fixed prefixes could not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedTask {
    /// Corpus text. Instruction-free for the Qwen and Harrier families, which
    /// put the instruction on the query side only.
    Document,
    /// A search query.
    Retrieval,
    /// "Is this the same claim?" — precheck's question.
    Dedup,
}

impl EmbedTask {
    /// Qwen3-Embedding format: `Instruct: {task}\nQuery: {text}`. A different
    /// model family words these differently, and a wrong instruction is a
    /// silent quality loss rather than an error — which is why the instruction
    /// is part of the index identity recorded in `embed_meta`.
    fn default_instruction(self) -> Option<&'static str> {
        match self {
            EmbedTask::Document => None,
            EmbedTask::Retrieval => Some(
                "Given a search query, retrieve relevant facts and episodes \
                 from a personal knowledge graph",
            ),
            EmbedTask::Dedup => {
                Some("Retrieve statements that assert the same fact as the given statement")
            }
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            EmbedTask::Document => "document",
            EmbedTask::Retrieval => "retrieval",
            EmbedTask::Dedup => "dedup",
        }
    }
}

/// How one model family wants its input worded. Chosen from the configured
/// model name by [`crate::embed_model::style_for`]; a wrong style returns a
/// vector of the right width and quietly worse retrieval, which is why the
/// style is part of every identity a stored vector is checked against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptStyle {
    /// Qwen3-Embedding and harrier: documents bare, the query side
    /// `Instruct: {instruction}\nQuery: {text}`. The style every store was
    /// built with before models had styles, and the one an unknown model
    /// name keeps.
    Qwen3,
    /// EmbeddingGemma: documents `title: none | text: {text}`, queries
    /// `task: {task} | query: {text}`, from the model card's prompt table.
    EmbeddingGemma,
    /// WeMM-Embedding-Omni served by stock llama-server (`--pooling last`):
    /// a chat-template turn ending in `<embedding>`, whose last-token state
    /// is the vector. The instruction leads the query turn.
    Wemm,
}

impl PromptStyle {
    pub fn tag(self) -> &'static str {
        match self {
            PromptStyle::Qwen3 => "qwen3",
            PromptStyle::EmbeddingGemma => "embeddinggemma",
            PromptStyle::Wemm => "wemm",
        }
    }

    /// EmbeddingGemma's `task:` name for a query-side task.
    ///
    /// **`Dedup` is `sentence similarity`, not `fact checking`.** Dedup
    /// vectors are only ever compared with other Dedup vectors — statement
    /// against statement, both sides embedded the same way
    /// (`similar::calibrate_global_threshold` embeds every decided statement
    /// with one task and takes pairwise cosines; precheck itself compares
    /// Document with Document). For harrier that symmetry comes from putting
    /// the same instruction on both sides. EmbeddingGemma's card offers
    /// exactly one symmetric prompt for "do these two texts say the same
    /// thing" — `sentence similarity`, used for both sentences of an STS
    /// pair. `fact checking` is asymmetric (a claim as the query against
    /// evidence as the document), and putting it on both sides would ask a
    /// question the model was never trained to answer.
    fn gemma_task(task: EmbedTask) -> &'static str {
        match task {
            EmbedTask::Document => "",
            EmbedTask::Retrieval => "search result",
            EmbedTask::Dedup => "sentence similarity",
        }
    }

    /// The exact string the server is sent for `text` under `task`.
    pub fn format(self, task: EmbedTask, text: &str) -> String {
        match self {
            PromptStyle::Qwen3 => match task.default_instruction() {
                Some(i) => format!("Instruct: {i}\nQuery: {text}"),
                None => text.to_string(),
            },
            PromptStyle::EmbeddingGemma => match task {
                EmbedTask::Document => format!("title: none | text: {text}"),
                _ => format!("task: {} | query: {text}", Self::gemma_task(task)),
            },
            PromptStyle::Wemm => match task.default_instruction() {
                Some(i) => format!("<|im_start|>user\n{i}.\n{text}<|im_end|><embedding>"),
                None => format!("<|im_start|>user\n{text}<|im_end|><embedding>"),
            },
        }
    }

    /// What this style does to the text for `task`, as a string that
    /// changes whenever the wording does: the cache key's and `embed_meta`'s
    /// half of "what the server actually saw".
    ///
    /// **Qwen3 keeps the strings it had before styles existed** — the bare
    /// instruction, empty for a document — so a harrier store's cached
    /// vectors and its recorded identity still match and nothing is
    /// re-embedded or refused because this table was added. Every other
    /// style records its template, with the text left as `{text}`, escaped
    /// to one line: it is a key, and it is quoted into line-oriented output
    /// the nightlies grep and the TUI's one status line (WeMM's template
    /// holds a newline; found on review).
    pub fn task_identity(self, task: EmbedTask) -> String {
        match self {
            PromptStyle::Qwen3 => task.default_instruction().unwrap_or("").to_string(),
            _ => format!(
                "{}:{}",
                self.tag(),
                self.format(task, "{text}").escape_debug()
            ),
        }
    }

    /// The identity recorded in `embed_meta`'s `instruction` column for the
    /// searchable vector tables, which hold Document vectors only. For Qwen3
    /// it is the bare task tag `document`, exactly what `mecha-graph embed`
    /// has always written; another style's differs, so vectors written in
    /// one style are caught by [`index_identity_mismatch`] instead of being
    /// compared with vectors of another.
    pub fn index_identity(self) -> String {
        match self {
            PromptStyle::Qwen3 => EmbedTask::Document.tag().to_string(),
            _ => format!(
                "{}|{}",
                EmbedTask::Document.tag(),
                self.task_identity(EmbedTask::Document)
            ),
        }
    }
}

pub struct Embedder {
    pub base_url: String,
    pub model: String,
    pub dims: usize,
    /// Characters kept per input: the configured cap, else the model's own
    /// (`KnownModel::max_chars`, the cap its lines were measured at), else
    /// 24,000. Part of what a vector is, so the stored identity names it
    /// ([`Embedder::index_identity`]).
    pub max_chars: usize,
    /// The cosine thresholds for `model`, resolved once at construction
    /// (env var, then `[llm]` key, then the model table). `None` means the
    /// stage that reads it must be skipped — see [`crate::embed_model`].
    pub thresholds: crate::embed_model::CosineThresholds,
    timeout: Duration,
}

impl Default for Embedder {
    fn default() -> Self {
        let cfg = crate::integrations::load_config()
            .map(|c| c.llm)
            .unwrap_or_default();
        let model = crate::embed_model::configured_model(&cfg);
        let dims = std::env::var("MECHA_GRAPH_EMBED_DIMS")
            .ok()
            .and_then(|s| s.parse().ok())
            .or(cfg.embed_dims)
            .unwrap_or(DEFAULT_EMBED_DIMS);
        let thresholds =
            crate::embed_model::resolve_thresholds(&model, dims, &cfg, |k| std::env::var(k).ok());
        let max_chars =
            crate::embed_model::resolve_max_chars(&model, &cfg, |k| std::env::var(k).ok());
        Embedder {
            base_url: std::env::var("MECHA_GRAPH_EMBED_URL")
                .ok()
                .or(cfg.embed_url)
                .unwrap_or_else(|| DEFAULT_EMBED_URL.to_string()),
            model,
            thresholds,
            dims,
            max_chars,
            timeout: Duration::from_secs(300),
        }
    }
}

impl Embedder {
    /// The prompt style for the configured model (an unknown name keeps
    /// the Qwen3 wording and warns once).
    pub fn style(&self) -> PromptStyle {
        crate::embed_model::style_for(&self.model)
    }

    /// What `embed_meta` records for vectors this embedder writes to the
    /// searchable tables — see [`PromptStyle::index_identity`].
    ///
    /// The passage cap is always part of it. Another cap is other text for
    /// every long episode, so a cap change is refused like a model change
    /// rather than mixed into the store. A store recorded before caps were
    /// names none, and its cap is unknown, not assumed: it is refused until
    /// `embed --rebuild` records one (the owner's ruling on review of #32 —
    /// one rebuild on upgrade, rather than read a missing cap as the default
    /// and miss a store once embedded at another).
    pub fn index_identity(&self) -> String {
        format!("{}|cap={}", self.style().index_identity(), self.max_chars)
    }

    /// Embed a batch. Returns one vector per input, in order.
    ///
    /// A batch is one HTTP request and llama-server bills the whole request
    /// against `-c`, so a batch of ordinarily-sized inputs can overflow a
    /// context that every individual input fits in comfortably. That is a
    /// property of the batching, not of the data, and it killed a full
    /// re-embed at 348 s in on a single 9,292-token request. Splitting and
    /// retrying converges on the one input that genuinely does not fit.
    ///
    /// **That one input is then shortened, not fatal.** A bidirectional
    /// model (EmbeddingGemma) must see each input whole in one physical
    /// batch, and llama-server refuses a longer one with HTTP 500 `input (N
    /// tokens) is too large to process. increase the physical batch size`;
    /// a causal one refuses a passage past its context the same way, by
    /// size. Either way the cure is the same — a shorter passage — so a
    /// single refused input is cut and retried a bounded number of times
    /// ([`MAX_CUTS`]), and the cut is logged. A vector of a passage's first
    /// part is a worse vector of that passage; aborting a corpus-wide embed
    /// over it left a half-written index that still answered queries.
    pub fn embed(&self, texts: &[String], task: EmbedTask) -> Result<Vec<Vec<f32>>> {
        self.embed_noting_cuts(texts, task).map(|(v, _)| v)
    }

    /// [`Embedder::embed`], also saying which inputs (by position in
    /// `texts`) were cut to fit. For the writers that store vectors: a cut
    /// passage's vector is stored as the passage's, and the row is then no
    /// longer pending — so the cut must leave a record the caller can
    /// report, or raising the server's batch size later never repairs it.
    pub fn embed_noting_cuts(
        &self,
        texts: &[String],
        task: EmbedTask,
    ) -> Result<(Vec<Vec<f32>>, Vec<Cut>)> {
        let mut cut = vec![];
        let v = self.embed_at(texts, task, 0, texts.len(), &mut cut)?;
        // A server cut's `of` is the whole passage, not the capped prefix it
        // was cut from; and a passage past the cap is clipped before the
        // server sees it, which is a cut too — recorded, so a vector of a
        // passage's first third is never indistinguishable from a whole one
        // (review of #32).
        for c in cut.iter_mut() {
            c.of = texts[c.index].chars().count();
        }
        for (index, t) in texts.iter().enumerate() {
            let of = t.chars().count();
            if of > self.max_chars && !cut.iter().any(|c| c.index == index) {
                cut.push(Cut {
                    index,
                    kept: self.max_chars,
                    of,
                    by_cap: true,
                });
            }
        }
        cut.sort_by_key(|c| c.index);
        Ok((v, cut))
    }

    /// `embed`, knowing where `texts` sits in the caller's batch so a cut
    /// can say which input it was.
    fn embed_at(
        &self,
        texts: &[String],
        task: EmbedTask,
        offset: usize,
        total: usize,
        cut: &mut Vec<Cut>,
    ) -> Result<Vec<Vec<f32>>> {
        match self.embed_once(texts, task) {
            Ok(v) => Ok(v),
            Err(e) if texts.len() > 1 && is_too_long(&e) => {
                let mid = texts.len() / 2;
                let mut out = self.embed_at(&texts[..mid], task, offset, total, cut)?;
                out.extend(self.embed_at(&texts[mid..], task, offset + mid, total, cut)?);
                Ok(out)
            }
            Err(e) if texts.len() == 1 && is_too_long(&e) => {
                let (v, kept, of) = self.embed_shortened(&texts[0], task, offset, total, e)?;
                cut.push(Cut {
                    index: offset,
                    kept,
                    of,
                    by_cap: false,
                });
                Ok(v)
            }
            Err(e) => Err(e),
        }
    }

    /// Cut one refused input until the server takes it, at most
    /// [`MAX_CUTS`] times. Each cut keeps a leading share of the characters
    /// sized from the server's own numbers when the refusal carries them
    /// (`N tokens` against a batch or context of `M`), else half.
    fn embed_shortened(
        &self,
        text: &str,
        task: EmbedTask,
        index: usize,
        total: usize,
        first: Error,
    ) -> Result<(Vec<Vec<f32>>, usize, usize)> {
        let chars: Vec<char> = text.chars().take(self.max_chars).collect();
        // The whole passage, as `embed_noting_cuts` records it: one number
        // for one cut in the log and the store (review of #32).
        let original = text.chars().count();
        // Cut from what was sent: the capped prefix, never past it.
        let mut keep = chars.len();
        let mut last = first;
        for cut in 1..=MAX_CUTS {
            let next = next_keep(keep, &last);
            if next == 0 {
                break;
            }
            keep = next;
            let shortened: String = chars[..keep].iter().collect();
            match self.embed_once(std::slice::from_ref(&shortened), task) {
                Ok(v) => {
                    // Position and sizes only, never the passage: this lands
                    // in the nightly log, and the writer reports the row id.
                    read_warning!(
                        "embed: input {} of {total} refused as too long; kept its first {keep} \
                         of {original} chars ({:.0}%) after {cut} cut(s)",
                        index + 1,
                        keep as f64 * 100.0 / original.max(1) as f64,
                    );
                    return Ok((v, keep, original));
                }
                Err(e) if is_too_long(&e) => last = e,
                Err(e) => return Err(e),
            }
        }
        Err(Error::Embed(format!(
            "input {} of {total} still refused as too long after cutting {original} chars to \
             {keep} ({MAX_CUTS} cuts at most): {last}",
            index + 1
        )))
    }

    fn embed_once(&self, texts: &[String], task: EmbedTask) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(vec![]);
        }
        let style = self.style();
        let inputs: Vec<String> = texts
            .iter()
            .map(|t| {
                let t: String = t.chars().take(self.max_chars).collect();
                style.format(task, &t)
            })
            .collect();

        let resp = ureq::post(&format!("{}/v1/embeddings", self.base_url))
            .timeout(self.timeout)
            .send_json(serde_json::json!({ "model": self.model, "input": inputs }))
            .map_err(|e| match e {
                ureq::Error::Status(code, r) => {
                    let detail = r.into_string().unwrap_or_default();
                    Error::Embed(format!(
                        "embedding server {code}: {}",
                        detail.chars().take(300).collect::<String>()
                    ))
                }
                other => Error::Embed(format!(
                    "embedding server at {} unreachable: {other}. Start one with \
                     `llama-server -m <gguf> --port 8081 --embeddings --pooling last`.",
                    self.base_url
                )),
            })?;

        let body: serde_json::Value = resp
            .into_json()
            .map_err(|e| Error::Embed(format!("bad embedding response: {e}")))?;
        let data = body["data"]
            .as_array()
            .ok_or_else(|| Error::Embed("no data[] in embedding response".into()))?;
        if data.len() != inputs.len() {
            // Position is the only thing tying a vector to its row.
            return Err(Error::Embed(format!(
                "asked for {} embeddings, got {}",
                inputs.len(),
                data.len()
            )));
        }

        let mut out = Vec::with_capacity(data.len());
        for item in data {
            let v: Vec<f32> = item["embedding"]
                .as_array()
                .ok_or_else(|| Error::Embed("embedding not an array".into()))?
                .iter()
                .filter_map(|x| x.as_f64().map(|f| f as f32))
                .collect();
            if v.len() != self.dims {
                // Would otherwise fail later inside sqlite-vec with a message
                // about the table, pointing at the wrong thing entirely.
                return Err(Error::Embed(format!(
                    "model returned {}-dim vectors but embed_dims is {} — the \
                     configured model and the vector tables disagree",
                    v.len(),
                    self.dims
                )));
            }
            out.push(v);
        }
        Ok(out)
    }

    pub fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        self.embed(&[text.to_string()], EmbedTask::Retrieval)?
            .into_iter()
            .next()
            .ok_or_else(|| Error::Embed("empty embedding batch".into()))
    }

    /// Whether the embedding server answers `/health` within
    /// [`AVAILABLE_TIMEOUT`]. [`Embedder::health_within`] says why not.
    pub fn available(&self) -> bool {
        matches!(self.health_within(AVAILABLE_TIMEOUT), EmbedHealth::Ready)
    }

    /// What `/health` says within `budget`, keeping "nothing here" apart from
    /// "there and failing" — `llm.rs`'s `health()` split, kept rather than
    /// collapsed to a bool so a caller can say which (found on review).
    ///
    /// **Patient enough for a cold start.** Since 2026-09-29 the server behind
    /// :8081 runs on demand: a systemd socket holds the port, and the first
    /// connection starts the model and waits for it (~4 s measured, more under
    /// load). This probe's own request is what wakes it, so a probe that gave
    /// up at 1.5 s — as this one did — reported a sleeping server as absent,
    /// and every caller that gates on it quietly degraded to keyword-only.
    ///
    /// **Only "nothing here" is a fast answer.** A refused connection or a 404
    /// (ollama answers `/health` so — not llama-server) is
    /// [`EmbedHealth::Absent`] at once; a malformed URL or an unknown scheme
    /// is [`EmbedHealth::Misconfigured`] at once — it can never become a
    /// loaded model, and the fix is the setting, not a server. A request the client itself refuses to send (a bad proxy, an
    /// https-only policy) is [`EmbedHealth::Failing`] at once. Everything else — a 503
    /// while it loads, a reset or timeout from the socket's front end, a 5xx,
    /// a bad status line — is something there, polled to the deadline and
    /// reported as [`EmbedHealth::Failing`] if it never comes good. A 4xx
    /// other than 404 is `Failing` at once: waiting will not fix it.
    pub fn health_within(&self, budget: Duration) -> EmbedHealth {
        let deadline = std::time::Instant::now() + budget;
        let mut last = String::from("no answer");
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return EmbedHealth::Failing(last);
            }
            match ureq::get(&format!("{}/health", self.base_url))
                .timeout(left)
                .call()
            {
                Ok(_) => return EmbedHealth::Ready,
                Err(ureq::Error::Status(404, _)) => {
                    return EmbedHealth::Absent("answers /health 404 — not llama-server".into())
                }
                // Any other 4xx (a proxy's 401, a 400) will not come good by
                // waiting: there, and failing, said at once — `llm.rs`'s
                // `Unknown` on the first non-404 status (found on review).
                Err(ureq::Error::Status(code, _)) if (400..500).contains(&code) => {
                    return EmbedHealth::Failing(format!("/health answered HTTP {code}"))
                }
                Err(ureq::Error::Transport(t)) if t.kind() == ureq::ErrorKind::ConnectionFailed => {
                    return EmbedHealth::Absent(t.to_string())
                }
                // Not a server's answer at all but the URL itself — a missing
                // scheme (`localhost:8081`), a typo. Neither "start one" nor
                // "look at the one there" is the right advice; the setting is
                // (found on review).
                Err(ureq::Error::Transport(t))
                    if matches!(
                        t.kind(),
                        ureq::ErrorKind::InvalidUrl | ureq::ErrorKind::UnknownScheme
                    ) =>
                {
                    return EmbedHealth::Misconfigured(t.to_string())
                }
                // The request never left the client and never will: a bad
                // proxy setting, or an https-only policy against an http URL.
                // Said at once, not polled for the whole budget. (DNS is not
                // here: a resolver blip is transient, and `llm.rs` keeps only
                // a refused connection as absence — found on review.)
                Err(ureq::Error::Transport(t))
                    if matches!(
                        t.kind(),
                        ureq::ErrorKind::InvalidProxyUrl
                            | ureq::ErrorKind::ProxyUnauthorized
                            | ureq::ErrorKind::InsecureRequestHttpsOnly
                    ) =>
                {
                    return EmbedHealth::Failing(t.to_string())
                }
                Err(e) => {
                    last = e.to_string();
                    // Recomputed after the request, so a short budget (the
                    // TUI's 2 s) is not overshot by a stale `left`.
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    std::thread::sleep(Duration::from_millis(250).min(left));
                }
            }
        }
    }
}

/// How many times one refused input is cut before the refusal stands.
/// Halving six times keeps 1/64 of a passage — past that the server is
/// refusing something other than the length.
pub const MAX_CUTS: usize = 6;

/// Recognised by message text, because llama-server gives the condition a
/// `type` in the body but the transport only surfaces the status. Same
/// approach, and the same reason, as mecha's `is_context_overflow`.
fn is_context_overflow(e: &Error) -> bool {
    let s = e.to_string();
    s.contains("exceed_context_size") || s.contains("exceeds the available context size")
}

/// llama-server's refusal of one input longer than the physical batch — a
/// bidirectional model (EmbeddingGemma) needs every input whole in one
/// ubatch: HTTP 500 `input (N tokens) is too large to process. increase the
/// physical batch size (current batch size: M)`.
fn is_batch_overflow(e: &Error) -> bool {
    let s = e.to_string();
    s.contains("too large to process") || s.contains("increase the physical batch size")
}

/// Refused by size, either way: a batch splits, a single input is cut.
fn is_too_long(e: &Error) -> bool {
    is_context_overflow(e) || is_batch_overflow(e)
}

/// The (tokens asked, tokens allowed) a size refusal states, if it states
/// both: `input (N tokens) … (current batch size: M)`, or `request (N
/// tokens) exceeds the available context size (M tokens)`.
fn refusal_numbers(e: &Error) -> Option<(usize, usize)> {
    let s = e.to_string();
    let number_before = |s: &str, marker: &str| -> Option<usize> {
        let end = s.find(marker)?;
        let head = s[..end].trim_end();
        // The digits are ASCII, so trimming them off the end leaves a
        // char boundary — never `rfind(..) + 1`, which can land inside a
        // multi-byte char of a server's message.
        let digits_from = head.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        head[digits_from..].parse().ok()
    };
    let number_after = |s: &str, marker: &str| -> Option<usize> {
        let tail = s[s.find(marker)? + marker.len()..].trim_start();
        let end = tail
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(tail.len());
        tail[..end].parse().ok()
    };
    let asked = number_before(&s, " tokens)")?;
    let allowed = number_after(&s, "current batch size:")
        .or_else(|| number_after(&s, "available context size ("))?;
    (asked > 0 && allowed > 0).then_some((asked, allowed))
}

/// How many characters the next try keeps, from `keep`: in proportion to
/// what the server said it allows, with a tenth's margin for the prompt
/// wrapper and the tokenizer's unevenness, else half. Always strictly
/// fewer than `keep`, so the loop shrinks even when the numbers lie.
fn next_keep(keep: usize, refusal: &Error) -> usize {
    let half = keep / 2;
    match refusal_numbers(refusal) {
        Some((asked, allowed)) if allowed < asked => {
            let scaled = (keep as f64 * allowed as f64 / asked as f64 * 0.9) as usize;
            if scaled < keep {
                scaled
            } else {
                half
            }
        }
        _ => half,
    }
}

/// The declared width of the vector tables, read back out of the schema. The
/// table is the source of truth: a constant beside it can be, and was, wrong.
pub fn declared_vec_dims(conn: &Connection) -> Result<Option<usize>> {
    declared_vec_dims_in(conn, "main")
}

/// The same, for an ATTACHed database.
///
/// Needed because `db::export_plaintext` builds its destination with
/// `run_migrations`, which creates the vector tables at the default width, and
/// then copies rows out of a source that may have been rebuilt to a different
/// one by a model change. The failure is a sqlite-vec "Dimension mismatch …
/// expected 768, received 1024" that names the column and not the cause.
pub fn declared_vec_dims_in(conn: &Connection, schema: &str) -> Result<Option<usize>> {
    use rusqlite::OptionalExtension;
    let sql: Option<String> = conn
        .query_row(
            &format!("SELECT sql FROM {schema}.sqlite_master WHERE name = 'vec_episode'"),
            [],
            |r| r.get(0),
        )
        .optional()?;
    let Some(sql) = sql else { return Ok(None) };
    let Some(start) = sql.find("FLOAT[") else {
        return Ok(None);
    };
    let rest = &sql[start + 6..];
    let end = rest.find(']').unwrap_or(0);
    Ok(rest[..end].parse::<usize>().ok())
}

/// Make the vector tables match `dims`, rebuilding them if they do not.
///
/// Destructive by necessity and by design: vectors of a different width, or
/// from a different model, are not convertible, and keeping them would leave a
/// table holding two incompatible geometries with nothing to tell them apart.
/// The caller re-embeds afterwards. Returns true when a rebuild happened.
pub fn ensure_vec_dims(conn: &Connection, dims: usize) -> Result<bool> {
    match declared_vec_dims(conn)? {
        Some(d) if d == dims => Ok(false),
        _ => {
            rebuild_vec_tables(conn, dims)?;
            Ok(true)
        }
    }
}

/// Drop and recreate the three searchable vector tables, empty, at `dims`.
/// What [`ensure_vec_dims`] does on a width change, and what
/// `mecha-graph embed --rebuild` does when the width matches but the model
/// or its prompt wording does not. Also clears the open cut records
/// ([`EMBED_CUT_EVENT`]) in `event_log`, since the vectors they described
/// are gone — reachable from `copy_all_tables` via `ensure_vec_dims`, where
/// it runs on a fresh destination before the copy, so nothing copied is
/// lost; keep that ordering.
pub fn rebuild_vec_tables(conn: &Connection, dims: usize) -> Result<()> {
    conn.execute_batch(&format!(
        "DROP TABLE IF EXISTS vec_episode;
         DROP TABLE IF EXISTS vec_fact;
         DROP TABLE IF EXISTS vec_rejected;
         CREATE VIRTUAL TABLE vec_episode USING vec0(episode_id INTEGER PRIMARY KEY, embedding FLOAT[{dims}]);
         CREATE VIRTUAL TABLE vec_fact    USING vec0(fact_id    INTEGER PRIMARY KEY, embedding FLOAT[{dims}]);
         CREATE VIRTUAL TABLE vec_rejected USING vec0(candidate_id INTEGER PRIMARY KEY, embedding FLOAT[{dims}]);
         DELETE FROM event_log WHERE kind = '{EMBED_CUT_EVENT}';"
    ))?;
    Ok(())
}

/// Whether any searchable vector table holds a row — an index with nothing
/// in it cannot disagree with anything.
pub fn has_stored_vectors(conn: &Connection) -> Result<bool> {
    for table in ["vec_episode", "vec_fact", "vec_rejected"] {
        let exists: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE name = ?1",
            params![table],
            |r| r.get(0),
        )?;
        if exists {
            let any: bool =
                conn.query_row(&format!("SELECT EXISTS (SELECT 1 FROM {table})"), [], |r| {
                    r.get(0)
                })?;
            if any {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Make `vec_rejected` exist at the store's current vector width.
///
/// V022 creates it at the compiled-in default, but a store whose vectors
/// were rebuilt to another width BEFORE V022 existed gets the migration's
/// default-width table beside non-default siblings — and sqlite-vec's
/// dimension-mismatch error names the column, not the cause. The index is
/// a derivable cache, so on mismatch it is dropped and rebuilt empty; the
/// next `mecha-graph embed` refills it.
pub fn ensure_vec_rejected(conn: &Connection) -> Result<()> {
    use rusqlite::OptionalExtension;
    let Some(dims) = declared_vec_dims(conn)? else {
        return Ok(());
    };
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'vec_rejected'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let current = sql
        .as_deref()
        .and_then(|s| s.find("FLOAT[").map(|i| (s, i)))
        .and_then(|(s, i)| s[i + 6..].split(']').next()?.parse::<usize>().ok());
    if current == Some(dims) {
        return Ok(());
    }
    conn.execute_batch(&format!(
        "DROP TABLE IF EXISTS vec_rejected;
         CREATE VIRTUAL TABLE vec_rejected USING vec0(candidate_id INTEGER PRIMARY KEY, embedding FLOAT[{dims}]);"
    ))?;
    Ok(())
}

/// Embed HUMAN-rejected candidate statements lacking vectors — the
/// incremental build of the semantic rejection memory (review-on-use §5).
/// Machine rejects stay out: precheck's own duplicate-rejections must not
/// enter the memory that judges the next sweep's input.
pub fn embed_pending_rejects(
    conn: &Connection,
    embedder: &Embedder,
    limit: usize,
    batch_size: usize,
) -> Result<Embedded> {
    ensure_vec_rejected(conn)?;
    let mut stmt = conn.prepare(&format!(
        "SELECT c.id, json_extract(c.payload, '$.statement') AS stmt
         FROM fact_candidate c
         WHERE c.status = 'rejected'
           AND {}
           AND COALESCE(json_extract(c.payload, '$.statement'), '') <> ''
           AND c.id NOT IN (SELECT candidate_id FROM vec_rejected)
         ORDER BY c.id LIMIT ?1",
        crate::ladder::HUMAN_VERDICT_SQL
    ))?;
    let rows: Vec<(i64, String)> = stmt
        .query_map(params![limit as i64], |r| Ok((r.get(0)?, r.get("stmt")?)))?
        .collect::<std::result::Result<_, _>>()?;

    let mut out = Embedded::default();
    for chunk in rows.chunks(batch_size.max(1)) {
        let texts: Vec<String> = chunk.iter().map(|(_, s)| s.clone()).collect();
        let (vecs, cut) = embedder.embed_noting_cuts(&texts, EmbedTask::Document)?;
        for (i, ((id, _), vec)) in chunk.iter().zip(vecs.iter()).enumerate() {
            let c = cut.iter().find(|c| c.index == i);
            store_vector(
                conn,
                "vec_rejected",
                "candidate_id",
                *id,
                vec,
                c,
                &embedder.model,
            )?;
            // Server cuts only: a cap clip is recorded, reported apart.
            if c.is_some_and(|c| !c.by_cap) {
                out.cut.push(*id);
            }
            out.n += 1;
        }
    }
    Ok(out)
}

/// What a cached candidate vector is keyed on: everything that decides what
/// the numbers mean. The text, the model that produced it, and the task —
/// via its wording under the model's prompt style rather than its name,
/// because the wording is what the server actually saw, and two tasks that
/// share one are interchangeable. (Qwen3's wording is the bare instruction,
/// the key this cache had before styles, so a harrier cache stays warm.)
///
/// Hashed rather than spread across columns so a miss is one comparison and
/// no reader has to know the list. Adding a dimension to the identity later
/// means adding it here, and every existing row becomes a miss on its own —
/// which is the correct behaviour, and needs no migration to get it.
///
/// The passage cap rides in it, so a cap change misses, and so does every
/// row written before the cap did (review of #32).
fn candidate_key(model: &str, max_chars: usize, task: EmbedTask, text: &str) -> String {
    let mut hasher = Sha256::new();
    // Length-prefixed: a statement is arbitrary text and may contain whatever
    // byte a delimiter would use, so fields are framed rather than joined.
    let wording = crate::embed_model::style_for(model).task_identity(task);
    let cap = Some(format!("cap={max_chars}"));
    for part in [
        Some(model),
        Some(wording.as_str()),
        cap.as_deref(),
        Some(text),
    ]
    .into_iter()
    .flatten()
    {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// Embed candidate statements, reusing vectors already stored for them.
///
/// The review queue's grouping calls this instead of [`Embedder::embed`].
/// One slot per input, in input order — the caller cannot tell a hit from a
/// miss, which is the point: the clustering downstream is unchanged and its
/// output is identical either way.
///
/// **A statement the server would take only shortened gets `None`**, not
/// its fragment's vector: the grouping is a bulk-verdict surface, and a
/// statement grouped on its first few hundred words has a verdict cascade
/// onto it that nobody compared it for (found on review). It stands alone.
///
/// A pending statement's text is fixed while it waits, so its vector is too,
/// and the queue turns over slowly — one sweep's new candidates against
/// thousands already sitting there. That is the difference between embedding
/// the whole queue every time somebody looks at it and embedding only what
/// arrived since.
///
/// **Falls through to a plain embed on any storage trouble.** The cache is
/// derivable and this is a read path: a store that cannot be read or written
/// — opened read-only, mid-migration, locked by another writer — must give a
/// slow grouping, never a failed one. The one thing it must not do is answer
/// with vectors it is not sure about, which is what the key is for.
pub fn embed_candidates(
    conn: &Connection,
    embedder: &Embedder,
    ids: &[i64],
    texts: &[String],
    task: EmbedTask,
) -> Result<Vec<Option<Vec<f32>>>> {
    if ids.len() != texts.len() {
        // The caller zipped two lists that disagree. Position is the only
        // thing tying a vector to its candidate, so this cannot be guessed at.
        return Err(Error::Embed(format!(
            "embed_candidates got {} ids for {} texts",
            ids.len(),
            texts.len()
        )));
    }
    if texts.is_empty() {
        return Ok(vec![]);
    }
    let keys: Vec<String> = texts
        .iter()
        .map(|t| candidate_key(&embedder.model, embedder.max_chars, task, t))
        .collect();

    // Hits, by position. A row whose key has moved on is simply absent here,
    // gets re-embedded below, and overwrites itself on the way out.
    let mut cached: Vec<Option<Vec<f32>>> = vec![None; texts.len()];
    if let Ok(mut stmt) = conn.prepare_cached(
        "SELECT embedding FROM candidate_embedding
         WHERE candidate_id = ?1 AND text_hash = ?2 AND dims = ?3",
    ) {
        for (i, id) in ids.iter().enumerate() {
            let row: std::result::Result<Vec<u8>, _> =
                stmt.query_row(params![id, &keys[i], embedder.dims as i64], |r| r.get(0));
            // A stored vector of the wrong width is a corrupt row, not a hit.
            // Dropping it costs one embed and keeps a malformed cache out of
            // the clustering, where a short vector would quietly change every
            // cosine it touched.
            if let Ok(bytes) = row {
                cached[i] = vec_from_bytes(&bytes, embedder.dims);
            }
        }
    }

    let misses: Vec<usize> = (0..texts.len()).filter(|i| cached[*i].is_none()).collect();
    if !misses.is_empty() {
        let batch: Vec<String> = misses.iter().map(|i| texts[*i].clone()).collect();
        // `embed` already bisects a batch that overflows the server's context,
        // so the misses go through it whole rather than being re-chunked here.
        let (fresh, cut) = embedder.embed_noting_cuts(&batch, task)?;
        let mut cut_slots: Vec<usize> = Vec::new();
        for (i, (slot, vec)) in misses.iter().zip(fresh).enumerate() {
            // A vector of a shortened statement serves this call, but is
            // not cached: the key does not change when the server's `-ub`
            // is raised, so a cached cut would be the one every later
            // grouping used, with nothing recording it (found on review).
            if cut.iter().any(|c| c.index == i) {
                cut_slots.push(*slot);
                continue;
            }
            let _ = conn.execute(
                "INSERT OR REPLACE INTO candidate_embedding
                     (candidate_id, text_hash, dims, embedding, written_at)
                 VALUES (?1, ?2, ?3, ?4, datetime('now'))",
                params![
                    ids[*slot],
                    &keys[*slot],
                    embedder.dims as i64,
                    vec_to_bytes(&vec)
                ],
            );
            cached[*slot] = Some(vec);
        }
        // Every other slot is filled: a miss was either embedded or the `?`
        // above returned. A cut one is left `None` — no vector, not a
        // fragment's.
        debug_assert!(cut_slots.iter().all(|s| cached[*s].is_none()));
    }
    Ok(cached)
}

/// Drop cached vectors for candidates that have left the queue.
///
/// A verdict is what makes a row dead: the grouping only ever asks about
/// `proposed` candidates, so anything else is weight that will never be asked
/// for again. Run from the grouping itself rather than from a maintenance
/// verb, because the queue is emptied by people who will not run one, and
/// this is a single delete against work measured in tens of seconds.
///
/// Best-effort by construction: a store that cannot be written still groups.
pub fn prune_candidate_embeddings(conn: &Connection) -> usize {
    conn.execute(
        "DELETE FROM candidate_embedding
         WHERE candidate_id NOT IN (SELECT id FROM fact_candidate WHERE status = 'proposed')",
        [],
    )
    .unwrap_or(0)
}

/// Little-endian `f32`s, the storage format of `candidate_embedding`. Not
/// `vec_to_json`: nothing parses this table's vectors on sqlite's behalf, so
/// it holds them raw at a third of the size. Fixed-endian rather than native
/// because a store is a file people move between machines.
fn vec_to_bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

/// A stored vector, if it is intact and the width the caller expects. A
/// partial write, a truncated blob, or a row left by another embedding model
/// all land here as `None`, which is a miss and re-embeds.
fn vec_from_bytes(bytes: &[u8], dims: usize) -> Option<Vec<f32>> {
    (bytes.len() == dims * 4).then(|| {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect()
    })
}

/// Record what produced the vectors currently in the store.
///
/// Without this, swapping a model leaves a table of numbers that look fine,
/// answer queries, and mean something different than the thresholds reading
/// them assume. Nothing about a vector reveals that from the outside.
pub fn set_embed_meta(
    conn: &Connection,
    model: &str,
    dims: usize,
    instruction: &str,
) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS embed_meta (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            model TEXT NOT NULL, dims INTEGER NOT NULL,
            instruction TEXT NOT NULL, written_at TEXT NOT NULL DEFAULT (datetime('now')))",
    )?;
    conn.execute(
        "INSERT INTO embed_meta (id, model, dims, instruction, written_at)
         VALUES (1, ?1, ?2, ?3, datetime('now'))
         ON CONFLICT(id) DO UPDATE SET model=?1, dims=?2, instruction=?3, written_at=datetime('now')",
        params![model, dims as i64, instruction],
    )?;
    Ok(())
}

pub fn get_embed_meta(conn: &Connection) -> Result<Option<(String, usize, String)>> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row(
            "SELECT model, dims, instruction FROM embed_meta WHERE id = 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? as usize,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .unwrap_or(None))
}

/// The recorded identity of the stored vectors, when it is not what
/// `embedder` would record — another model, width, or prompt wording.
/// `None` when they agree or nothing is recorded (a store never embedded by
/// `mecha-graph embed`).
///
/// Vectors from two identities are two geometries: a cosine between them is
/// a number with no meaning, and nothing about either vector says so. This is
/// the check that turns "the configured model changed" into a refusal rather
/// than a quiet drift in every threshold that reads them.
pub fn index_identity_mismatch(
    conn: &Connection,
    embedder: &Embedder,
) -> Result<Option<(String, usize, String)>> {
    let current = (
        embedder.model.clone(),
        embedder.dims,
        embedder.index_identity(),
    );
    Ok(get_embed_meta(conn)?.filter(|stored| *stored != current))
}

/// What is wrong with the stored vectors for `e`, as the tail of a
/// sentence about them ("were written by …" / "carry no recorded
/// identity …"), or `None` when they are `e`'s own or there are none.
///
/// **Unknown is not clean, for readers or writers.** Vectors with no
/// recorded identity — a snapshot older than `embed_meta`, which
/// `fork_db`/`decrypt` copy with the table empty, or an `embed` interrupted
/// under the old write-at-the-end order — cannot be shown to share `e`'s
/// geometry, so every reader and the writer treat them as another
/// identity's (found on review). A recorded identity that differs is a
/// problem even over empty tables, since the next vector would join it.
pub fn stored_identity_problem(conn: &Connection, e: &Embedder) -> Result<Option<String>> {
    Ok(match get_embed_meta(conn)? {
        Some((m, d, i))
            if (m.as_str(), d, i.as_str())
                != (e.model.as_str(), e.dims, e.index_identity().as_str()) =>
        {
            // The same model, width and wording, and only the cap differs (or
            // the store records none): say so, because "another model" would
            // send the owner looking for a switch that never happened.
            // A cap is read only from the exact suffix this module writes:
            // nothing after the wording is no recorded cap; `|cap=<digits>`
            // is one; anything else is another wording, and takes the
            // generic arm below (review of #32).
            let style = e.style().index_identity();
            let cap_of = |id: &str| -> Option<String> {
                let rest = id.strip_prefix(style.as_str())?;
                if rest.is_empty() {
                    return Some(String::new());
                }
                let n = rest.strip_prefix("|cap=")?;
                (!n.is_empty() && n.chars().all(|c| c.is_ascii_digit())).then(|| n.to_string())
            };
            match (cap_of(&i), cap_of(&e.index_identity())) {
                (Some(was), Some(now)) if (m.as_str(), d) == (e.model.as_str(), e.dims) => {
                    // A store that records no cap cannot say which it was
                    // written at, so setting one back is no cure: it would
                    // match the identity and not the vectors (review of #32).
                    Some(if was.is_empty() {
                        format!(
                            "were written by '{m}' before the passage cap was recorded, so the \
                             cap they were written at is not known, and the cap in force is \
                             {now} (only a rebuild records it)"
                        )
                    } else {
                        format!(
                            "were written by '{m}' at a passage cap of {was} characters, and \
                             the cap in force is {now} (setting [llm] embed_max_chars back to \
                             {was} would match them again)"
                        )
                    })
                }
                _ => Some(format!("were written by '{m}' ({d} dims, '{i}')")),
            }
        }
        Some(_) => None,
        None if has_stored_vectors(conn)? => Some(
            "carry no recorded identity (a snapshot older than `embed_meta`, or an embed \
             interrupted before it was written)"
                .to_string(),
        ),
        None => None,
    })
}

/// Why `embed` must not ADD `e`'s vectors beside the stored ones, if it
/// must not: [`stored_identity_problem`], over tables that hold something
/// (an empty index cannot disagree with anything — `embed` then records
/// `e`'s identity before its first vector).
pub fn why_not_add_to(conn: &Connection, e: &Embedder) -> Result<Option<String>> {
    if !has_stored_vectors(conn)? {
        return Ok(None);
    }
    stored_identity_problem(conn, e)
}

/// Why `e` must not be used against the stored vectors, if it must not —
/// [`stored_identity_problem`] as a reader's sentence. A store whose
/// identity cannot be READ is a note too, never a pass: a check that could
/// not run is not a check that passed.
pub fn stored_vectors_note(conn: &Connection, e: &Embedder) -> Option<String> {
    let said = match stored_identity_problem(conn, e) {
        Ok(None) => return None,
        Ok(Some(said)) => said,
        Err(err) => format!("have an identity that could not be read ({err})"),
    };
    Some(format!(
        "the stored vectors {said}, but the configured embedder is '{}' ({} dims, '{}') — \
         vector search is off until `mecha-graph embed --rebuild` \
         re-embeds them",
        e.model,
        e.dims,
        e.index_identity()
    ))
}

/// `embedder`, when the stored vectors are its own; `None` — with a warning,
/// once per process per distinct reason — when they are another model's or
/// another wording's. For the readers that rank or compare STORED vectors
/// against the configured model's (retrieval's vector arm):
/// a query embedded by one model ranked against another's documents is
/// noise that still returns results, so the arm is dropped and the keyword
/// arm answers alone until `mecha-graph embed --rebuild`. The context pack
/// also says so in-band (`ContextPack::vector_search_off`).
pub fn for_stored_vectors<'a>(
    conn: &Connection,
    embedder: Option<&'a Embedder>,
) -> Option<&'a Embedder> {
    let e = embedder?;
    match stored_vectors_note(conn, e) {
        None => Some(e),
        Some(note) => {
            crate::embed_model::warn_once(&note, || format!("mecha-graph: {note}"));
            None
        }
    }
}

fn vec_to_json(v: &[f32]) -> String {
    // sqlite-vec accepts vectors as JSON text.
    serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string())
}

/// What a pass of `embed_pending_*` stored: how many vectors, and the row
/// ids among them whose passage the server refused whole and took only
/// after a cut ([`Embedder::embed_noting_cuts`]). Each cut is also recorded
/// durably ([`EMBED_CUT_EVENT`]), because the row is no longer pending and
/// a log line ages out; see [`outstanding_cuts`].
#[derive(Debug, Default, PartialEq)]
pub struct Embedded {
    pub n: usize,
    pub cut: Vec<i64>,
}

/// One input stored from a shortened passage: its position in the batch,
/// and how many of its characters the server finally took.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cut {
    pub index: usize,
    pub kept: usize,
    pub of: usize,
    /// Clipped at the passage cap (`max_chars`) rather than refused by the
    /// server. Recorded on the same path, so it lives and dies with its
    /// vector; reported apart, because it is the setting working as set,
    /// not a refusal to repair, and an ALERT that never clears is noise.
    pub by_cap: bool,
}

/// The `event_log` kind recording a stored vector that is of a shortened
/// passage, `ref` = `<vec table>:<row id>`. It lives as long as that vector
/// does: storing a whole vector for the row clears it, and so does a
/// rebuild — so the open records are exactly the vectors still cut, and
/// `embed` re-reports them on every run until they are repaired. Ids and
/// sizes only, never the passage.
///
/// **This makes `embed` the second writer that deletes from `event_log`**,
/// which is otherwise append-only (`redact` is the first, ARCHITECTURE
/// §10). Weighed, not overlooked: these rows are a live list of what still
/// needs repair, not history, and an append-pair (`embed_cut` then
/// `embed_whole`) would keep a repaired cut's past at the price of a
/// latest-row-per-ref reader. If that past is wanted, that is the change.
pub const EMBED_CUT_EVENT: &str = "embed_cut";

/// Store one vector, and keep its cut record true: cleared when the vector
/// is whole, written when it is of a shortened passage.
fn store_vector(
    conn: &Connection,
    table: &str,
    col: &str,
    id: i64,
    vec: &[f32],
    cut: Option<&Cut>,
    model: &str,
) -> Result<()> {
    // One unit: a cut vector committed without its record is no longer
    // pending and invisible to `outstanding_cuts` — the silent state the
    // record exists to prevent (found on review).
    crate::redact::in_savepoint(conn, "store_vector", || {
        conn.execute(
            &format!("INSERT OR REPLACE INTO {table} ({col}, embedding) VALUES (?1, ?2)"),
            params![id, vec_to_json(vec)],
        )?;
        let r#ref = format!("{table}:{id}");
        conn.execute(
            "DELETE FROM event_log WHERE kind = ?1 AND ref = ?2",
            params![EMBED_CUT_EVENT, r#ref],
        )?;
        if let Some(c) = cut {
            let mut payload = serde_json::json!({ "kept": c.kept, "of": c.of, "model": model });
            if c.by_cap {
                payload["by"] = "cap".into();
            }
            crate::ledger::log_event(
                conn,
                EMBED_CUT_EVENT,
                Some(&r#ref),
                Some(&payload.to_string()),
            )?;
        }
        Ok(())
    })
}

/// Delete the cut records whose vector is gone — what `redact` calls after
/// removing a redacted item's vectors. The records are keyed on the vector
/// table's row id, not the item's uid, so redaction's uid and payload
/// matching never reaches them; without this, an episode's row id and its
/// passage's size would outlive the episode (found on review). Returns the
/// rows deleted.
pub fn purge_orphan_cuts(conn: &Connection) -> Result<usize> {
    let all: Vec<String> = conn
        .prepare("SELECT ref FROM event_log WHERE kind = ?1")?
        .query_map(params![EMBED_CUT_EVENT], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let live: std::collections::HashSet<String> = outstanding_cuts(conn)?
        .into_iter()
        .map(|(t, id)| format!("{t}:{id}"))
        .collect();
    let mut n = 0;
    for r in all.iter().filter(|r| !live.contains(*r)) {
        n += conn.execute(
            "DELETE FROM event_log WHERE kind = ?1 AND ref = ?2",
            params![EMBED_CUT_EVENT, r],
        )?;
    }
    Ok(n)
}

/// Every stored vector that is still of a shortened passage, as
/// (`vec_episode` | `vec_fact` | `vec_rejected`, row id) — a record whose
/// vector is gone (deleted for repair, redacted) no longer counts. Server
/// cuts and cap clips both: see [`outstanding_cut_records`] to tell them
/// apart.
pub fn outstanding_cuts(conn: &Connection) -> Result<Vec<(String, i64)>> {
    Ok(outstanding_cut_records(conn)?
        .into_iter()
        .map(|(t, id, _)| (t, id))
        .collect())
}

/// [`outstanding_cuts`], each with whether it was clipped at the passage
/// cap (`true`) rather than refused by the server. One query per record;
/// the cap clips are a share of the corpus under a short cap, so a caller
/// that wants only their number reads [`capped_count`].
pub fn outstanding_cut_records(conn: &Connection) -> Result<Vec<(String, i64, bool)>> {
    let refs: Vec<(String, Option<String>)> = conn
        .prepare("SELECT ref, payload FROM event_log WHERE kind = ?1 ORDER BY id")?
        .query_map(params![EMBED_CUT_EVENT], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut out = vec![];
    for (r, payload) in refs {
        let by_cap = payload
            .and_then(|p| serde_json::from_str::<serde_json::Value>(&p).ok())
            .is_some_and(|p| p["by"] == "cap");
        if let Some((table, id)) = live_vector_ref(conn, &r)? {
            out.push((table, id, by_cap));
        }
    }
    Ok(out)
}

/// A cut record's `<vec table>:<row id>`, if that vector is still stored.
fn live_vector_ref(conn: &Connection, r: &str) -> Result<Option<(String, i64)>> {
    let Some((table, id)) = r.split_once(':') else {
        return Ok(None);
    };
    let col = match table {
        "vec_episode" => "episode_id",
        "vec_fact" => "fact_id",
        "vec_rejected" => "candidate_id",
        _ => return Ok(None),
    };
    let Ok(id) = id.parse::<i64>() else {
        return Ok(None);
    };
    let present: bool = conn.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE {col} = ?1)"),
        params![id],
        |r| r.get(0),
    )?;
    Ok(present.then(|| (table.to_string(), id)))
}

/// How many cap-clip records are open and still have their vector, in one
/// query: the same live-vector check [`live_vector_ref`] makes per row, so a
/// record whose vector was deleted and not yet re-embedded is not counted.
pub fn capped_count(conn: &Connection) -> Result<usize> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM event_log e WHERE e.kind = ?1 \
           AND json_extract(e.payload, '$.by') = 'cap' \
           AND ((e.ref LIKE 'vec_episode:%' AND EXISTS (SELECT 1 FROM vec_episode \
                   WHERE episode_id = CAST(substr(e.ref, 13) AS INTEGER))) \
             OR (e.ref LIKE 'vec_fact:%' AND EXISTS (SELECT 1 FROM vec_fact \
                   WHERE fact_id = CAST(substr(e.ref, 10) AS INTEGER))) \
             OR (e.ref LIKE 'vec_rejected:%' AND EXISTS (SELECT 1 FROM vec_rejected \
                   WHERE candidate_id = CAST(substr(e.ref, 14) AS INTEGER))))",
        params![EMBED_CUT_EVENT],
        |r| r.get(0),
    )?;
    Ok(n as usize)
}

/// [`outstanding_cut_records`] of server cuts only: the rows the `EMBED CUT`
/// ALERT names, without a lookup per cap clip.
pub fn outstanding_server_cuts(conn: &Connection) -> Result<Vec<(String, i64)>> {
    let refs: Vec<String> = conn
        .prepare(
            "SELECT ref FROM event_log WHERE kind = ?1 \
             AND COALESCE(json_extract(payload, '$.by'), '') != 'cap' ORDER BY id",
        )?
        .query_map(params![EMBED_CUT_EVENT], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let mut out = vec![];
    for r in refs {
        if let Some((table, id)) = live_vector_ref(conn, &r)? {
            out.push((table, id));
        }
    }
    Ok(out)
}

/// Embed episodes that don't yet have a vector.
pub fn embed_pending_episodes(
    conn: &Connection,
    embedder: &Embedder,
    limit: usize,
    batch_size: usize,
) -> Result<Embedded> {
    let mut stmt = conn.prepare(
        "SELECT e.id, e.body FROM episode e
         WHERE e.id NOT IN (SELECT episode_id FROM vec_episode)
         ORDER BY e.id LIMIT ?1",
    )?;
    let rows: Vec<(i64, String)> = stmt
        .query_map(params![limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;

    let mut out = Embedded::default();
    for chunk in rows.chunks(batch_size.max(1)) {
        let texts: Vec<String> = chunk.iter().map(|(_, b)| b.clone()).collect();
        let (vecs, cut) = embedder.embed_noting_cuts(&texts, EmbedTask::Document)?;
        for (i, ((id, _), vec)) in chunk.iter().zip(vecs.iter()).enumerate() {
            let c = cut.iter().find(|c| c.index == i);
            store_vector(
                conn,
                "vec_episode",
                "episode_id",
                *id,
                vec,
                c,
                &embedder.model,
            )?;
            // Server cuts only: a cap clip is recorded, reported apart.
            if c.is_some_and(|c| !c.by_cap) {
                out.cut.push(*id);
            }
            out.n += 1;
        }
    }
    Ok(out)
}

/// Embed facts (their NL `statement` — the embed target, §4.3) lacking vectors.
pub fn embed_pending_facts(
    conn: &Connection,
    embedder: &Embedder,
    limit: usize,
    batch_size: usize,
) -> Result<Embedded> {
    let mut stmt = conn.prepare(
        "SELECT f.id, f.statement FROM fact f
         WHERE f.id NOT IN (SELECT fact_id FROM vec_fact)
         ORDER BY f.id LIMIT ?1",
    )?;
    let rows: Vec<(i64, String)> = stmt
        .query_map(params![limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;

    let mut out = Embedded::default();
    for chunk in rows.chunks(batch_size.max(1)) {
        let texts: Vec<String> = chunk.iter().map(|(_, s)| s.clone()).collect();
        let (vecs, cut) = embedder.embed_noting_cuts(&texts, EmbedTask::Document)?;
        for (i, ((id, _), vec)) in chunk.iter().zip(vecs.iter()).enumerate() {
            let c = cut.iter().find(|c| c.index == i);
            store_vector(conn, "vec_fact", "fact_id", *id, vec, c, &embedder.model)?;
            // Server cuts only: a cap clip is recorded, reported apart.
            if c.is_some_and(|c| !c.by_cap) {
                out.cut.push(*id);
            }
            out.n += 1;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    /// An embedder that cannot reach anything. Any call that actually needs
    /// the server fails, which is what makes "did not embed" an assertion
    /// rather than a hope — the alternative, counting requests against a live
    /// llama-server, is the kind of test that passes when it is skipped.
    fn unreachable_embedder() -> Embedder {
        Embedder {
            // Port 0 is never listening.
            base_url: "http://127.0.0.1:0".into(),
            model: "test-embed".into(),
            dims: 4,
            max_chars: 1000,
            thresholds: Default::default(),
            timeout: Duration::from_millis(200),
        }
    }

    /// Search no longer re-probes per arm: the caller's `available()` gate
    /// is what put an embedder in its hands. So an embedder that stops
    /// answering mid-run is an error the caller sees, not a vector arm
    /// quietly left empty — which is what the per-arm probe used to turn it
    /// into.
    #[test]
    fn a_dead_embedder_mid_run_is_an_error_not_an_empty_arm() {
        let conn = crate::db::open_memory().unwrap();
        let e = unreachable_embedder();
        assert!(crate::search::hybrid_facts(&conn, Some(&e), "anything", true, 5).is_err());
        assert!(crate::search::hybrid_episodes(
            &conn,
            Some(&e),
            "anything",
            None,
            None,
            None,
            true,
            5
        )
        .is_err());
    }

    /// Stored vectors of another model are never ranked against this one's
    /// query: the vector arm drops out and the keyword arm answers. Proven
    /// with an embedder that cannot be reached — had the arm run, the
    /// search would be an error (the test above).
    #[test]
    fn search_skips_the_vector_arm_over_another_models_vectors() {
        let conn = crate::db::open_memory().unwrap();
        let e = unreachable_embedder();
        set_embed_meta(&conn, "some-older-embedder", e.dims, "document").unwrap();
        assert!(crate::search::hybrid_facts(&conn, Some(&e), "anything", true, 5).is_ok());
        assert!(crate::search::hybrid_episodes(
            &conn,
            Some(&e),
            "anything",
            None,
            None,
            None,
            true,
            5
        )
        .is_ok());
        assert!(for_stored_vectors(&conn, Some(&e)).is_none());

        // And the pack says so in-band: a consumer can tell a keyword-only
        // pack from a thin one.
        let pack = crate::router::query(&conn, Some(&e), "what happened", 5, 2000, true, None)
            .expect("keyword-only, not an error");
        let note = pack
            .vector_search_off
            .expect("the pack names the dropped arm");
        assert!(
            note.contains("some-older-embedder") && note.contains("--rebuild"),
            "{note}"
        );
        // Nor does it vote in the demand ledger: its winners are the
        // keyword arm's alone.
        let pack = crate::router::query(
            &conn,
            Some(&e),
            "what happened",
            5,
            2000,
            true,
            Some("cli.query"),
        )
        .unwrap();
        assert!(pack.vector_search_off.is_some());
        let logged: i64 = conn
            .query_row("SELECT COUNT(*) FROM query_log", [], |r| r.get(0))
            .unwrap();
        assert_eq!(logged, 0, "a degraded pack is not demand");
        // An aggregate never had a vector arm, so it carries no such note.
        let agg = crate::router::query(&conn, Some(&e), "how many meetings", 5, 2000, true, None)
            .unwrap();
        assert_eq!(agg.intent, crate::router::Intent::Aggregate);
        assert!(
            agg.vector_search_off.is_none(),
            "{:?}",
            agg.vector_search_off
        );

        set_embed_meta(&conn, &e.model, e.dims, &e.index_identity()).unwrap();
        assert!(
            for_stored_vectors(&conn, Some(&e)).is_some(),
            "its own vectors"
        );
        let pack = crate::router::query(&conn, None, "what happened", 5, 2000, true, None).unwrap();
        assert!(pack.vector_search_off.is_none());
        // The same query with the arm intact is demand, and is logged —
        // so the zero above is the guard, not a ledger that never writes.
        crate::router::query(
            &conn,
            None,
            "what happened",
            5,
            2000,
            true,
            Some("cli.query"),
        )
        .unwrap();
        let logged: i64 = conn
            .query_row("SELECT COUNT(*) FROM query_log", [], |r| r.get(0))
            .unwrap();
        assert_eq!(logged, 1);
    }

    /// A tag-only query has no text, so its recall goes straight to the
    /// anchored listing with no vector arm — and carries no note about an
    /// arm it never had (`eval` refuses a pack that does).
    #[test]
    fn a_tag_only_query_carries_no_vector_note() {
        let conn = crate::db::open_memory().unwrap();
        let e = unreachable_embedder();
        set_embed_meta(&conn, "some-older-embedder", e.dims, "document").unwrap();
        let ep = crate::episode::Episode {
            id: 0,
            uid: String::new(),
            source: "note".into(),
            source_id: "tag-only-1".into(),
            source_ref: None,
            body: "A note about the shared kiln.".into(),
            occurred_at: "2026-08-01 12:00:00".into(),
            occurred_end: None,
            ingested_at: String::new(),
            lat: None,
            lon: None,
            location: None,
            sensitivity: "personal".into(),
            scope_id: None,
            meta: None,
            raw: None,
            utterances: None,
        };
        let id = crate::episode::upsert_episode(&conn, &ep).unwrap().0;
        crate::episode::annotate_episode(&conn, id, "tag", "pottery").unwrap();

        let pack = crate::router::query(&conn, Some(&e), "#pottery", 5, 2000, true, None).unwrap();
        assert!(
            pack.vector_search_off.is_none(),
            "{:?}",
            pack.vector_search_off
        );
        // With text beside the tag the vector arm would have ranked, so the
        // note is there.
        let pack =
            crate::router::query(&conn, Some(&e), "#pottery kiln", 5, 2000, true, None).unwrap();
        assert!(pack.vector_search_off.is_some());
    }

    fn store(conn: &Connection, e: &Embedder, id: i64, text: &str, v: &[f32]) {
        conn.execute(
            "INSERT OR REPLACE INTO candidate_embedding
                 (candidate_id, text_hash, dims, embedding, written_at)
             VALUES (?1, ?2, ?3, ?4, datetime('now'))",
            params![
                id,
                candidate_key(&e.model, e.max_chars, EmbedTask::Document, text),
                e.dims as i64,
                vec_to_bytes(v)
            ],
        )
        .unwrap();
    }

    /// **The queue is embedded once, not once per look.**
    ///
    /// Grouping the review queue re-embedded every pending statement on every
    /// call — the whole queue, measured in tens of seconds, paid again for
    /// each threshold the stepper visited and each group a reviewer stepped
    /// out of. A pending statement's text does not change while it waits, so
    /// the second call has nothing to ask the server.
    ///
    /// Proven by making the server unreachable: before the cache this call
    /// could only fail.
    #[test]
    fn a_cached_candidate_is_never_embedded_again() {
        let conn = crate::db::open_memory().unwrap();
        let e = unreachable_embedder();
        store(&conn, &e, 1, "Sage plays the cello", &[1.0, 0.0, 0.0, 0.0]);
        store(&conn, &e, 2, "Sage plays cello", &[0.0, 1.0, 0.0, 0.0]);

        let got = embed_candidates(
            &conn,
            &e,
            &[1, 2],
            &["Sage plays the cello".into(), "Sage plays cello".into()],
            EmbedTask::Document,
        )
        .expect("a fully cached batch must not reach the embedding server");
        assert_eq!(
            got,
            vec![
                Some(vec![1.0, 0.0, 0.0, 0.0]),
                Some(vec![0.0, 1.0, 0.0, 0.0])
            ]
        );
    }

    /// A hit is keyed on the text, not the id. A candidate whose statement
    /// was edited must be re-embedded rather than answered with the vector of
    /// what it used to say — a wrong vector does not fail, it silently
    /// regroups the queue around a statement nobody wrote.
    #[test]
    fn an_edited_statement_is_a_miss() {
        let conn = crate::db::open_memory().unwrap();
        let e = unreachable_embedder();
        store(&conn, &e, 1, "Sage plays the cello", &[1.0, 0.0, 0.0, 0.0]);

        let err = embed_candidates(
            &conn,
            &e,
            &[1],
            &["Sage plays the viola".into()],
            EmbedTask::Document,
        );
        assert!(err.is_err(), "an edited statement must not hit the cache");
    }

    /// Same for the model and the task's instruction: the vectors of two
    /// models are not comparable, and nothing about a stored row reveals
    /// which one wrote it. Both ride in the key, so a swap invalidates by
    /// construction instead of by anyone remembering to clear a table.
    #[test]
    fn another_model_or_task_does_not_read_this_cache() {
        let conn = crate::db::open_memory().unwrap();
        let e = unreachable_embedder();
        store(&conn, &e, 1, "Sage plays the cello", &[1.0, 0.0, 0.0, 0.0]);

        let mut swapped = unreachable_embedder();
        swapped.model = "some-other-embed".into();
        assert!(
            embed_candidates(
                &conn,
                &swapped,
                &[1],
                &["Sage plays the cello".into()],
                EmbedTask::Document
            )
            .is_err(),
            "a different model must not read another model's vectors"
        );

        // Document carries no instruction and Dedup does, so the two ask the
        // server different questions about the same text.
        assert!(
            embed_candidates(
                &conn,
                &e,
                &[1],
                &["Sage plays the cello".into()],
                EmbedTask::Dedup
            )
            .is_err(),
            "a different embed task must not read Document's vectors"
        );
    }

    /// A row of the wrong width is corrupt, not a hit. Letting it through
    /// would put a short vector into the clustering, where it changes every
    /// cosine it touches without failing anything.
    #[test]
    fn a_vector_of_the_wrong_width_is_not_a_hit() {
        let conn = crate::db::open_memory().unwrap();
        let e = unreachable_embedder();
        conn.execute(
            "INSERT INTO candidate_embedding (candidate_id, text_hash, dims, embedding)
             VALUES (1, ?1, 4, ?2)",
            params![
                candidate_key(
                    &e.model,
                    e.max_chars,
                    EmbedTask::Document,
                    "Sage plays the cello"
                ),
                // Two floats where the row claims four — a truncated write.
                vec_to_bytes(&[1.0, 0.0])
            ],
        )
        .unwrap();
        assert!(
            embed_candidates(
                &conn,
                &e,
                &[1],
                &["Sage plays the cello".into()],
                EmbedTask::Document
            )
            .is_err(),
            "a stored vector that is not `dims` wide must be re-embedded"
        );
    }

    /// The cache does not outlive the queue: a candidate that has been
    /// judged will never be grouped again, so its vector is weight.
    #[test]
    fn a_judged_candidate_loses_its_cached_vector() {
        let conn = crate::db::open_memory().unwrap();
        let e = unreachable_embedder();
        for (id, status) in [(1, "proposed"), (2, "accepted"), (3, "rejected")] {
            conn.execute(
                "INSERT INTO fact_candidate (id, payload, status, created_at)
                 VALUES (?1, json_object('statement', 'x'), ?2, datetime('now'))",
                params![id, status],
            )
            .unwrap();
            store(&conn, &e, id, "x", &[1.0, 0.0, 0.0, 0.0]);
        }
        assert_eq!(prune_candidate_embeddings(&conn), 2);
        let left: i64 = conn
            .query_row("SELECT candidate_id FROM candidate_embedding", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(left, 1, "the pending candidate keeps its vector");
    }

    /// Position is the only thing tying a vector to its candidate, so two
    /// lists that disagree is a caller bug and cannot be guessed at.
    #[test]
    fn mismatched_ids_and_texts_are_refused() {
        let conn = crate::db::open_memory().unwrap();
        assert!(embed_candidates(
            &conn,
            &unreachable_embedder(),
            &[1, 2],
            &["only one".into()],
            EmbedTask::Document
        )
        .is_err());
    }
}

#[cfg(test)]
mod tests {
    /// The rejected index follows every width rebuild, and re-aligns
    /// itself when it was created at the migration default beside
    /// siblings rebuilt earlier.
    #[test]
    fn vec_rejected_tracks_the_vector_width() {
        let conn = crate::db::open_memory().unwrap();
        let dims_of = |name: &str| -> Option<usize> {
            use rusqlite::OptionalExtension;
            let sql: Option<String> = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE name = ?1",
                    rusqlite::params![name],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            let s = sql?;
            let i = s.find("FLOAT[")?;
            s[i + 6..].split(']').next()?.parse().ok()
        };
        assert_eq!(dims_of("vec_rejected"), Some(768), "V022 default");
        assert!(super::ensure_vec_dims(&conn, 1024).unwrap());
        assert_eq!(dims_of("vec_rejected"), Some(1024), "rebuild carries it");
        // Simulate a store rebuilt before V022: recreate at the wrong width.
        conn.execute_batch(
            "DROP TABLE vec_rejected;
             CREATE VIRTUAL TABLE vec_rejected USING vec0(candidate_id INTEGER PRIMARY KEY, embedding FLOAT[768]);",
        )
        .unwrap();
        super::ensure_vec_rejected(&conn).unwrap();
        assert_eq!(
            dims_of("vec_rejected"),
            Some(1024),
            "re-aligned to siblings"
        );
    }

    /// An on-demand server answers `/health` only after it has loaded. A
    /// probe that gives up first reports a sleeping server as absent, and
    /// every caller that gates on it degrades to keyword-only search without
    /// a word — so this must hold for a server slower than the old 1.5 s cap.
    #[test]
    fn available_waits_out_a_cold_start() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut conn, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = conn.read(&mut buf);
                // Longer than the probe used to wait; well inside a cold start.
                std::thread::sleep(Duration::from_millis(2500));
                let body = r#"{"status":"ok"}"#;
                let _ = write!(
                    conn,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        let e = Embedder {
            base_url: format!("http://127.0.0.1:{port}"),
            model: "test-embed".into(),
            dims: 4,
            max_chars: 1000,
            thresholds: Default::default(),
            timeout: Duration::from_secs(5),
        };
        assert!(
            e.available(),
            "a server that answers after 2.5 s is up, not absent"
        );
    }

    /// A socket front end that resets the probe's connection during a cold
    /// start is a server on its way, not an absent one.
    #[test]
    fn available_waits_through_a_reset() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            // First connection: accepted and dropped without a response.
            if let Ok((conn, _)) = listener.accept() {
                drop(conn);
            }
            if let Ok((mut conn, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = conn.read(&mut buf);
                let body = r#"{"status":"ok"}"#;
                let _ = write!(
                    conn,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let e = Embedder {
            base_url: format!("http://127.0.0.1:{port}"),
            model: "test-embed".into(),
            dims: 4,
            max_chars: 1000,
            thresholds: Default::default(),
            timeout: Duration::from_secs(5),
        };
        assert!(e.available(), "a reset mid-start is not absence");
    }

    /// A server that holds the port and keeps failing is `Failing` — so a
    /// caller can say "look at the one that is there" rather than advise
    /// starting a second server over it.
    #[test]
    fn a_server_answering_502_is_failing_not_absent() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { return };
                let mut buf = [0u8; 1024];
                let _ = conn.read(&mut buf);
                let _ = conn.write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let e = Embedder {
            base_url: format!("http://127.0.0.1:{port}"),
            model: "test-embed".into(),
            dims: 4,
            max_chars: 1000,
            thresholds: Default::default(),
            timeout: Duration::from_secs(5),
        };
        assert!(matches!(
            e.health_within(Duration::from_millis(800)),
            EmbedHealth::Failing(_)
        ));
    }

    /// A 4xx other than 404 will not come good by waiting — `Failing`, fast.
    #[test]
    fn a_401_is_failing_at_once() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { return };
                let mut buf = [0u8; 1024];
                let _ = conn.read(&mut buf);
                let _ = conn.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let e = Embedder {
            base_url: format!("http://127.0.0.1:{port}"),
            model: "test-embed".into(),
            dims: 4,
            max_chars: 1000,
            thresholds: Default::default(),
            timeout: Duration::from_secs(5),
        };
        let t = std::time::Instant::now();
        assert!(matches!(
            e.health_within(Duration::from_secs(10)),
            EmbedHealth::Failing(_)
        ));
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

    #[test]
    fn nothing_listening_is_absent() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let e = Embedder {
            base_url: format!("http://127.0.0.1:{port}"),
            model: "test-embed".into(),
            dims: 4,
            max_chars: 1000,
            thresholds: Default::default(),
            timeout: Duration::from_secs(5),
        };
        assert!(matches!(
            e.health_within(Duration::from_secs(5)),
            EmbedHealth::Absent(_)
        ));
    }

    /// A malformed URL can never become a loaded model: "no", at once — and
    /// named as the setting's fault, not a missing server.
    #[test]
    fn available_is_a_fast_no_for_a_malformed_url() {
        let e = Embedder {
            base_url: "http//127.0.0.1:8081".into(),
            model: "test-embed".into(),
            dims: 4,
            max_chars: 1000,
            thresholds: Default::default(),
            timeout: Duration::from_secs(5),
        };
        let t = std::time::Instant::now();
        assert!(!e.available());
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        assert!(matches!(
            e.health_within(Duration::from_secs(5)),
            EmbedHealth::Misconfigured(_)
        ));
    }

    /// The other direction: nothing listening is "no", at once — not after
    /// the whole deadline.
    #[test]
    fn available_is_a_fast_no_when_nothing_listens() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let e = Embedder {
            base_url: format!("http://127.0.0.1:{port}"),
            model: "test-embed".into(),
            dims: 4,
            max_chars: 1000,
            thresholds: Default::default(),
            timeout: Duration::from_secs(5),
        };
        let t = std::time::Instant::now();
        assert!(!e.available());
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

    /// A hand-started llama-server answers `/health` 503 for the length of
    /// its load. That is a server, loading — `available()` must wait for it
    /// rather than read the first 503 as absence.
    #[test]
    fn available_waits_through_503_loading() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for n in 0.. {
                let Ok((mut conn, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 1024];
                let _ = conn.read(&mut buf);
                let (status, body) = if n < 3 {
                    (
                        "503 Service Unavailable",
                        r#"{"error":{"message":"Loading model"}}"#,
                    )
                } else {
                    ("200 OK", r#"{"status":"ok"}"#)
                };
                let _ = write!(
                    conn,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let e = Embedder {
            base_url: format!("http://127.0.0.1:{port}"),
            model: "test-embed".into(),
            dims: 4,
            max_chars: 1000,
            thresholds: Default::default(),
            timeout: Duration::from_secs(5),
        };
        assert!(e.available(), "503 is loading, not absent");
    }

    use super::*;

    #[test]
    fn a_document_carries_no_instruction() {
        // Both candidate families instruct the query side only. Prefixing a
        // document would bake the instruction text into the stored vector.
        assert!(EmbedTask::Document.default_instruction().is_none());
        assert!(EmbedTask::Retrieval.default_instruction().is_some());
    }

    #[test]
    fn dedup_and_retrieval_ask_different_questions() {
        assert_ne!(
            EmbedTask::Dedup.default_instruction(),
            EmbedTask::Retrieval.default_instruction()
        );
    }

    #[test]
    fn the_embed_url_is_not_the_chat_url() {
        // llama-server serves one model per process; pointing these at one port
        // silently sends embedding requests to the chat model.
        assert_ne!(DEFAULT_EMBED_URL, crate::llm::DEFAULT_BASE_URL);
    }

    #[test]
    fn declared_dims_round_trip_through_the_schema() {
        let conn = crate::db::open_memory().expect("memory db");
        // The schema, not a constant, is what the embedder must agree with.
        assert!(ensure_vec_dims(&conn, 1024).expect("rebuild"));
        assert_eq!(declared_vec_dims(&conn).unwrap(), Some(1024));
        assert!(!ensure_vec_dims(&conn, 1024).expect("idempotent"));
        assert!(ensure_vec_dims(&conn, 768).expect("rebuild back"));
        assert_eq!(declared_vec_dims(&conn).unwrap(), Some(768));
    }

    #[test]
    fn a_context_overflow_is_recognised_by_message() {
        // The split-and-retry hinges on this. A false negative aborts a
        // corpus-wide re-embed; a false positive costs one extra request.
        assert!(is_context_overflow(&Error::Embed(
            "embedding server 400: {\"error\":{\"type\":\"exceed_context_size_error\"}}".into()
        )));
        assert!(is_context_overflow(&Error::Embed(
            "request (9292 tokens) exceeds the available context size (8192 tokens)".into()
        )));
        assert!(!is_context_overflow(&Error::Embed(
            "connection refused".into()
        )));
    }

    #[test]
    fn a_batch_too_large_refusal_is_recognised_by_message() {
        let e = Error::Embed(
            "embedding server 500: {\"error\":{\"code\":500,\"message\":\"input (9001 tokens) is \
             too large to process. increase the physical batch size (current batch size: \
             2048)\",\"type\":\"server_error\"}}"
                .into(),
        );
        assert!(is_batch_overflow(&e) && is_too_long(&e));
        assert!(!is_context_overflow(&e), "the two stay distinguishable");
        assert_eq!(refusal_numbers(&e), Some((9001, 2048)));
        let overflow = Error::Embed(
            "request (9292 tokens) exceeds the available context size (8192 tokens)".into(),
        );
        assert!(is_too_long(&overflow));
        assert_eq!(refusal_numbers(&overflow), Some((9292, 8192)));
        assert_eq!(
            refusal_numbers(&Error::Embed("too large to process".into())),
            None
        );
        assert!(!is_too_long(&Error::Embed(
            "embedding server 500: out of memory".into()
        )));
    }

    /// Each cut is strictly shorter, sized from the server's numbers when
    /// it gives them and halved when it does not.
    #[test]
    fn the_next_cut_follows_the_servers_numbers() {
        let said = |asked: usize, allowed: usize| {
            Error::Embed(format!(
                "input ({asked} tokens) is too large to process. increase the physical batch \
                 size (current batch size: {allowed})"
            ))
        };
        assert_eq!(next_keep(1000, &said(1000, 500)), 450);
        assert_eq!(
            next_keep(1000, &Error::Embed("too large to process".into())),
            500
        );
        // Numbers that would not shrink it fall back to halving.
        assert_eq!(next_keep(1000, &said(500, 1000)), 500);
        assert_eq!(next_keep(1, &said(1000, 500)), 0);
    }

    // ── Prompt styles ──────────────────────────────────────────────────────

    /// The exact strings each model is sent. A wrong prefix is a quieter
    /// failure than a wrong width — a vector comes back either way.
    #[test]
    fn each_model_words_its_inputs_its_own_way() {
        use EmbedTask::*;
        let q = PromptStyle::Qwen3;
        assert_eq!(q.format(Document, "Rowan keeps bees."), "Rowan keeps bees.");
        assert_eq!(
            q.format(Retrieval, "who keeps bees"),
            "Instruct: Given a search query, retrieve relevant facts and episodes from a \
             personal knowledge graph\nQuery: who keeps bees"
        );
        assert_eq!(
            q.format(Dedup, "Rowan keeps bees."),
            "Instruct: Retrieve statements that assert the same fact as the given \
             statement\nQuery: Rowan keeps bees."
        );

        let g = PromptStyle::EmbeddingGemma;
        assert_eq!(
            g.format(Document, "Rowan keeps bees."),
            "title: none | text: Rowan keeps bees."
        );
        assert_eq!(
            g.format(Retrieval, "who keeps bees"),
            "task: search result | query: who keeps bees"
        );
        assert_eq!(
            g.format(Dedup, "Rowan keeps bees."),
            "task: sentence similarity | query: Rowan keeps bees."
        );

        let w = PromptStyle::Wemm;
        assert_eq!(
            w.format(Document, "Rowan keeps bees."),
            "<|im_start|>user\nRowan keeps bees.<|im_end|><embedding>"
        );
        assert_eq!(
            w.format(Retrieval, "who keeps bees"),
            "<|im_start|>user\nGiven a search query, retrieve relevant facts and episodes \
             from a personal knowledge graph.\nwho keeps bees<|im_end|><embedding>"
        );
        assert_eq!(
            w.format(Dedup, "Rowan keeps bees."),
            "<|im_start|>user\nRetrieve statements that assert the same fact as the given \
             statement.\nRowan keeps bees.<|im_end|><embedding>"
        );
    }

    /// The configured name picks the style; an unknown name keeps Qwen3's.
    #[test]
    fn the_model_name_picks_the_style() {
        let mut e = Embedder {
            model: crate::embed_model::EMBEDDINGGEMMA_2.into(),
            ..Embedder::default()
        };
        assert_eq!(e.style(), PromptStyle::EmbeddingGemma);
        e.model = crate::embed_model::WEMM_OMNI_5B.into();
        assert_eq!(e.style(), PromptStyle::Wemm);
        e.model = crate::embed_model::HARRIER.into();
        assert_eq!(e.style(), PromptStyle::Qwen3);
        e.model = "an-embedder-from-next-year".into();
        assert_eq!(e.style(), PromptStyle::Qwen3);
    }

    /// Harrier's identities are byte-for-byte the ones it had before styles
    /// existed — the recorded `embed_meta` instruction and the cache key —
    /// so an existing harrier store is neither refused nor re-embedded.
    #[test]
    fn harrier_keeps_the_identities_it_always_had() {
        assert_eq!(PromptStyle::Qwen3.index_identity(), "document");
        for task in [EmbedTask::Document, EmbedTask::Retrieval, EmbedTask::Dedup] {
            assert_eq!(
                PromptStyle::Qwen3.task_identity(task),
                task.default_instruction().unwrap_or("")
            );
        }
        // The cache key, computed the way it was before this table.
        let old_key = |model: &str, task: EmbedTask, text: &str| {
            let mut h = Sha256::new();
            for part in [model, task.default_instruction().unwrap_or(""), text] {
                h.update((part.len() as u64).to_le_bytes());
                h.update(part.as_bytes());
            }
            format!("{:x}", h.finalize())
        };
        // The cap now rides in every key, so each row written before it
        // misses once and is re-embedded: the cost of recording the cap
        // always (the owner's ruling, review of #32).
        for task in [EmbedTask::Document, EmbedTask::Dedup] {
            assert_ne!(
                candidate_key(
                    crate::embed_model::HARRIER,
                    crate::embed_model::DEFAULT_MAX_CHARS,
                    task,
                    "Rowan keeps bees."
                ),
                old_key(crate::embed_model::HARRIER, task, "Rowan keeps bees.")
            );
        }
    }

    /// Change the style and the identity changes with it — in `embed_meta`
    /// and per task — so stored vectors of one wording are caught, not
    /// compared with another's.
    #[test]
    fn the_identity_changes_with_the_style() {
        let styles = [
            PromptStyle::Qwen3,
            PromptStyle::EmbeddingGemma,
            PromptStyle::Wemm,
        ];
        let index: std::collections::HashSet<String> =
            styles.iter().map(|s| s.index_identity()).collect();
        assert_eq!(index.len(), 3, "{index:?}");
        for task in [EmbedTask::Document, EmbedTask::Retrieval, EmbedTask::Dedup] {
            let per_task: std::collections::HashSet<String> =
                styles.iter().map(|s| s.task_identity(task)).collect();
            assert_eq!(per_task.len(), 3, "{task:?}: {per_task:?}");
        }
        // One line each: identities are quoted into grepped log lines.
        for s in styles {
            for id in [s.index_identity(), s.task_identity(EmbedTask::Retrieval)] {
                assert!(!id.chars().any(char::is_control), "{s:?}: {id:?}");
            }
        }
    }

    #[test]
    fn a_stored_identity_of_another_style_is_a_mismatch() {
        let conn = crate::db::open_memory().unwrap();
        let mut e = Embedder {
            model: crate::embed_model::HARRIER.into(),
            dims: 1024,
            ..Embedder::default()
        };
        assert_eq!(
            index_identity_mismatch(&conn, &e).unwrap(),
            None,
            "nothing recorded"
        );

        // harrier's wording with no cap: written before caps were recorded,
        // so a mismatch even for harrier (review of #32) ...
        set_embed_meta(&conn, crate::embed_model::HARRIER, 1024, "document").unwrap();
        assert!(
            index_identity_mismatch(&conn, &e).unwrap().is_some(),
            "an unrecorded cap is unknown"
        );
        // ... and what harrier writes now matches.
        let harrier_now = e.index_identity();
        set_embed_meta(&conn, crate::embed_model::HARRIER, 1024, &harrier_now).unwrap();
        assert_eq!(
            index_identity_mismatch(&conn, &e).unwrap(),
            None,
            "harrier as written"
        );

        e.model = crate::embed_model::EMBEDDINGGEMMA_2.into();
        e.max_chars = 8_000;
        assert_eq!(
            index_identity_mismatch(&conn, &e).unwrap(),
            Some((crate::embed_model::HARRIER.into(), 1024, harrier_now))
        );
        // Same name, same width, the wording recorded by another style.
        set_embed_meta(
            &conn,
            crate::embed_model::EMBEDDINGGEMMA_2,
            1024,
            "document",
        )
        .unwrap();
        assert!(index_identity_mismatch(&conn, &e).unwrap().is_some());
        set_embed_meta(
            &conn,
            crate::embed_model::EMBEDDINGGEMMA_2,
            1024,
            &e.index_identity(),
        )
        .unwrap();
        assert_eq!(index_identity_mismatch(&conn, &e).unwrap(), None);
    }

    #[test]
    fn stored_vectors_are_noticed_in_any_table() {
        let conn = crate::db::open_memory().unwrap();
        assert!(!has_stored_vectors(&conn).unwrap());
        let v = vec_to_json(&[0.5f32; 768]);
        conn.execute(
            "INSERT INTO vec_rejected (candidate_id, embedding) VALUES (1, ?1)",
            params![v],
        )
        .unwrap();
        assert!(has_stored_vectors(&conn).unwrap());
        rebuild_vec_tables(&conn, 768).unwrap();
        assert!(
            !has_stored_vectors(&conn).unwrap(),
            "a rebuild empties all three"
        );
    }

    /// `embed` adds to nothing it cannot name: stored vectors with no
    /// recorded identity are refused like another model's, never adopted —
    /// and the readers drop them the same way.
    #[test]
    fn embed_refuses_to_add_beside_unrecorded_vectors() {
        let conn = crate::db::open_memory().unwrap();
        let e = Embedder {
            model: crate::embed_model::EMBEDDINGGEMMA_2.into(),
            dims: 768,
            ..Embedder::default()
        };
        assert_eq!(why_not_add_to(&conn, &e).unwrap(), None, "an empty store");
        // Meta written, no vectors yet: the first embed after a rebuild.
        set_embed_meta(&conn, "some-older-embedder", 768, "document").unwrap();
        assert_eq!(why_not_add_to(&conn, &e).unwrap(), None, "nothing stored");

        conn.execute(
            "INSERT INTO vec_episode (episode_id, embedding) VALUES (1, ?1)",
            params![vec_to_json(&[0.5f32; 768])],
        )
        .unwrap();
        let other = why_not_add_to(&conn, &e).unwrap().expect("another model's");
        assert!(other.contains("some-older-embedder"), "{other}");

        conn.execute("DELETE FROM embed_meta", []).unwrap();
        let unknown = why_not_add_to(&conn, &e).unwrap().expect("unrecorded");
        assert!(unknown.contains("no recorded identity"), "{unknown}");
        // Readers too: unknown is not clean.
        let note = stored_vectors_note(&conn, &e).expect("readers refuse it as well");
        assert!(note.contains("no recorded identity"), "{note}");
        assert!(for_stored_vectors(&conn, Some(&e)).is_none());

        set_embed_meta(&conn, &e.model, e.dims, &e.index_identity()).unwrap();
        assert_eq!(why_not_add_to(&conn, &e).unwrap(), None, "its own");

        // A store recorded before caps were (the wording alone): its cap
        // is unknown, so it is refused at every cap, the default included,
        // and only a rebuild is offered (the owner's ruling, review of #32).
        let style = e.style().index_identity();
        set_embed_meta(&conn, &e.model, e.dims, &style).unwrap();
        let at_default = Embedder {
            model: e.model.clone(),
            dims: e.dims,
            max_chars: crate::embed_model::DEFAULT_MAX_CHARS,
            ..Embedder::default()
        };
        assert!(at_default.index_identity().ends_with("|cap=24000"));
        let said = why_not_add_to(&conn, &at_default)
            .unwrap()
            .expect("an unrecorded cap is not the default");
        assert!(
            said.contains("before the passage cap was recorded"),
            "{said}"
        );
        assert!(
            stored_vectors_note(&conn, &at_default).is_some(),
            "readers refuse it too"
        );
        let mut capped = Embedder {
            model: e.model.clone(),
            dims: e.dims,
            max_chars: 8_000,
            ..Embedder::default()
        };
        assert!(capped.index_identity().ends_with("|cap=8000"));
        let said = why_not_add_to(&conn, &capped)
            .unwrap()
            .expect("a cap change");
        // Named as a cap change, not as another model's vectors.
        assert!(
            said.contains("before the passage cap was recorded"),
            "{said}"
        );
        assert!(said.contains("the cap in force is 8000"), "{said}");
        assert!(
            !said.contains("would match them again"),
            "no unsound cure: {said}"
        );
        // Composed as a caller composes it: one well-formed sentence.
        let note = stored_vectors_note(&conn, &capped).expect("a reader's note");
        assert!(
            !note.contains(", or,") && !note.contains("or, but"),
            "{note}"
        );
        assert!(note.contains("(only a rebuild records it), but"), "{note}");
        // A store that names its cap is offered the cap back, which is sound.
        set_embed_meta(&conn, &e.model, e.dims, &at_default.index_identity()).unwrap();
        let said = why_not_add_to(&conn, &capped)
            .unwrap()
            .expect("a cap change");
        assert!(said.contains("embed_max_chars back to 24000"), "{said}");
        capped.max_chars = crate::embed_model::DEFAULT_MAX_CHARS;
        assert_eq!(why_not_add_to(&conn, &capped).unwrap(), None, "its own cap");
    }

    // ── Shortening a refused input ─────────────────────────────────────────

    /// A stand-in llama-server `/v1/embeddings` with llama-server's two size
    /// refusals: a request whose inputs together pass `context` chars is a
    /// context overflow, and one input past `batch` chars is the physical
    /// batch refusal a bidirectional model gets. One char is one token.
    /// Every request's inputs are recorded, in order.
    fn size_limited_server(
        batch: usize,
        context: usize,
        numbers: bool,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
        let log = seen.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                reader.read_exact(&mut body).unwrap();
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let inputs: Vec<String> = req["input"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|t| t.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                log.lock().unwrap().push(inputs.clone());
                let sizes: Vec<usize> = inputs.iter().map(|t| t.chars().count()).collect();
                let total: usize = sizes.iter().sum();
                let refusal = if total > context {
                    Some(format!(
                        "request ({total} tokens) exceeds the available context size ({context} tokens)"
                    ))
                } else {
                    sizes.iter().find(|n| **n > batch).map(|n| {
                        if numbers {
                            format!(
                                "input ({n} tokens) is too large to process. increase the \
                                 physical batch size (current batch size: {batch})"
                            )
                        } else {
                            "input is too large to process".to_string()
                        }
                    })
                };
                let (status, out) = match refusal {
                    Some(message) => (
                        "500 Internal Server Error",
                        serde_json::json!({"error": {"code": 500, "message": message, "type": "server_error"}}),
                    ),
                    None => (
                        "200 OK",
                        serde_json::json!({"data": inputs.iter().enumerate()
                            .map(|(i, _)| serde_json::json!({"index": i, "embedding": [1.0, 0.0, 0.0, 0.0]}))
                            .collect::<Vec<_>>()}),
                    ),
                };
                let out = out.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                );
            }
        });
        (format!("http://{addr}"), seen)
    }

    /// A passage past the cap is clipped before the server sees it, and that
    /// is recorded as a cut flagged `by_cap`, with `of` the whole passage;
    /// a server cut's `of` is the whole passage too, not the capped prefix
    /// (review of #32).
    #[test]
    fn a_passage_past_the_cap_is_recorded_not_silently_partial() {
        let (url, _) = size_limited_server(100, 100_000, true);
        let e = Embedder {
            max_chars: 50,
            ..sized_embedder(url)
        };
        let texts = vec!["s".repeat(40), "L".repeat(70)];
        let (_, cut) = e.embed_noting_cuts(&texts, EmbedTask::Document).unwrap();
        assert_eq!(
            cut,
            [Cut {
                index: 1,
                kept: 50,
                of: 70,
                by_cap: true
            }]
        );
        // Past the server's batch too: the server's cut, measured against
        // the whole passage.
        let (url, _) = size_limited_server(30, 100_000, true);
        let e = Embedder {
            max_chars: 50,
            ..sized_embedder(url)
        };
        let (_, cut) = e.embed_noting_cuts(&texts, EmbedTask::Document).unwrap();
        assert_eq!(cut.len(), 2, "{cut:?}");
        assert!(cut.iter().all(|c| !c.by_cap), "{cut:?}");
        assert_eq!(cut[1].of, 70);
    }

    /// A cap clip is recorded with its vector and counted apart from the
    /// server's cuts: one query for the count, and the ALERT's list names
    /// only what raising the server's batch would repair (review of #32).
    #[test]
    fn cap_clips_are_counted_apart_from_server_cuts() {
        let conn = crate::db::open_memory().unwrap();
        let (url, _) = size_limited_server(100, 100_000, true);
        let e = Embedder {
            max_chars: 200,
            ..sized_embedder(url)
        };
        rebuild_vec_tables(&conn, e.dims).unwrap();
        let mut ids = vec![];
        for (sid, body) in [
            ("c-1", "a".repeat(80)),
            ("c-2", "b".repeat(150)),
            ("c-3", "c".repeat(300)),
        ] {
            let ep = crate::episode::Episode {
                id: 0,
                uid: String::new(),
                source: "note".into(),
                source_id: sid.into(),
                source_ref: None,
                body,
                occurred_at: "2026-08-01 12:00:00".into(),
                occurred_end: None,
                ingested_at: String::new(),
                lat: None,
                lon: None,
                location: None,
                sensitivity: "personal".into(),
                scope_id: None,
                meta: None,
                raw: None,
                utterances: None,
            };
            ids.push(crate::episode::upsert_episode(&conn, &ep).unwrap().0);
        }
        // 150 is refused by the server (batch 100); 300 is clipped at the
        // cap to 200 first, then refused too, so it is the server's cut.
        let out = embed_pending_episodes(&conn, &e, 10, 8).unwrap();
        assert_eq!(out.cut, vec![ids[1], ids[2]], "server cuts only");
        assert_eq!(capped_count(&conn).unwrap(), 0);
        // A server that takes anything: the 300 is a cap clip alone.
        let (url, _) = size_limited_server(100_000, 1_000_000, true);
        let wide = Embedder {
            max_chars: 200,
            ..sized_embedder(url)
        };
        conn.execute("DELETE FROM vec_episode", []).unwrap();
        let out = embed_pending_episodes(&conn, &wide, 10, 8).unwrap();
        assert!(out.cut.is_empty(), "{out:?}");
        assert_eq!(capped_count(&conn).unwrap(), 1);
        assert!(outstanding_server_cuts(&conn).unwrap().is_empty());
        // A vector deleted and not yet re-embedded is not counted.
        conn.execute("DELETE FROM vec_episode WHERE episode_id = ?1", [ids[2]])
            .unwrap();
        assert_eq!(capped_count(&conn).unwrap(), 0);
        conn.execute("DELETE FROM vec_episode", []).unwrap();
        embed_pending_episodes(&conn, &wide, 10, 8).unwrap();
        assert_eq!(
            outstanding_cut_records(&conn).unwrap(),
            vec![("vec_episode".to_string(), ids[2], true)]
        );
    }

    /// The candidate cache misses on a cap change and stays warm at the
    /// default (review of #32).
    #[test]
    fn the_candidate_key_names_a_non_default_cap() {
        use crate::embed_model::{DEFAULT_MAX_CHARS, EMBEDDINGGEMMA_2};
        let k = |cap| candidate_key(EMBEDDINGGEMMA_2, cap, EmbedTask::Document, "x");
        assert_ne!(k(8_000), k(DEFAULT_MAX_CHARS));
        assert_ne!(k(8_000), k(9_000));
        assert_eq!(k(DEFAULT_MAX_CHARS), k(DEFAULT_MAX_CHARS));
        // A row written before the cap rode in the key misses at every cap.
        let mut old = Sha256::new();
        let wording =
            crate::embed_model::style_for(EMBEDDINGGEMMA_2).task_identity(EmbedTask::Document);
        for part in [EMBEDDINGGEMMA_2, wording.as_str(), "x"] {
            old.update((part.len() as u64).to_le_bytes());
            old.update(part.as_bytes());
        }
        assert_ne!(format!("{:x}", old.finalize()), k(DEFAULT_MAX_CHARS));
    }

    fn sized_embedder(base_url: String) -> Embedder {
        Embedder {
            base_url,
            // A known bare-document style, so an input's length on the wire
            // is its length in the test.
            model: crate::embed_model::HARRIER.into(),
            dims: 4,
            max_chars: 100_000,
            thresholds: Default::default(),
            timeout: Duration::from_secs(5),
        }
    }

    /// **One passage the server refuses as too long is shortened and
    /// retried, not fatal** — cut in proportion to what the server said it
    /// takes, and the rest of the batch keeps its full text.
    #[test]
    fn a_single_input_too_long_for_the_batch_is_cut_and_retried() {
        let (url, seen) = size_limited_server(100, 10_000, true);
        let e = sized_embedder(url);
        let texts = vec!["s".repeat(40), "L".repeat(1000), "t".repeat(40)];
        let got = e
            .embed(&texts, EmbedTask::Document)
            .expect("cut, not fatal");
        assert_eq!(got.len(), 3, "one vector per input, in order");

        let seen = seen.lock().unwrap();
        let accepted_long: Vec<usize> = seen
            .iter()
            .flatten()
            .filter(|t| t.starts_with('L'))
            .map(|t| t.chars().count())
            .collect();
        // 1000 asked against 100 allowed: 1000 × 100/1000 × 0.9 = 90.
        assert_eq!(*accepted_long.last().unwrap(), 90, "{accepted_long:?}");
        assert!(accepted_long.iter().all(|n| *n == 1000 || *n == 90));
        for short in seen.iter().flatten().filter(|t| !t.starts_with('L')) {
            assert_eq!(short.chars().count(), 40, "its neighbours are never cut");
        }
    }

    /// Without numbers in the refusal, each try keeps half.
    #[test]
    fn a_refusal_without_numbers_halves() {
        let (url, seen) = size_limited_server(100, 10_000, false);
        let e = sized_embedder(url);
        e.embed(&["L".repeat(1000)], EmbedTask::Document).unwrap();
        let sizes: Vec<usize> = seen
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .map(|t| t.chars().count())
            .collect();
        assert_eq!(sizes, vec![1000, 500, 250, 125, 62]);
    }

    /// A batch that overflows the context as a whole still SPLITS first:
    /// every input fits alone, so none of them is cut.
    #[test]
    fn an_overflowing_batch_splits_before_anything_is_cut() {
        let (url, seen) = size_limited_server(100, 150, true);
        let e = sized_embedder(url);
        let texts = vec!["a".repeat(80), "b".repeat(80), "c".repeat(80)];
        assert_eq!(e.embed(&texts, EmbedTask::Document).unwrap().len(), 3);
        let seen = seen.lock().unwrap();
        assert!(seen.len() > 1, "split into several requests");
        for t in seen.iter().flatten() {
            assert_eq!(
                t.chars().count(),
                80,
                "an input that fits alone is never cut"
            );
        }
    }

    /// A cut is reported by position, so a writer can name the row it
    /// stored a shortened vector for — and only a cut is reported.
    #[test]
    fn the_inputs_that_were_cut_are_named() {
        let (url, _) = size_limited_server(100, 100_000, true);
        let e = sized_embedder(url);
        let texts = vec!["a".repeat(80), "b".repeat(300), "c".repeat(80)];
        let (v, cut) = e.embed_noting_cuts(&texts, EmbedTask::Document).unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(cut.iter().map(|c| c.index).collect::<Vec<_>>(), vec![1]);
        assert!(cut[0].kept < cut[0].of && cut[0].of == 300, "{cut:?}");
        let fits = vec!["a".repeat(80), "c".repeat(80)];
        let (_, cut) = e.embed_noting_cuts(&fits, EmbedTask::Document).unwrap();
        assert!(cut.is_empty());
    }

    /// The writer turns the position into the row's id: the cut episode is
    /// no longer pending, so this is its only record.
    #[test]
    fn a_stored_cut_vector_names_its_row() {
        let conn = crate::db::open_memory().unwrap();
        let (url, _) = size_limited_server(100, 100_000, true);
        let e = sized_embedder(url);
        rebuild_vec_tables(&conn, e.dims).unwrap();
        let mut ids = vec![];
        for (sid, body) in [
            ("n-1", "a".repeat(80)),
            ("n-2", "b".repeat(300)),
            ("n-3", "c".repeat(80)),
        ] {
            let ep = crate::episode::Episode {
                id: 0,
                uid: String::new(),
                source: "note".into(),
                source_id: sid.into(),
                source_ref: None,
                body,
                occurred_at: "2026-08-01 12:00:00".into(),
                occurred_end: None,
                ingested_at: String::new(),
                lat: None,
                lon: None,
                location: None,
                sensitivity: "personal".into(),
                scope_id: None,
                meta: None,
                raw: None,
                utterances: None,
            };
            ids.push(crate::episode::upsert_episode(&conn, &ep).unwrap().0);
        }
        let out = embed_pending_episodes(&conn, &e, 10, 8).unwrap();
        assert_eq!(
            out,
            Embedded {
                n: 3,
                cut: vec![ids[1]]
            }
        );
        // And the row is stored, so it is not pending any more — which is
        // why the cut is recorded where it outlives tonight's log.
        assert_eq!(embed_pending_episodes(&conn, &e, 10, 8).unwrap().n, 0);
        let open = vec![("vec_episode".to_string(), ids[1])];
        assert_eq!(outstanding_cuts(&conn).unwrap(), open);

        // The repair: delete its vector and embed again against a server
        // that takes it whole — the record clears itself.
        conn.execute(
            "DELETE FROM vec_episode WHERE episode_id = ?1",
            params![ids[1]],
        )
        .unwrap();
        assert!(
            outstanding_cuts(&conn).unwrap().is_empty(),
            "no vector, no open cut"
        );
        let (whole, _) = size_limited_server(100_000, 100_000, true);
        let e2 = sized_embedder(whole);
        assert_eq!(
            embed_pending_episodes(&conn, &e2, 10, 8).unwrap(),
            Embedded { n: 1, cut: vec![] }
        );
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM event_log WHERE kind = ?1",
                params![EMBED_CUT_EVENT],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "a whole vector clears its cut record");

        // And a rebuild clears every record with the vectors they described.
        let (url, _) = size_limited_server(100, 100_000, true);
        conn.execute("DELETE FROM vec_episode", []).unwrap();
        embed_pending_episodes(&conn, &sized_embedder(url), 10, 8).unwrap();
        assert_eq!(outstanding_cuts(&conn).unwrap().len(), 1);
        rebuild_vec_tables(&conn, 4).unwrap();
        assert!(outstanding_cuts(&conn).unwrap().is_empty());
    }

    /// A shortened statement gets no vector — not its fragment's — and
    /// nothing is cached for it, so raising the server's batch size later
    /// gets a whole one.
    #[test]
    fn a_cut_candidate_vector_is_not_cached() {
        let conn = crate::db::open_memory().unwrap();
        let (url, seen) = size_limited_server(100, 100_000, true);
        let e = sized_embedder(url);
        let ids = [1, 2];
        let texts = vec!["a".repeat(80), "b".repeat(300)];
        let v = embed_candidates(&conn, &e, &ids, &texts, EmbedTask::Document).unwrap();
        assert_eq!(v.len(), 2);
        assert!(v[0].is_some(), "the whole one has its vector");
        assert!(v[1].is_none(), "the cut one has none, not a fragment's");
        let cached: i64 = conn
            .query_row("SELECT COUNT(*) FROM candidate_embedding", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cached, 1, "only the whole one is cached");
        let before = seen.lock().unwrap().len();
        embed_candidates(&conn, &e, &ids, &texts, EmbedTask::Document).unwrap();
        let asked: Vec<Vec<String>> = seen.lock().unwrap()[before..].to_vec();
        assert!(
            asked.iter().flatten().all(|t| t.starts_with('b')),
            "the cut one is asked again, the cached one is not: {asked:?}"
        );
    }

    /// A single input past the context is cut too — the same cure.
    #[test]
    fn a_single_input_past_the_context_is_cut_too() {
        let (url, _) = size_limited_server(100_000, 300, true);
        let e = sized_embedder(url);
        assert_eq!(
            e.embed(&["x".repeat(1000)], EmbedTask::Document)
                .unwrap()
                .len(),
            1
        );
    }

    /// Bounded: a server that keeps refusing gets MAX_CUTS more tries, then
    /// the refusal stands, naming the input and how far it was cut.
    #[test]
    fn cutting_is_bounded() {
        let (url, seen) = size_limited_server(0, 10_000, false);
        let e = sized_embedder(url);
        let err = e
            .embed(&["a".repeat(1000), "L".repeat(1000)], EmbedTask::Document)
            .unwrap_err()
            .to_string();
        assert!(err.contains("still refused"), "{err}");
        assert!(err.contains("input 1 of 2"), "{err}");
        // The first input is the one refused first: the batch, then that
        // input whole, then MAX_CUTS cuts.
        assert_eq!(seen.lock().unwrap().len(), 2 + MAX_CUTS);
    }

    /// Anything other than a size refusal is not retried at all.
    #[test]
    fn other_failures_are_not_cut() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = hits.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { return };
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 65536];
                let _ = conn.read(&mut buf);
                let body = r#"{"error":{"message":"failed to allocate buffer"}}"#;
                let _ = write!(
                    conn,
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let e = sized_embedder(format!("http://127.0.0.1:{port}"));
        assert!(e.embed(&["x".repeat(500)], EmbedTask::Document).is_err());
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn embed_meta_records_the_index_identity() {
        let conn = crate::db::open_memory().expect("memory db");
        set_embed_meta(&conn, "qwen3-embedding-0.6b", 1024, "retrieval-v1").unwrap();
        assert_eq!(
            get_embed_meta(&conn).unwrap(),
            Some(("qwen3-embedding-0.6b".into(), 1024, "retrieval-v1".into()))
        );
        // Overwrite, not append: there is one live index, not a history.
        set_embed_meta(&conn, "other", 768, "x").unwrap();
        assert_eq!(get_embed_meta(&conn).unwrap().unwrap().1, 768);
    }
}
