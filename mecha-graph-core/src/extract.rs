//! Tier 7 — LLM relation + commitment extraction (§6, §7). Runs LAST: it sees
//! only what tiers 1–6 left ambiguous, uses the closed predicate vocabulary,
//! and writes ONLY to `fact_candidate` — extraction proposes, promotion
//! disposes. Guardrails (§6):
//! - speaker direction is explicit ("I'll send you" vs "can you send me"
//!   inverts waiting_on, and inverting is worse than not extracting)
//! - commitments need a concrete object and a time reference
//! - dates are resolved at extraction time against episode.occurred_at
//!   ("by Friday" is unresolvable later once the anchor is gone)

use crate::error::{Error, Result};
use crate::fact::{self, ProposedFact};
use crate::graph;
use crate::llm::ChatClient;
use rusqlite::{params, Connection};
use serde::Deserialize;

// v2 (2026-08-14): owner name from the graph instead of hardcoded; durable
// vs moment typing discipline; known-entity hints; closing imperative at the
// end of the user turn. Bumping this re-queues every episode for gradual
// re-extraction, newest first — the dedup and previously-rejected guards are
// what make that safe.
pub const PROMPT_VERSION: i64 = 2;

const INPUT_CHAR_LIMIT: usize = 6000;
const MAX_TRANSCRIPT_WINDOWS: usize = 40;
const OVERLAP: usize = 2;

const TRANSCRIPT_RULES: &str = "The input is a transcript of spoken conversation captured by a wearable.
Most speaker labels are Unknown. Never attribute a statement to a named person unless the transcript itself names who said it.
Speech from media playing in the background (TV, podcasts, videos) is not evidence of anything.";

/// Per-answer grammar limit and budget per window before the episode cap.
/// The prompt has always said "few good facts
/// beat many weak ones", but prose is a suggestion to a small model: with no
/// cap, generation ran 15–25× the owner's review throughput and the queue
/// reached 9,395 pending — 4× every verdict ever given. When the model
/// over-produces anyway, the highest-confidence facts survive the cut.
pub const MAX_FACTS_PER_EPISODE: usize = 8;

/// Same ceiling for commitments — each accepted one materializes a task the
/// owner sees daily, so over-extraction is costlier here, not cheaper.
pub const MAX_COMMITMENTS_PER_EPISODE: usize = 4;

// Provisional episode ceilings for transcripts with multiple windows.
const MAX_TRANSCRIPT_FACTS: usize = 24;
const MAX_TRANSCRIPT_COMMITMENTS: usize = 12;

/// The entity types the prompt admits. Duplicated into the schema below so
/// the sampler enforces what the prose asks for — keep the two in step.
const ENTITY_TYPES: [&str; 11] = [
    "person", "place", "org", "project", "goal", "area", "task", "event", "topic", "artifact",
    "document",
];

/// The output shape, as a grammar rather than as a request.
///
/// `predicate` is the point: the closed vocabulary lives in the `predicate`
/// table, the prompt has always said "MUST be one of", and nothing downstream
/// checked — `propose_fact` stages whatever string arrives, so an out-of-vocab
/// predicate became a candidate no consumer could interpret. As an enum in the
/// schema it is unrepresentable instead.
///
/// Optional fields are spelled `["string", "null"]` and listed in `required`
/// rather than omitted: a nullable-but-present field compiles to a flat
/// grammar, where optional properties compile to a combinatorial one. serde
/// reads `null` into `Option::None` either way.
fn extraction_schema(predicates: &[String]) -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["entities", "facts", "commitments"],
        "properties": {
            "entities": { "type": "array", "items": {
                "type": "object",
                "additionalProperties": false,
                "required": ["name", "type", "identifier"],
                "properties": {
                    "name": { "type": "string" },
                    "type": { "type": "string", "enum": ENTITY_TYPES },
                    "identifier": { "type": ["string", "null"] }
                }
            }},
            "facts": { "type": "array", "maxItems": MAX_FACTS_PER_EPISODE, "items": {
                "type": "object",
                "additionalProperties": false,
                "required": ["subject", "predicate", "object", "object_value",
                             "statement", "confidence"],
                "properties": {
                    "subject": { "type": "string" },
                    "predicate": { "type": "string", "enum": predicates },
                    "object": { "type": ["string", "null"] },
                    "object_value": { "type": ["string", "null"] },
                    "statement": { "type": "string" },
                    "confidence": { "type": ["number", "null"] }
                }
            }},
            "commitments": { "type": "array", "maxItems": MAX_COMMITMENTS_PER_EPISODE, "items": {
                "type": "object",
                "additionalProperties": false,
                "required": ["who", "what", "when", "direction", "confidence"],
                "properties": {
                    "who": { "type": "string" },
                    "what": { "type": "string" },
                    "when": { "type": ["string", "null"] },
                    // Two values only. A model unsure of direction still has
                    // the out the prompt asks for — emit no commitment at all
                    // — because the *array* may be empty. Inverting is worse
                    // than not extracting (§6), and that stays true here.
                    "direction": { "type": "string",
                                   "enum": ["owed_by_me", "owed_to_me"] },
                    "confidence": { "type": ["number", "null"] }
                }
            }}
        }
    })
}

#[derive(Debug, Deserialize)]
struct Extraction {
    #[serde(default)]
    entities: Vec<ExtractedEntity>,
    #[serde(default)]
    facts: Vec<ExtractedFact>,
    #[serde(default)]
    commitments: Vec<ExtractedCommitment>,
}

#[derive(Debug, Deserialize)]
struct ExtractedEntity {
    name: String,
    #[serde(rename = "type")]
    entity_type: String,
    #[serde(default)]
    identifier: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ExtractedFact {
    subject: String,
    predicate: String,
    #[serde(default)]
    object: Option<String>,
    #[serde(default)]
    object_value: Option<String>,
    statement: String,
    #[serde(default)]
    confidence: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct ExtractedCommitment {
    who: String,
    what: String,
    #[serde(default)]
    when: Option<String>,
    direction: String, // owed_by_me | owed_to_me
    #[serde(default)]
    confidence: Option<f64>,
}

/// The closed vocabulary, read once per run. Feeds both the prose and the
/// grammar, so the two cannot drift apart.
fn predicates(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT name FROM predicate ORDER BY name")?;
    let names: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(names)
}

/// The vocabulary this run may extract: the closed set minus what the
/// ladder has gated for the `llm` proposer (review-on-use §3 — a class
/// below the precision floor stops being extracted AT ALL; the predicate
/// leaves the grammar, so the waste never happens). Returns the gate
/// report beside the survivors because a guard that acts silently is the
/// failure mode this repo keeps finding.
fn extraction_predicates(conn: &Connection) -> Result<(Vec<String>, Vec<String>)> {
    let mut names = predicates(conn)?;
    let gated: Vec<crate::ladder::GatedClass> = crate::ladder::gated_classes(conn, None)?
        .into_iter()
        .filter(|g| g.proposer == "llm")
        .collect();
    let mut report = Vec::new();
    for g in &gated {
        if let Some(i) = names.iter().position(|n| n == &g.predicate) {
            names.remove(i);
            report.push(format!("{} ({})", g.predicate, g.why));
        }
    }
    Ok((names, report))
}

fn system_prompt(conn: &Connection, predicates: &[String]) -> Result<String> {
    let predicates = predicates.to_vec();
    // The owner's name comes from the graph, never from this source file: a
    // hardcoded name is wrong for every other deployment and personal data
    // in a repo headed for the public.
    let narrator = match crate::graph::owner_node(conn)? {
        Some(n) => format!(
            "The narrator/\"you\" is {name} (the graph's owner) — when they are a \
             fact's subject, name them \"{name}\" exactly, never a pronoun.",
            name = n.name
        ),
        None => "The narrator/\"you\" is the user.".to_string(),
    };

    Ok(format!(
        r#"You extract structured knowledge from personal episode summaries (conversations, meetings, notes).

Return STRICT JSON: {{"entities": [...], "facts": [...], "commitments": [...]}}.

entities: [{{"name": str, "type": one of person|place|org|project|goal|area|task|event|topic|artifact|document, "identifier": email-or-null}}]
  Only entities you are CONFIDENT about. Skip generic references ("the child", "a colleague", "the team"). If unsure of the type, omit the entity entirely.

facts: [{{"subject": str, "predicate": str, "object": str-or-null, "object_value": str-or-null, "statement": one natural-language sentence, "confidence": 0..1}}]
  predicate MUST be one of: {preds}
  subject: a named person or concrete thing — never a pronoun, never "the team".
  A fact is DURABLE: still true next month, not just in this moment. A sentence
  anchored to one moment ("was doing X", "that day", "this morning") belongs to
  the episode record, not to a fact — skip it. Property predicates (has_role,
  is, has) name lasting properties only; one-time events take an event
  predicate (attended, presented, demonstrated) or are skipped.
  Only facts worth remembering (roles, relationships, preferences, decisions) — not play-by-play. Few good facts beat many weak ones. Return an empty list if nothing qualifies.

commitments: [{{"who": str, "what": str, "when": "YYYY-MM-DD"-or-null, "direction": "owed_by_me"|"owed_to_me", "confidence": 0..1}}]
  RULES:
  - "I'll send you X" (speaker=user) => owed_by_me. "Can you send me X" / "she'll send" => owed_to_me. Getting direction wrong is worse than not extracting — if unsure, SKIP.
  - Require a concrete deliverable AND a time reference. "We should grab lunch sometime" is NOT a commitment.
  - Resolve relative dates ("by Friday") against the episode date given in the input.

{narrator} Be conservative: precision beats recall."#,
        preds = predicates.join(", ")
    ))
}

/// The closing imperative for the user turn. With a long transcript a local
/// model keeps the instruction it read most recently, so the binding
/// output-shape command goes at the END of the input, not (only) in the
/// system prompt — the harness lesson that cost the most reruns.
const CLOSING_IMPERATIVE: &str = "\
Now return STRICT JSON exactly as specified: {\"entities\": [...], \
\"facts\": [...], \"commitments\": [...]}. Predicates from the allowed \
list only. Durable facts only — skip anything anchored to a single moment.";

#[derive(Debug, Default, serde::Serialize)]
pub struct ExtractReport {
    pub episodes: usize,
    pub transcript_episodes: usize,
    pub windows_sent: usize,
    pub windows_dropped: usize,
    pub mentions: usize,
    pub fact_candidates: usize,
    pub commitment_candidates: usize,
    pub errors: usize,
    /// Predicates this run refused to extract, with why — the ladder's
    /// generation gate (review-on-use §3). Reported, never silent.
    pub gated: Vec<String>,
}

impl ExtractReport {
    pub fn transcript_summary(&self) -> String {
        format!(
            "transcripts: {} episodes, {} windows sent, {} windows dropped",
            self.transcript_episodes, self.windows_sent, self.windows_dropped
        )
    }
}

/// The episodes the next extraction pass would take, newest first.
///
/// Split out of `extract_pending` so the eligibility rules are testable
/// without a model. Two clauses beyond the prompt-version bookkeeping:
///
/// - `occurred_at <= now`: a future calendar invite is not evidence of
///   anything yet — `rollup.rs` has excluded future episodes since day one
///   for the same reason, but extraction didn't, and `ORDER BY occurred_at
///   DESC` put *unheld meetings first in line* for the GPU every night.
///   Known caveat, shared with rollup's identical comparison: ics.rs keeps
///   TZID-zoned calendar times as naive local strings while
///   `datetime('now')` is UTC, so a calendar event crosses this boundary
///   hours early or late by the zone offset. The real fix is normalizing
///   to UTC at ingest; until then calendar is excluded from extraction by
///   default anyway, and an off-by-hours boundary on an *excluded* source
///   costs nothing.
/// - `exclude_sources`: some sources cannot contain a durable fact the
///   deterministic tiers didn't already take. A calendar body is a title
///   plus an attendee list `ics.rs` has already turned into facts; 65% of
///   the corpus is calendar events, and LLM-extracting them re-derives
///   tier-1 output as prose and queues it for human review.
fn pending_episodes(
    conn: &Connection,
    limit: usize,
    sources: Option<&[&str]>,
    exclude_sources: Option<&[&str]>,
) -> Result<Vec<Pending>> {
    let quote_list = |s: &[&str]| {
        s.iter()
            .map(|x| format!("'{}'", x.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",")
    };
    let source_clause = match sources {
        Some(s) if !s.is_empty() => format!("AND e.source IN ({})", quote_list(s)),
        _ => String::new(),
    };
    let exclude_clause = match exclude_sources {
        Some(s) if !s.is_empty() => format!("AND e.source NOT IN ({})", quote_list(s)),
        _ => String::new(),
    };
    let sql = format!(
        "{PENDING_SELECT}
         WHERE e.id NOT IN (SELECT episode_id FROM extract_state WHERE prompt_version >= ?1)
           AND e.occurred_at <= datetime('now')
           {source_clause}
           {exclude_clause}
         ORDER BY e.occurred_at DESC LIMIT ?2"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params![PROMPT_VERSION, limit as i64], Pending::from_row)?
        .collect::<std::result::Result<_, _>>()?;
    Ok(rows)
}

/// The commitment deliverables that block a re-file, normalized the same
/// way precheck normalizes statements — ONE identity function, because the
/// two tiers previously disagreed (`lower(trim())` here vs `normalize()`
/// there): "Send the pilot data." with a trailing period was a duplicate
/// to precheck but not to extract, so extract re-filed what precheck then
/// machine-rejected, every night.
///
/// A machine (`precheck:%`) reject does NOT block: precheck stale-rejects
/// a commitment from an old episode minutes after extraction, and if that
/// row then blocked forever, one machine decision would silently retire a
/// recurring obligation for life with no human verdict anywhere in the
/// chain. Pending, accepted, and human-rejected rows block; the machine's
/// own rejects are its business to re-make.
///
/// Built once per run (the per-commitment form was an unindexed full-table
/// scan inside the per-episode loop), and updated as the run stages.
pub(crate) fn commitment_block_set(conn: &Connection) -> Result<std::collections::HashSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT COALESCE(json_extract(payload, '$.what'), '') FROM fact_candidate
         WHERE json_extract(payload, '$.kind') = 'commitment'
           AND (status != 'rejected' OR COALESCE(reject_reason, '') NOT LIKE 'precheck:%')",
    )?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows
        .filter_map(|w| w.ok())
        .map(|w| crate::precheck::normalize(&w))
        .filter(|w| !w.is_empty())
        .collect())
}

/// Extract over episodes not yet processed at the current prompt version.
/// `sources`: restrict to these episode sources (None = all).
/// `exclude_sources`: skip these sources (None = none) — see
/// [`pending_episodes`] for why calendar is the intended tenant.
pub fn extract_pending(
    conn: &Connection,
    chat: &ChatClient,
    limit: usize,
    sources: Option<&[&str]>,
    exclude_sources: Option<&[&str]>,
) -> Result<ExtractReport> {
    extract_pending_gated(conn, chat, limit, sources, exclude_sources, &mut || {
        Ok(Box::new(()))
    })
}

/// [`extract_pending`], with `gate` called before each episode and what it
/// returns held until that episode is settled — a lease on a shared server,
/// say, which the caller knows about and this crate does not. Every request
/// the client makes follows the server's loaded model (`post_within`), so a
/// long run goes on with whatever model is loaded rather than the one it
/// began on, and records each episode under the model that extracted it.
pub fn extract_pending_gated(
    conn: &Connection,
    chat: &ChatClient,
    limit: usize,
    sources: Option<&[&str]>,
    exclude_sources: Option<&[&str]>,
    gate: &mut dyn FnMut() -> Result<Box<dyn std::any::Any>>,
) -> Result<ExtractReport> {
    let rows = pending_episodes(conn, limit, sources, exclude_sources)?;
    let mut committed = commitment_block_set(conn)?;

    let (vocab, gated) = extraction_predicates(conn)?;
    let system = system_prompt(conn, &vocab)?;
    let schema = extraction_schema(&vocab);
    let mut report = ExtractReport {
        gated,
        ..Default::default()
    };

    // Say what was done before stopping: what this batch staged is
    // committed, and a log reading only "failed" would understate it (as
    // summarize already guards; found on review of #22). Said for a gate
    // that stops the run too — an unreadable switch file after charged
    // episodes would otherwise report them nowhere (found on review of #24).
    // **scripts/nightly.sh parses this line** for its ALERTS count — reword
    // it and change the sed there with it, or charges read as a clean night.
    let stopping = |report: &ExtractReport| {
        eprintln!(
            "extract: stopping — {} episode(s) tried, {} charged as their own failure, \
             {} fact and {} commitment candidate(s) staged before the stop",
            report.episodes, report.errors, report.fact_candidates, report.commitment_candidates
        );
        eprintln!("{}", report.transcript_summary());
    };
    for episode in rows {
        let _lease = match gate() {
            Ok(lease) => lease,
            Err(e) => {
                stopping(&report);
                return Err(e);
            }
        };
        if let Err(e) = extract_settled(
            conn,
            chat,
            &system,
            &schema,
            &episode,
            &mut committed,
            &mut report,
        ) {
            stopping(&report);
            return Err(e);
        }
    }
    Ok(report)
}

/// Re-extract ONE episode regardless of prompt-version state — the targeted
/// re-run for a fixed prompt, a corrected episode, or an evidence-only gap
/// probing surfaced. Safe to repeat: the precheck dedup tiers absorb
/// candidates duplicating live facts or the queue, and the
/// previously-rejected guard stops a re-extraction from resurrecting a
/// claim the owner already said no to.
pub fn reextract_episode(
    conn: &Connection,
    chat: &ChatClient,
    episode: &str,
) -> Result<ExtractReport> {
    use rusqlite::OptionalExtension;
    let episode = conn
        .query_row(
            &format!("{PENDING_SELECT} WHERE e.uid = ?1 OR CAST(e.id AS TEXT) = ?1"),
            params![episode],
            Pending::from_row,
        )
        .optional()?
        .ok_or_else(|| Error::Other(format!("no episode matching '{episode}'")))?;
    conn.execute(
        "DELETE FROM extract_state WHERE episode_id = ?1",
        params![episode.id],
    )?;
    let (vocab, gated) = extraction_predicates(conn)?;
    let system = system_prompt(conn, &vocab)?;
    let schema = extraction_schema(&vocab);
    let mut report = ExtractReport {
        gated,
        ..Default::default()
    };
    let mut committed = commitment_block_set(conn)?;
    // Settled as a batch's episode is: a targeted re-run while the server is
    // down must not mark the episode it was run to recover.
    extract_settled(
        conn,
        chat,
        &system,
        &schema,
        &episode,
        &mut committed,
        &mut report,
    )?;
    Ok(report)
}

const PENDING_SELECT: &str = "SELECT e.id, e.body, e.occurred_at,
    EXISTS(SELECT 1 FROM episode_utterance u WHERE u.episode_id=e.id), e.uid, e.content_hash
    FROM episode e";

struct Pending {
    id: i64,
    body: String,
    occurred_at: String,
    has_utterances: bool,
    uid: String,
    content_hash: String,
}

impl Pending {
    fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            body: row.get(1)?,
            occurred_at: row.get(2)?,
            has_utterances: row.get(3)?,
            uid: row.get(4)?,
            content_hash: row.get(5)?,
        })
    }

    // A long batch can outlive a redaction or a successful transcript retry.
    // Never file candidates against a reused rowid or settle the old summary
    // over the retry's freshly cleared extract_state.
    fn write_if_current(
        &self,
        conn: &Connection,
        write: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        crate::redact::in_savepoint(conn, "extract_episode", || {
            let current: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM episode WHERE id=?1 AND uid=?2 AND content_hash=?3
                   AND EXISTS(SELECT 1 FROM episode_utterance WHERE episode_id=?1)=?4)",
                params![self.id, self.uid, self.content_hash, self.has_utterances],
                |r| r.get(0),
            )?;
            if current {
                write()?;
            } else {
                eprintln!(
                    "extract: episode {} changed or was deleted, discarding response",
                    self.id
                );
            }
            Ok(())
        })
    }
}

fn transcript_line(offset: f64, speaker: Option<&str>, text: &str) -> String {
    let s = offset as u64;
    let time = if s < 3600 {
        format!("{:02}:{:02}", s / 60, s % 60)
    } else {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    };
    let speaker = speaker
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Unknown");
    format!("[{time}] {speaker}: {}", text.trim())
        .replace(['\r', '\n'], " ")
        .chars()
        .take(INPUT_CHAR_LIMIT)
        .collect()
}

/// Greedily fit whole lines, including the separating newlines. A single
/// oversized utterance is clipped for the model only. Reduce overlap when
/// necessary to fit at least one new utterance in every window.
fn transcript_windows(conn: &Connection, id: i64) -> Result<(Vec<String>, usize)> {
    let mut stmt = conn.prepare_cached(
        "SELECT offset_s, speaker, text FROM episode_utterance WHERE episode_id=?1 ORDER BY seq",
    )?;
    let lines = stmt
        .query_map([id], |r| {
            Ok(transcript_line(
                r.get::<_, Option<f64>>(0)?.unwrap_or_default(),
                r.get::<_, Option<String>>(1)?.as_deref(),
                &r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let sizes: Vec<_> = lines.iter().map(|s| s.chars().count()).collect();
    let mut windows = Vec::new();
    let mut dropped = 0;
    let mut start = 0;
    let mut end = 0;
    while end < lines.len() {
        // Reserve room for the first new line before adding any overlap.
        let mut used = sizes[end];
        let earliest = start.max(end.saturating_sub(OVERLAP));
        start = end;
        while start > earliest && used + 1 + sizes[start - 1] <= INPUT_CHAR_LIMIT {
            start -= 1;
            used += 1 + sizes[start];
        }
        end += 1;
        while end < lines.len() && used + 1 + sizes[end] <= INPUT_CHAR_LIMIT {
            used += 1 + sizes[end];
            end += 1;
        }
        if windows.len() < MAX_TRANSCRIPT_WINDOWS {
            windows.push(lines[start..end].join("\n"));
        } else {
            dropped += 1;
        }
    }
    Ok((windows, dropped))
}

/// Extract one episode, and settle who a failure belongs to by asking the
/// server rather than reading the error.
///
/// - A failure the server also fails the canary on is the server's or the
///   request's (`400 model 'llama-server' not found` on every request,
///   2026-09-27): the run stops with `Err`, this episode and every later one
///   unmarked and pending.
/// - A failure while the canary answers is the episode's (poison input):
///   marked attempted, so one bad episode cannot wedge every night —
///   however many bad episodes sit together, and however alike their
///   errors read.
/// - No answer — a timeout, or a 5xx or dropped connection that outlasted
///   the client's retries — gets one more try once the canary answers,
///   because a link or server that failed mid-request and has since
///   recovered looks the same as an input that fails; charging the episode
///   for it would lose it on one blip. A 5xx can be the input's own
///   (llama.cpp 500s on a prompt it cannot tokenize or fit), so it is
///   settled by the canary too, never by its status alone — or that one
///   episode would stop every night at the same place (found on review
///   of #22).
fn extract_settled(
    conn: &Connection,
    chat: &ChatClient,
    system: &str,
    schema: &serde_json::Value,
    episode: &Pending,
    committed: &mut std::collections::HashSet<String>,
    report: &mut ExtractReport,
) -> Result<()> {
    report.episodes += 1;
    let episode_id = episode.id;
    let transcript_system;
    let (system, inputs) = if episode.has_utterances {
        report.transcript_episodes += 1;
        let (windows, dropped) = transcript_windows(conn, episode_id)?;
        report.windows_dropped += dropped;
        transcript_system = format!("{system}\n\n{TRANSCRIPT_RULES}");
        (transcript_system.as_str(), windows)
    } else {
        (
            system,
            vec![episode.body.chars().take(INPUT_CHAR_LIMIT).collect()],
        )
    };

    // Entities the deterministic alias scan already linked: anchoring
    // the model to canonical names is what keeps subjects resolvable —
    // the queue's unresolvable-subject majority came from spellings the
    // graph didn't know.
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT n.name FROM mention m JOIN nodes n ON n.id = m.node_id
         WHERE m.episode_id = ?1 ORDER BY n.name LIMIT 12",
    )?;
    let known: Vec<String> = stmt
        .query_map(params![episode_id], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let hints = if known.is_empty() {
        String::new()
    } else {
        format!(
            "Known entities in this episode (use these exact names): {}\n",
            known.join(", ")
        )
    };
    let mut answers = Vec::with_capacity(inputs.len());
    for input in inputs {
        let user = format!(
            "Episode date: {}\n{hints}\n{input}\n\n{CLOSING_IMPERATIVE}",
            episode.occurred_at
        );
        let mut call = |backoff| -> Result<Extraction> {
            if episode.has_utterances {
                report.windows_sent += 1;
            }
            let answer = if backoff {
                chat.complete_schema(system, &user, "extraction", schema.clone())
            } else {
                chat.complete_schema_once(system, &user, "extraction", schema.clone())
            };
            answer
                .and_then(|v| serde_json::from_value(v).map_err(|e| Error::Parse(e.to_string())))
                .inspect_err(|e| eprintln!("extract: episode {episode_id}: {e}"))
        };
        let mut answer = call(true);
        if let Err(e @ (Error::Timeout(_) | Error::Transport(_))) = &answer {
            server_answers(chat, system, schema, episode.id, e)?;
            eprintln!(
                "extract: episode {}: the server answers the same request with an empty input, \
                 so the episode gets one more try",
                episode.id
            );
            // Keep successful windows in memory and retry only the failed request.
            answer = call(false);
        }
        match answer {
            Ok(parsed) => answers.push(parsed),
            Err(e) => {
                // Read before the canary, which may follow the router to a different model.
                let tried = chat.model();
                // A fault the answer names as the server's setup stops the run —
                // every later long episode would fail the same way — but this one
                // episode is charged, with why: left unmarked it would stop the run
                // at the same place every night and nothing older would ever be
                // reached (found on review of #22). One per night at most, listed by
                // `extract --charged`, re-run with `--episode` once the server is fixed.
                let stop = matches!(e, Error::Server(_));
                if !stop {
                    server_answers(chat, system, schema, episode.id, &e)?;
                }
                episode.write_if_current(conn, || {
                    mark_attempted(conn, episode.id, &tried, &e)?;
                    report.errors += 1;
                    Ok(())
                })?;
                return if stop { Err(e) } else { Ok(()) };
            }
        }
    }
    // No writes, including mention resolution and the commitment guard,
    // until every window has a usable answer.
    episode.write_if_current(conn, || {
        extract_episode(conn, episode, &chat.model(), answers, committed, report)
    })
}

/// `Ok` when the server answers the canary — this run's own system prompt
/// and schema, with an empty input; the stopping error when not.
fn server_answers(
    chat: &ChatClient,
    system: &str,
    schema: &serde_json::Value,
    episode_id: i64,
    failure: &Error,
) -> Result<()> {
    chat.canary(
        system,
        ChatClient::schema_format("extraction", schema.clone()),
    )
    .map_err(|canary| {
        Error::Other(format!(
            "extract: episode {episode_id} failed ({failure}) and the same request with an \
                 empty input then failed too ({canary}) — the server or the request is at \
                 fault, not the episode, so the run stops with it and every later episode \
                 unmarked and pending"
        ))
    })
}

/// Stage one confidence-ranked set of candidates for the whole episode.
fn extract_episode(
    conn: &Connection,
    episode: &Pending,
    model: &str,
    answers: Vec<Extraction>,
    committed: &mut std::collections::HashSet<String>,
    report: &mut ExtractReport,
) -> Result<()> {
    let episode_id = episode.id;
    let mut created = 0i64;
    let windows = answers.len();
    let fact_limit = (windows * MAX_FACTS_PER_EPISODE).min(MAX_TRANSCRIPT_FACTS);
    let commitment_limit = (windows * MAX_COMMITMENTS_PER_EPISODE).min(MAX_TRANSCRIPT_COMMITMENTS);
    for parsed in &answers {
        // Entities: mention when they resolve to an existing node; create only
        // when a deterministic identifier (email) is present. LLMs must not
        // invent nodes (§4.2).
        for ent in &parsed.entities {
            let resolved = graph::resolve_entity(conn, &ent.name)?;
            match resolved {
                Some(node) => {
                    crate::episode::add_mention(conn, episode_id, &node.id, "llm", 0.7)?;
                    report.mentions += 1;
                }
                None => {
                    if ent.entity_type == "person" {
                        if let Some(email) = ent.identifier.as_deref().filter(|i| i.contains('@')) {
                            let node =
                                graph::get_or_create_person(conn, Some(email), &ent.name, "llm")?;
                            crate::episode::add_mention(conn, episode_id, &node.id, "llm", 0.9)?;
                            report.mentions += 1;
                        }
                    }
                }
            }
        }
    }
    // Rank before deduplication so the strongest version from overlapping
    // windows survives. Keep the original single-answer order and cap rules.
    let mut facts: Vec<_> = answers.iter().flat_map(|a| &a.facts).collect();
    if windows > 1 || facts.len() > fact_limit {
        facts.sort_by(|a, b| {
            b.confidence
                .unwrap_or(0.5)
                .partial_cmp(&a.confidence.unwrap_or(0.5))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    if windows > 1 {
        use crate::precheck::normalize;
        let mut seen = std::collections::HashSet::new();
        facts.retain(|f| {
            let object = f
                .object
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or(f.object_value.as_deref().filter(|s| !s.trim().is_empty()))
                .unwrap_or(&f.statement);
            seen.insert((
                normalize(&f.subject),
                normalize(&f.predicate),
                normalize(object),
            ))
        });
    }
    for f in facts.into_iter().take(fact_limit) {
        if f.subject.trim().is_empty() || f.statement.trim().is_empty() {
            continue;
        }
        let proposed = ProposedFact {
            subject: f.subject.clone(),
            predicate: f.predicate.clone(),
            object: f.object.clone(),
            object_value: f.object_value.clone(),
            statement: f.statement.clone(),
            valid_from: Some(episode.occurred_at.clone()),
            confidence: f.confidence,
            tags: None,
            ..Default::default()
        };
        fact::propose_fact(conn, &proposed, "llm", Some(episode_id))?;
        report.fact_candidates += 1;
        created += 1;
    }

    // Commitments → staged with kind marker; acceptance materializes a
    // Task. Validity is checked BEFORE the cap and the cap is
    // confidence-ranked, mirroring the facts path above — a `take(N)`
    // over the raw list let N junk entries consume the cap and drop a
    // real commitment listed fifth.
    let mut commitments: Vec<_> = answers
        .iter()
        .flat_map(|a| &a.commitments)
        .filter(|c| {
            !c.what.trim().is_empty()
                // unknown direction: skip, don't guess (§6)
                && matches!(c.direction.as_str(), "owed_by_me" | "owed_to_me")
        })
        .collect();
    if windows > 1 || commitments.len() > commitment_limit {
        commitments.sort_by(|a, b| {
            b.confidence
                .unwrap_or(0.5)
                .partial_cmp(&a.confidence.unwrap_or(0.5))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    // Preserve the single-answer cap before the historical block check.
    // For transcripts, duplicates must not consume the remaining budget.
    if windows == 1 {
        commitments.truncate(commitment_limit);
    }
    let distinct = commitments.into_iter().filter(|c| {
        // Pending, accepted and human-rejected deliverables block a re-file.
        // See `commitment_block_set` for why machine rejects do not.
        let what = crate::precheck::normalize(&c.what);
        what.is_empty() || committed.insert(what)
    });
    for c in distinct.take(commitment_limit) {
        let payload = serde_json::json!({
            "kind": "commitment",
            "who": c.who,
            "what": c.what,
            "when": c.when,
            "direction": c.direction,
            "confidence": c.confidence.unwrap_or(0.6),
        });
        conn.execute(
            "INSERT INTO fact_candidate (payload, proposed_by, episode_id, confidence)
             VALUES (?1, 'llm:commitment', ?2, ?3)",
            params![payload.to_string(), episode_id, c.confidence.unwrap_or(0.6)],
        )?;
        report.commitment_candidates += 1;
        created += 1;
    }
    conn.execute(
        "INSERT OR REPLACE INTO extract_state
                 (episode_id, model, prompt_version, candidates_created, failure, reason_recorded)
             VALUES (?1, ?2, ?3, ?4, NULL, 1)",
        params![episode_id, model, PROMPT_VERSION, created],
    )?;
    Ok(())
}

/// Record an episode as tried and charged with its own failure, so one
/// poison episode cannot wedge every batch; bumping PROMPT_VERSION retries
/// them all, and [`charged_episodes`] lists them with why.
fn mark_attempted(conn: &Connection, episode_id: i64, model: &str, failure: &Error) -> Result<()> {
    let why: String = failure.to_string().chars().take(500).collect();
    conn.execute(
        "INSERT OR REPLACE INTO extract_state
             (episode_id, model, prompt_version, candidates_created, failure, reason_recorded)
         VALUES (?1, ?2, ?3, 0, ?4, 1)",
        params![episode_id, model, PROMPT_VERSION, why],
    )?;
    Ok(())
}

/// Episodes marked attempted at the current prompt version with nothing
/// extracted and no recorded reason, from writers that did not record one
/// (`reason_recorded = 0`, V027): those cannot say whether the episode was
/// charged or simply held nothing. Unknown, not clean. Read off the row, not
/// inferred from a sibling table that does not survive a copy (found on
/// review of mecha-graph#23).
pub fn unexplained_marks(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM extract_state
         WHERE failure IS NULL AND candidates_created = 0 AND prompt_version >= ?1
           AND reason_recorded = 0",
        params![PROMPT_VERSION],
        |r| r.get(0),
    )?)
}

/// Episodes charged as their own failure at the current prompt version:
/// `(uid, occurred_at, failure)`, newest first — what `extract --episode`
/// re-runs one at a time.
pub fn charged_episodes(conn: &Connection) -> Result<Vec<(String, String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT e.uid, e.occurred_at, s.failure FROM extract_state s
         JOIN episode e ON e.id = s.episode_id
         WHERE s.failure IS NOT NULL AND s.prompt_version >= ?1
         ORDER BY e.occurred_at DESC",
    )?;
    let rows = stmt
        .query_map(params![PROMPT_VERSION], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(rows)
}

/// Whether a pending candidate is a commitment, which [`accept_commitment`]
/// takes, or a plain fact. A caller asks this first, so a commitment whose
/// accept fails is reported as that failure and never retried as a fact,
/// where it fails again for a reason that names the wrong path. `false` for
/// an id that is not pending or a payload that does not parse: the fact
/// path's own refusal is the one to show then.
pub fn is_commitment(conn: &Connection, candidate_id: i64) -> Result<bool> {
    use rusqlite::OptionalExtension;
    let payload: Option<String> = conn
        .query_row(
            "SELECT payload FROM fact_candidate WHERE id = ?1 AND status = 'proposed'",
            params![candidate_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(payload
        .and_then(|p| serde_json::from_str::<serde_json::Value>(&p).ok())
        .is_some_and(|p| p.get("kind").and_then(|k| k.as_str()) == Some("commitment")))
}

/// Accept a commitment candidate: materialize Task node + task_detail +
/// waiting_on/originated_in facts (§6's payoff graph shape).
///
/// **All of it or none of it.** The node, the board row, its log line, the
/// facts and the candidate's verdict are one savepoint. Without it a write
/// that failed part-way left a task on the board whose candidate was still
/// pending, and a caller that then accepted the candidate as a plain fact
/// reported success over it.
pub fn accept_commitment(conn: &Connection, candidate_id: i64) -> Result<String> {
    conn.execute_batch("SAVEPOINT accept_commitment")?;
    match accept_commitment_writes(conn, candidate_id) {
        Ok(task_id) => {
            conn.execute_batch("RELEASE accept_commitment")?;
            Ok(task_id)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO accept_commitment; RELEASE accept_commitment");
            Err(e)
        }
    }
}

fn accept_commitment_writes(conn: &Connection, candidate_id: i64) -> Result<String> {
    use rusqlite::OptionalExtension;
    let row: Option<(String, Option<i64>)> = conn
        .query_row(
            "SELECT payload, episode_id FROM fact_candidate
             WHERE id = ?1 AND status = 'proposed'",
            params![candidate_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((payload, episode_id)) = row else {
        return Err(Error::Other(format!("no pending candidate {candidate_id}")));
    };
    let p: serde_json::Value = serde_json::from_str(&payload)?;
    if p.get("kind").and_then(|k| k.as_str()) != Some("commitment") {
        return Err(Error::Other(
            "not a commitment candidate — use mecha-graph accept".into(),
        ));
    }

    let what = p["what"].as_str().unwrap_or("(unnamed)");
    let who = p["who"].as_str().unwrap_or("");
    let direction = p["direction"].as_str().unwrap_or("owed_by_me");
    let owed_to_me = direction == "owed_to_me";

    // **A model's `when` is text until it parses.** This went in raw, and it
    // reaches three date columns — `task_detail.due_at` below, and the
    // `valid_from` of both facts asserted further down. A model that answered
    // the literal string "null" put that in all three: it sorts as a date,
    // never comes out overdue, and silently joins the wrong side of every
    // bi-temporal `--as-of` query. One row on this graph, which is exactly
    // how long a bug like this stays invisible.
    //
    // Unparseable degrades to None rather than failing the accept: the
    // commitment is real even when its date is noise, and refusing to accept
    // it would leave a genuine obligation stuck in the queue over a word.
    // Nothing is lost — the candidate payload keeps the raw `when` verbatim.
    //
    // Caveat worth knowing: `parse_due` resolves 'tomorrow' and '+3d'
    // against *now*, not against the episode the commitment came from, so a
    // relative date accepted late lands late. Still strictly better than
    // storing the word, and it keeps one date parser rather than two.
    // Reported, not merely swallowed. `.ok().flatten()` alone made "the model
    // gave no date" and "the model gave something unreadable" identical to
    // every caller, and the accept returns only a task id, so the drop was
    // invisible at the surface as well as in the row.
    let when_raw = p["when"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let mut dropped_when: Option<String> = None;
    let due_owned = match when_raw {
        Some(raw) => match crate::gtd::parse_due(raw) {
            Ok(parsed) => parsed,
            Err(e) => {
                // **Recorded on the task, not printed.** This used to go to
                // stderr, which the TUI's alternate screen swallows — and the
                // TUI is where commitments are accepted, since they are held
                // out of bulk auto-accept on purpose. A warning only the
                // surface that never sees it receives is not a warning.
                //
                // The property rides on the task node beside `session` and
                // `captured_from`, so it reaches every reader of the task
                // rather than whoever happened to be watching a stream.
                dropped_when = Some(format!("{raw} ({e})"));
                None
            }
        },
        None => None,
    };
    /// **A due date is not a valid time, and this function used to pass one
    /// as the other.**
    ///
    /// `when` says when the work is *owed*. `valid_from` says when the belief
    /// became *true in the world* — and "X is waiting on Nadia" became true
    /// when the commitment was made, which is the episode's `occurred_at`,
    /// not the deadline. The same file gets this right 130 lines up, where
    /// ordinary extracted facts take `valid_from: Some(occurred_at)`.
    ///
    /// The consequence was not cosmetic. `facts_as_of` filters
    /// `valid_from <= as_of`, so a commitment accepted in September and due
    /// in December wrote a belief that no as-of query would answer until
    /// December — the obligation was invisible for exactly the months during
    /// which somebody might have wanted to be reminded of it. A deadline in
    /// the past had the mirror problem, back-dating the belief to before
    /// anyone held it.
    ///
    /// Two dates, two columns, and nothing reads across: `due_at` is the
    /// deadline, `valid_from` is when the claim started holding.
    fn commitment_valid_from(conn: &Connection, episode_id: Option<i64>) -> Result<Option<String>> {
        match episode_id {
            Some(eid) => Ok(conn
                .query_row(
                    "SELECT occurred_at FROM episode WHERE id = ?1",
                    params![eid],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()),
            // No episode to date it from. `assert_fact` records `ingested_at`
            // regardless, so system time is not lost — this only declines to
            // invent a valid time, which is the honest answer rather than
            // borrowing the deadline because it happens to be a date.
            None => Ok(None),
        }
    }
    let valid_from_owned = commitment_valid_from(conn, episode_id)?;

    let due = due_owned.as_deref();
    let valid_from = valid_from_owned.as_deref();

    let task_id = format!("task-{}", uuid_suffix());
    let mut task = graph::Node::new(&task_id, "task", what);
    task.source = "llm:commitment".into();
    graph::upsert_node(conn, &task)?;
    if let Some(raw) = &dropped_when {
        conn.execute(
            "UPDATE nodes SET properties = json_set(
                 COALESCE(properties, '{}'), '$.unreadable_when', ?2)
              WHERE id = ?1",
            params![task_id, raw],
        )?;
    }
    conn.execute(
        "INSERT INTO task_detail (node_id, status, task_type, due_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            task_id,
            if owed_to_me { "waiting" } else { "next" },
            if owed_to_me { "waiting" } else { "action" },
            due
        ],
    )?;
    crate::gtd::record_task_created(
        conn,
        &task_id,
        if owed_to_me { "waiting" } else { "next" },
        &crate::gtd::Who::through("extract"),
    )?;

    // waiting_on → Person is what makes this a graph, not a list (§4.4).
    if owed_to_me && !who.is_empty() && who.to_lowercase() != "me" {
        if let Some(person) = graph::resolve_entity(conn, who)? {
            fact::assert_fact(
                conn,
                &task_id,
                "waiting_on",
                Some(&person.id),
                None,
                &format!("\"{what}\" is waiting on {}", person.name),
                episode_id,
                valid_from,
                0.8,
                "llm:commitment",
            )?;
        }
    }
    if let Some(ep_id) = episode_id {
        let ep_uid: String = conn.query_row(
            "SELECT uid FROM episode WHERE id = ?1",
            params![ep_id],
            |r| r.get(0),
        )?;
        fact::assert_fact(
            conn,
            &task_id,
            "originated_in",
            None,
            Some(&ep_uid),
            &format!("Task \"{what}\" originated in episode {ep_uid}"),
            Some(ep_id),
            valid_from,
            0.9,
            "llm:commitment",
        )?;
    }

    conn.execute(
        "UPDATE fact_candidate SET status = 'accepted', reviewed_at = datetime('now'),
                reviewed_by = 'user'
         WHERE id = ?1",
        params![candidate_id],
    )?;
    Ok(task_id)
}

fn uuid_suffix() -> String {
    uuid::Uuid::new_v4().to_string()[..8].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::db::open_memory;
    use crate::llm::test_http::{answer, dead_server, hung_server, stub, HANG};

    fn stub_all(code: u16, body: &str, n: usize) -> String {
        stub((0..n).map(|_| (code, body.to_string())).collect())
    }
    use crate::graph::{get_or_create_person, upsert_node, Node};

    #[test]
    fn extracted_project_mentions_never_list_or_edit_projects() {
        use crate::projects;
        let conn = open_memory().unwrap();
        for name in ["Brass moth", "Cloud axle"] {
            upsert_node(&conn, &Node::new(name, "project", name)).unwrap();
        }
        projects::adopt(&conn, "Brass moth").unwrap();
        let expected = projects::set_layout(&conn, "Brass moth", "checklist").unwrap();
        episodes(&conn, 1);
        let episode = pending_episodes(&conn, 1, None, None)
            .unwrap()
            .pop()
            .unwrap();
        let answer = serde_json::from_value(serde_json::json!({"entities":[
            {"name":"Brass moth","type":"project","rank":42,"layout":"list"},
            {"name":"Cloud axle","type":"project","listed_at":"now"},
            {"name":"Tinsel cork","type":"project"}
        ]}))
        .unwrap();
        let mut report = ExtractReport::default();
        extract_episode(
            &conn,
            &episode,
            "stub",
            vec![answer],
            &mut Default::default(),
            &mut report,
        )
        .unwrap();
        assert_eq!(report.mentions, 2);
        assert_eq!(projects::list(&conn).unwrap(), [expected]);
        assert_eq!(
            conn.query_row("SELECT count(*) FROM project_detail", [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn the_prompt_names_the_owner_from_the_graph_not_the_source() {
        let conn = open_memory().unwrap();
        // No owner set: neutral narrator, and no personal name baked in.
        let vocab = predicates(&conn).unwrap();
        let p = system_prompt(&conn, &vocab).unwrap();
        assert!(p.contains("the user"));
        assert!(
            !p.contains("Ada"),
            "a name in the prompt must come from the graph"
        );

        upsert_node(&conn, &Node::new("person-o", "person", "Ada Lovelace")).unwrap();
        crate::graph::set_owner(&conn, "person-o").unwrap();
        let p = system_prompt(&conn, &vocab).unwrap();
        assert!(p.contains("Ada Lovelace"));
        // Durable-vs-moment typing discipline rides in the same prompt.
        assert!(p.contains("DURABLE"));
    }

    /// A gated class's predicate leaves both the vocabulary and the run's
    /// report says so — the gate is structural (out of the grammar), not
    /// advisory prose.
    #[test]
    fn a_gated_predicate_leaves_the_extraction_vocabulary() {
        let conn = open_memory().unwrap();
        for _ in 0..24 {
            conn.execute(
                "INSERT INTO fact_candidate (payload, proposed_by, status, reviewed_by, reviewed_at)
                 VALUES (json_object('predicate','has_role','subject','x','statement','s'),
                         'llm', 'rejected', 'user', datetime('now'))",
                [],
            )
            .unwrap();
        }
        let (vocab, gated) = extraction_predicates(&conn).unwrap();
        assert!(!vocab.iter().any(|p| p == "has_role"));
        assert_eq!(gated.len(), 1);
        assert!(gated[0].starts_with("has_role ("));
        // The rest of the vocabulary is untouched.
        assert!(vocab.iter().any(|p| p == "works_at"));
    }

    #[test]
    fn test_accept_commitment_materializes_task() {
        let conn = open_memory().unwrap();
        get_or_create_person(&conn, Some("nadia@example.edu"), "Nadia", "t").unwrap();
        let (ep_id, _) = crate::episode::upsert_episode(
            &conn,
            &crate::episode::Episode {
                id: 0,
                uid: String::new(),
                source: "bee.conversation".into(),
                source_id: "c1".into(),
                source_ref: None,
                body: "Nadia said she'll send the pilot data by Friday".into(),
                occurred_at: "2026-08-01 10:00:00".into(),
                occurred_end: None,
                ingested_at: String::new(),
                lat: None,
                lon: None,
                location: None,
                sensitivity: "private".into(),
                scope_id: None,
                meta: None,
                raw: None,
                utterances: None,
            },
        )
        .unwrap();

        conn.execute(
            "INSERT INTO fact_candidate (payload, proposed_by, episode_id, confidence)
             VALUES (?1, 'llm:commitment', ?2, 0.8)",
            params![
                serde_json::json!({
                    "kind": "commitment", "who": "Nadia", "what": "send pilot data",
                    "when": "2026-08-07", "direction": "owed_to_me", "confidence": 0.8
                })
                .to_string(),
                ep_id
            ],
        )
        .unwrap();

        let task_id = accept_commitment(&conn, 1).unwrap();

        // Task detail: waiting, due Friday.
        let (status, due): (String, Option<String>) = conn
            .query_row(
                "SELECT status, due_at FROM task_detail WHERE node_id = ?1",
                params![task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "waiting");
        assert_eq!(due.as_deref(), Some("2026-08-07"));

        // waiting_on Nadia + originated_in episode.
        let facts = fact::facts_for_node(&conn, &task_id, 10, crate::trust::Quotes::Omit).unwrap();
        assert!(facts.iter().any(|f| f.predicate == "waiting_on"));
        assert!(facts.iter().any(|f| f.predicate == "originated_in"));
    }

    /// An accept that fails part-way leaves nothing: no task, no board row
    /// and a candidate still pending. Here the failing write is the task's
    /// log line, the last thing added to this path.
    #[test]
    fn an_accept_that_cannot_log_the_task_leaves_no_task_behind() {
        let conn = open_memory().unwrap();
        insert_commitment(&conn, "send pilot data", "proposed", None);
        conn.execute_batch(
            "CREATE TRIGGER no_log BEFORE INSERT ON task_event BEGIN
                 SELECT RAISE(ABORT, 'the log is closed');
             END;",
        )
        .unwrap();
        assert!(accept_commitment(&conn, 1).is_err());
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(count("SELECT COUNT(*) FROM task_detail"), 0);
        assert_eq!(
            count("SELECT COUNT(*) FROM nodes WHERE node_type = 'task'"),
            0
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM fact_candidate WHERE status = 'proposed'"),
            1
        );

        // The caller's question, so the failure above is shown as itself.
        assert!(is_commitment(&conn, 1).unwrap());
        assert!(!is_commitment(&conn, 99).unwrap(), "no such candidate");

        conn.execute_batch("DROP TRIGGER no_log").unwrap();
        let task_id = accept_commitment(&conn, 1).unwrap();
        assert!(
            !is_commitment(&conn, 1).unwrap(),
            "accepted, so not pending"
        );
        let events = crate::gtd::task_events(&conn, Some(&task_id)).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, crate::gtd::EVENT_CREATED);
        assert_eq!(events[0].to, "waiting");
        assert_eq!(events[0].surface.as_deref(), Some("extract"));
    }

    fn plain_episode(source: &str, sid: &str, at: &str) -> crate::episode::Episode {
        crate::episode::Episode {
            id: 0,
            uid: String::new(),
            source: source.into(),
            source_id: sid.into(),
            source_ref: None,
            body: format!("episode {sid}"),
            occurred_at: at.into(),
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
        }
    }

    #[test]
    fn extraction_skips_future_episodes_and_excluded_sources() {
        let conn = open_memory().unwrap();
        crate::episode::upsert_episode(
            &conn,
            &plain_episode("slack.thread", "past", "2026-01-05 10:00:00"),
        )
        .unwrap();
        crate::episode::upsert_episode(
            &conn,
            &plain_episode("calendar.event", "cal", "2026-01-06 10:00:00"),
        )
        .unwrap();
        // A meeting that hasn't happened is not evidence of anything yet —
        // and DESC ordering used to put it FIRST in line.
        crate::episode::upsert_episode(
            &conn,
            &plain_episode("calendar.event", "future", "2999-01-01 10:00:00"),
        )
        .unwrap();

        let all = pending_episodes(&conn, 10, None, None).unwrap();
        assert_eq!(all.len(), 2, "the future episode must not be eligible");
        assert!(all.iter().all(|r| r.occurred_at.as_str() < "2999"));

        let filtered = pending_episodes(&conn, 10, None, Some(&["calendar.event"])).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].occurred_at, "2026-01-05 10:00:00");
    }

    fn insert_commitment(conn: &Connection, what: &str, status: &str, reason: Option<&str>) {
        conn.execute(
            "INSERT INTO fact_candidate (payload, proposed_by, status, reject_reason, confidence)
             VALUES (?1, 'llm:commitment', ?2, ?3, 0.8)",
            params![
                serde_json::json!({
                    "kind": "commitment", "who": "Nadia", "what": what,
                    "when": null, "direction": "owed_to_me", "confidence": 0.8
                })
                .to_string(),
                status,
                reason
            ],
        )
        .unwrap();
    }

    #[test]
    fn the_commitment_guard_blocks_judged_but_not_machine_rejected() {
        let conn = open_memory().unwrap();
        insert_commitment(&conn, "Send the pilot data.", "rejected", Some("not mine"));
        insert_commitment(
            &conn,
            "Book the scanner",
            "rejected",
            Some("precheck: stale commitment"),
        );
        insert_commitment(&conn, "Draft the memo", "proposed", None);

        let set = commitment_block_set(&conn).unwrap();
        // One normalization with precheck: the trailing period and casing
        // must not make a different identity — the two tiers previously
        // disagreed and extract re-filed what precheck then machine-rejected.
        assert!(
            set.contains(&crate::precheck::normalize("send the pilot data")),
            "a human-rejected deliverable blocks, punctuation-insensitively"
        );
        assert!(set.contains(&crate::precheck::normalize("Draft the memo")));
        // A machine reject must NOT hold a lifetime block: one precheck
        // staleness decision would otherwise silently retire a recurring
        // obligation forever with no human verdict anywhere in the chain.
        assert!(
            !set.contains(&crate::precheck::normalize("Book the scanner")),
            "the machine's own reject is not asked-and-answered"
        );
    }

    #[test]
    fn test_accept_commitment_rejects_plain_facts() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("w", "person", "W")).unwrap();
        let proposed = ProposedFact {
            subject: "W".into(),
            predicate: "works_on".into(),
            object: None,
            object_value: Some("X".into()),
            statement: "W works on X".into(),
            valid_from: None,
            confidence: Some(0.8),
            tags: None,
            ..Default::default()
        };
        let id = fact::propose_fact(&conn, &proposed, "llm", None).unwrap();
        assert!(accept_commitment(&conn, id).is_err());
    }

    /// A server that does not answer stops the batch and marks nothing, so
    /// every episode stays pending. Marking them is how 2026-09-27 aged out a
    /// whole batch; a closed port is the no-answer case.
    #[test]
    fn an_unanswered_request_stops_the_batch_and_marks_no_episode() {
        // (The canary goes unanswered too, which is what stops it.)
        let conn = open_memory().unwrap();
        crate::episode::upsert_episode(&conn, &plain_episode("note", "a", "2026-01-05 10:00:00"))
            .unwrap();
        crate::episode::upsert_episode(&conn, &plain_episode("note", "b", "2026-01-06 10:00:00"))
            .unwrap();
        let chat = crate::llm::ChatClient::at(&dead_server());
        let got = extract_pending(&conn, &chat, 10, None, None);
        assert!(got.is_err(), "{got:?}");
        let marked: i64 = conn
            .query_row("SELECT COUNT(*) FROM extract_state", [], |r| r.get(0))
            .unwrap();
        assert_eq!(marked, 0, "no episode may be marked attempted");
        assert_eq!(pending_episodes(&conn, 10, None, None).unwrap().len(), 2);
    }

    fn episodes(conn: &Connection, n: usize) {
        for i in 0..n {
            let at = format!("2026-01-{:02} 10:00:00", i + 1);
            crate::episode::upsert_episode(conn, &plain_episode("note", &format!("e{i}"), &at))
                .unwrap();
        }
    }

    fn marked(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM extract_state", [], |r| r.get(0))
            .unwrap()
    }

    const REFUSED: &str = r#"{"error":{"code":400,"message":"model 'llama-server' not found"}}"#;
    const CANARY_OK: &str = r#"{"ok":true}"#;
    const NOTHING: &str = r#"{"entities":[],"facts":[],"commitments":[]}"#;

    fn speech(conn: &Connection, lines: &[&str]) {
        let mut ep = plain_episode("bee.conversation", "summary", "2026-01-03");
        ep.sensitivity = "private".into();
        let (id, _) = crate::episode::upsert_episode(conn, &ep).unwrap();
        for (seq, text) in lines.iter().enumerate() {
            conn.execute(
                "INSERT INTO episode_utterance(episode_id,seq,offset_s,text)
                          VALUES (?1,?2,?3,?4)",
                params![id, seq, seq * 65, text],
            )
            .unwrap();
        }
    }

    #[test]
    fn transcript_arrival_during_extraction_keeps_the_episode_pending() {
        let conn = open_memory().unwrap();
        episodes(&conn, 1);
        let summary = pending_episodes(&conn, 1, None, None)
            .unwrap()
            .pop()
            .unwrap();
        conn.execute(
            "INSERT INTO episode_utterance(episode_id,seq,text) VALUES (1,0,'Speech')",
            [],
        )
        .unwrap();
        summary
            .write_if_current(&conn, || panic!("stale summary must not settle"))
            .unwrap();
        let pending = pending_episodes(&conn, 1, None, None)
            .unwrap()
            .pop()
            .unwrap();
        assert!(pending.has_utterances);
        pending
            .write_if_current(&conn, || {
                mark_attempted(
                    &conn,
                    pending.id,
                    "test",
                    &Error::Other("test failure".into()),
                )
            })
            .unwrap();
        assert_eq!(marked(&conn), 1);
    }

    #[test]
    fn transcript_offsets_boundaries_overlap_and_window_limit() {
        assert_eq!(
            transcript_line(3599.99, Some("Owner"), "line\nbreak"),
            "[59:59] Owner: line break"
        );
        assert_eq!(
            transcript_line(3661.5, None, "end"),
            "[1:01:01] Unknown: end"
        );
        let conn = open_memory().unwrap();
        let prefix = "[00:00] Unknown: ";
        let rest = "\n[01:05] Unknown: two\n[02:10] Unknown: three";
        let first = "ß".repeat(INPUT_CHAR_LIMIT - prefix.len() - rest.len());
        speech(&conn, &[&first, "two", "three", "four"]);
        let (windows, dropped) = transcript_windows(&conn, 1).unwrap();
        assert_eq!(dropped, 0);
        assert_eq!(
            windows,
            [
                format!("{prefix}{first}{rest}"),
                format!("{}\n[03:15] Unknown: four", rest.trim())
            ]
        );
        assert_eq!(windows[0].chars().count(), 6000);

        let conn = open_memory().unwrap();
        let huge = "ß".repeat(INPUT_CHAR_LIMIT + 10);
        speech(&conn, &[huge.as_str(); 43]);
        let (windows, dropped) = transcript_windows(&conn, 1).unwrap();
        assert_eq!((windows.len(), dropped), (40, 3));
        assert!(windows
            .iter()
            .all(|w| w.chars().count() == INPUT_CHAR_LIMIT));
        assert!(windows[1].starts_with("[01:05]"));
    }

    #[test]
    fn transcript_and_body_inputs_use_the_same_schema_with_separate_instructions() {
        let conn = open_memory().unwrap();
        speech(&conn, &["Spoken words."]);
        crate::episode::upsert_episode(
            &conn,
            &plain_episode("bee.conversation", "legacy", "2026-01-01"),
        )
        .unwrap();
        let (url, seen) =
            crate::llm::test_http::stub_recording(vec![answer(NOTHING), answer(NOTHING)]);
        let report = extract_pending(&conn, &ChatClient::at(&url), 10, None, None).unwrap();
        assert_eq!(
            (
                report.episodes,
                report.transcript_episodes,
                report.windows_sent,
                report.windows_dropped
            ),
            (2, 1, 1, 0)
        );
        let seen = seen.lock().unwrap();
        let request = |i: usize| serde_json::from_str::<serde_json::Value>(&seen[i]).unwrap();
        let (speech, body) = (request(0), request(1));
        assert_eq!(speech["response_format"], body["response_format"]);
        let content = |req: &serde_json::Value, i: usize| {
            req["messages"][i]["content"].as_str().unwrap().to_owned()
        };
        assert!(content(&speech, 0).contains(TRANSCRIPT_RULES));
        assert!(!content(&body, 0).contains("wearable"));
        assert!(content(&speech, 1).contains("[00:00] Unknown: Spoken words."));
        assert!(!content(&speech, 1).contains("episode summary"));
        assert!(content(&body, 1).contains("episode legacy"));
    }

    #[test]
    fn transcript_window_failure_discards_earlier_answers_before_settlement() {
        let conn = open_memory().unwrap();
        speech(&conn, &[&"a".repeat(4000), &"b".repeat(4000)]);
        upsert_node(&conn, &Node::new("kiln", "topic", "Kiln")).unwrap();
        let first = r#"{"entities":[{"name":"Kiln","type":"topic"}],
            "facts":[{"subject":"Kiln","predicate":"uses","statement":"Kiln uses gas."}],
            "commitments":[{"who":"Owner","direction":"owed_by_me","what":"order clay"}]}"#;
        let chat = ChatClient::at(&stub(vec![
            answer(first),
            (400, REFUSED.into()),
            answer(CANARY_OK),
        ]));
        let report = extract_pending(&conn, &chat, 10, None, None).unwrap();
        assert_eq!(
            (report.errors, report.windows_sent, report.mentions),
            (1, 2, 0)
        );
        assert_eq!(charged_episodes(&conn).unwrap().len(), 1);
        for table in ["fact_candidate", "mention"] {
            assert_eq!(
                conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
        let chat = ChatClient::at(&stub(vec![
            answer(first),
            (400, REFUSED.into()),
            (400, REFUSED.into()),
        ]));
        assert!(reextract_episode(&conn, &chat, "1").is_err());
        assert_eq!(marked(&conn), 0);
        assert!(fact::pending_candidates(&conn, 10).unwrap().is_empty());
    }

    #[test]
    fn transcript_reextraction_stages_an_overlapping_fact_once() {
        let conn = open_memory().unwrap();
        speech(&conn, &[&"a".repeat(4000), &"b".repeat(4000)]);
        let first = r#"{"facts":[{"subject":"Kiln","predicate":"uses","object":"Gas","statement":"Kiln uses gas."}]}"#;
        let second = r#"{"facts":[{"subject":"kiln","predicate":"uses","object":"gas","statement":"Gas fuels the kiln."}]}"#;
        let chat = ChatClient::at(&stub(vec![answer(first), answer(second)]));
        let report = reextract_episode(&conn, &chat, "1").unwrap();
        assert_eq!(
            (
                report.transcript_episodes,
                report.windows_sent,
                report.fact_candidates
            ),
            (1, 2, 1)
        );
    }

    #[test]
    fn extraction_ranks_distinct_candidates_across_the_episode() {
        for (windows, expected_facts, expected_commitments) in [(1, 8, 4), (2, 16, 8), (5, 24, 12)]
        {
            let conn = open_memory().unwrap();
            if windows == 1 {
                episodes(&conn, 1);
            } else {
                // Three lines fit, then two repeat in each subsequent window.
                let line = "a".repeat(1900);
                speech(&conn, &vec![line.as_str(); windows + 2]);
            }
            let episode = pending_episodes(&conn, 1, None, None)
                .unwrap()
                .pop()
                .unwrap();
            if episode.has_utterances {
                assert_eq!(
                    transcript_windows(&conn, episode.id).unwrap().0.len(),
                    windows
                );
            }
            let mut answers = Vec::new();
            for w in 0..windows {
                let mut facts = Vec::new();
                let mut commitments = Vec::new();
                for i in 0..10 {
                    facts.push(serde_json::json!({
                        "subject": "Kiln", "predicate": "uses",
                        "statement": format!("Kiln uses glaze {w}-{i}"),
                        "confidence": 0.1 * w as f64
                    }));
                    commitments.push(serde_json::json!({
                        "who": "Owner", "direction": "owed_by_me",
                        "what": format!("Order glaze {w}-{i}"), "confidence": 0.1 * w as f64
                    }));
                }
                facts.push(serde_json::json!({
                    "subject": if w == 0 { "Kiln" } else { " KILN " }, "predicate":"uses",
                    "statement": if w == 0 { "Kiln uses gas." } else { "kiln uses GAS" },
                    "confidence": if w == 0 { 0.8 } else { 0.9 }
                }));
                answers.push(
                    serde_json::from_value(serde_json::json!({
                        "facts":facts, "commitments":commitments
                    }))
                    .unwrap(),
                );
            }
            let mut report = ExtractReport::default();
            extract_episode(
                &conn,
                &episode,
                "test",
                answers,
                &mut Default::default(),
                &mut report,
            )
            .unwrap();
            assert_eq!(report.fact_candidates, expected_facts);
            assert_eq!(report.commitment_candidates, expected_commitments);
            let rows = fact::pending_candidates(&conn, 100).unwrap();
            assert_eq!(rows.len(), expected_facts + expected_commitments);
            assert_eq!(
                conn.query_row("SELECT candidates_created FROM extract_state", [], |r| {
                    r.get::<_, usize>(0)
                })
                .unwrap(),
                rows.len()
            );
            assert_eq!(
                rows.iter().filter(|r| r.confidence.unwrap() >= 0.8).count(),
                1
            );
            assert_eq!(
                rows[0].confidence.unwrap(),
                if windows == 1 { 0.8 } else { 0.9 }
            );
            if windows == 5 {
                assert!(rows.iter().all(|r| r.confidence.unwrap() >= 0.2));
            }
        }
    }

    /// The 2026-09-27 shape — every request refused, the canary with them —
    /// stops the run at the first episode and marks none, whether a batch or
    /// a targeted re-run (the one run to recover a lost episode).
    #[test]
    fn a_failure_the_canary_shares_stops_the_run_unmarked() {
        let conn = open_memory().unwrap();
        episodes(&conn, 5);
        let chat = crate::llm::ChatClient::at(&stub_all(400, REFUSED, 10));
        assert!(extract_pending(&conn, &chat, 10, None, None).is_err());
        assert_eq!(marked(&conn), 0);
        assert_eq!(pending_episodes(&conn, 10, None, None).unwrap().len(), 5);

        let chat = crate::llm::ChatClient::at(&stub_all(400, REFUSED, 10));
        assert!(reextract_episode(&conn, &chat, "1").is_err());
        assert_eq!(marked(&conn), 0);
    }

    /// Failures while the canary answers are the episodes' own, and are
    /// marked however many sit together and however alike they read — the
    /// error text is built from values constant across a batch, so "alike"
    /// could not tell three bad episodes from a refused request, and held
    /// them pending forever (found on review of #22).
    #[test]
    fn failures_while_the_canary_answers_are_the_episodes_and_are_marked() {
        let conn = open_memory().unwrap();
        episodes(&conn, 3);
        let bad = (
            400,
            r#"{"error":{"message":"the prompt is too long"}}"#.to_string(),
        );
        let chat = crate::llm::ChatClient::at(&stub(vec![
            bad.clone(),
            answer(CANARY_OK),
            bad.clone(),
            answer(CANARY_OK),
            bad,
            answer(CANARY_OK),
        ]));
        let report = extract_pending(&conn, &chat, 10, None, None).unwrap();
        assert_eq!(marked(&conn), 3);
        assert_eq!((report.episodes, report.errors), (3, 3));
        // A charge is recorded with its reason, so it can be found and re-run
        // after the log that printed it is gone (found on review of #22).
        let charged = charged_episodes(&conn).unwrap();
        assert_eq!(charged.len(), 3);
        assert!(
            charged.iter().all(|(_, _, why)| why.contains("too long")),
            "{charged:?}"
        );
    }

    /// A timeout followed by an answering canary is retried once: a link that
    /// stalled and recovered must not cost the episode. Two timeouts with the
    /// server answering between them are the episode's, and it is marked.
    #[test]
    fn a_timeout_gets_one_more_try_once_the_canary_answers() {
        let hang = (HANG, String::new());
        let conn = open_memory().unwrap();
        episodes(&conn, 1);
        let mut chat = crate::llm::ChatClient::at(&stub(vec![
            hang.clone(),
            answer(CANARY_OK),
            answer(NOTHING),
        ]));
        chat.timeout = std::time::Duration::from_secs(1);
        let report = extract_pending(&conn, &chat, 10, None, None).unwrap();
        assert_eq!(
            (report.episodes, report.errors),
            (1, 0),
            "the retry succeeded"
        );
        // The success path records that it had no reason to record.
        assert_eq!(
            unexplained_marks(&conn).unwrap(),
            0,
            "a clean extraction is not unknown"
        );
        assert!(
            charged_episodes(&conn).unwrap().is_empty(),
            "an extraction is not a charge"
        );

        let conn = open_memory().unwrap();
        episodes(&conn, 1);
        let mut chat = crate::llm::ChatClient::at(&stub(vec![
            hang.clone(),
            answer(CANARY_OK),
            hang,
            answer(CANARY_OK),
        ]));
        chat.timeout = std::time::Duration::from_secs(1);
        let report = extract_pending(&conn, &chat, 10, None, None).unwrap();
        assert_eq!((report.episodes, report.errors), (1, 1));
        assert_eq!(marked(&conn), 1);
    }

    /// A hung server times out the episode and then the canary: the run
    /// stops with every episode pending.
    #[test]
    fn a_hung_server_stops_the_run_unmarked() {
        let conn = open_memory().unwrap();
        episodes(&conn, 3);
        let mut chat = crate::llm::ChatClient::at(&hung_server());
        chat.timeout = std::time::Duration::from_secs(1);
        assert!(extract_pending(&conn, &chat, 10, None, None).is_err());
        assert_eq!(marked(&conn), 0);
        assert_eq!(pending_episodes(&conn, 10, None, None).unwrap().len(), 3);
    }

    /// The canary is the failed request itself with an empty input — the
    /// same system prompt and the same schema, both built from graph data —
    /// so a refusal the schema causes is one the canary shares (found on
    /// review of #22: a two-field literal answered while every episode 400d).
    #[test]
    fn the_canary_is_the_failed_request_with_an_empty_input() {
        let conn = open_memory().unwrap();
        episodes(&conn, 1);
        let (url, seen) = crate::llm::test_http::stub_recording(vec![
            (400, r#"{"error":{"message":"bad episode"}}"#.into()),
            answer(NOTHING),
        ]);
        let chat = crate::llm::ChatClient::at(&url);
        extract_pending(&conn, &chat, 10, None, None).unwrap();
        let seen = seen.lock().unwrap();
        let body = |i: usize| serde_json::from_str::<serde_json::Value>(&seen[i]).unwrap();
        let (episode, canary) = (body(0), body(1));
        assert_eq!(
            episode["messages"][0], canary["messages"][0],
            "the same system prompt"
        );
        assert_eq!(
            episode["response_format"], canary["response_format"],
            "the same schema"
        );
        assert_ne!(
            episode["messages"][1], canary["messages"][1],
            "an empty input"
        );
    }

    /// A 5xx is settled by the canary like any failure: one that recovered
    /// gets the episode another try; one the server keeps giving only on
    /// this episode is the episode's, and it is marked rather than stopping
    /// every night at the same place (found on review of #22).
    #[test]
    fn a_5xx_the_server_does_not_share_is_the_episodes() {
        let e500 = (
            500,
            r#"{"error":{"message":"failed to tokenize"}}"#.to_string(),
        );
        let conn = open_memory().unwrap();
        episodes(&conn, 2);
        let chat = crate::llm::ChatClient::at(&stub(vec![
            e500.clone(),
            answer(NOTHING),
            e500,
            answer(NOTHING),
            answer(NOTHING),
        ]));
        let report = extract_pending(&conn, &chat, 10, None, None).unwrap();
        assert_eq!((report.episodes, report.errors), (2, 1));
        assert_eq!(pending_episodes(&conn, 10, None, None).unwrap().len(), 0);
    }

    /// Reasoning that ate the whole allowance names the server's setup: the
    /// run stops (the canary's empty input would have answered, and every
    /// long episode been charged — found on review of #22), charging only the
    /// episode that showed it, with why, so it cannot stop every night at the
    /// same place either.
    #[test]
    fn reasoning_that_eats_the_allowance_stops_the_run_and_charges_one() {
        let conn = open_memory().unwrap();
        episodes(&conn, 3);
        let exhausted = serde_json::json!({"choices": [{
            "message": {"content": "", "reasoning_content": "thinking ".repeat(50)},
            "finish_reason": "length"
        }]})
        .to_string();
        let chat = crate::llm::ChatClient::at(&stub(vec![
            (200, exhausted),
            answer(NOTHING),
            answer(NOTHING),
            answer(NOTHING),
        ]));
        let got = extract_pending(&conn, &chat, 10, None, None);
        assert!(matches!(got, Err(Error::Server(_))), "{got:?}");
        assert_eq!(marked(&conn), 1, "the one that showed it, and no other");
        assert_eq!(pending_episodes(&conn, 10, None, None).unwrap().len(), 2);
        let charged = charged_episodes(&conn).unwrap();
        assert!(charged[0].2.contains("reasoning"), "{charged:?}");
    }

    /// Only rows whose writer recorded no reason are unexplained: a clean
    /// extraction and a charge both record, a row from before does not (found
    /// on review of #22 and mecha-graph#23 — the count grew with every clean
    /// night, then reverted on every copy).
    #[test]
    fn unexplained_marks_are_only_rows_that_recorded_no_reason() {
        let conn = open_memory().unwrap();
        episodes(&conn, 2);
        // A mark from before V027: reason_recorded takes its default, 0.
        conn.execute(
            "INSERT INTO extract_state (episode_id, model, prompt_version, candidates_created)
             VALUES (1, 'm', ?1, 0)",
            params![PROMPT_VERSION],
        )
        .unwrap();
        mark_attempted(&conn, 2, "m", &Error::Other("bad".into())).unwrap();
        assert_eq!(unexplained_marks(&conn).unwrap(), 1);
        assert_eq!(charged_episodes(&conn).unwrap().len(), 1);
    }

    /// V027's backfill, executed: rows a V026 build wrote are marked
    /// recorded, a charge by its reason and a clean row by its time, and a
    /// row from before V026 stays unknown (found on review of mecha-graph#23:
    /// no test reached the UPDATE, since a fresh store's table is empty when
    /// V027 runs).
    #[test]
    fn the_v027_backfill_marks_what_a_v026_build_wrote_and_nothing_older() {
        let conn = open_memory().unwrap();
        episodes(&conn, 3);
        // Back to "V026 applied at a known time, V027 not yet".
        conn.execute_batch(
            "ALTER TABLE extract_state DROP COLUMN reason_recorded;
             DELETE FROM _migrations WHERE version = 27;
             UPDATE _migrations SET applied_at = '2026-09-27 00:00:00' WHERE version = 26;",
        )
        .unwrap();
        for (id, failure, at) in [
            (1, None, "2026-09-01 00:00:00"),        // before V026: unknown
            (2, None, "2026-09-27 12:00:00"),        // clean, after V026: recorded
            (3, Some("bad"), "2026-09-01 00:00:00"), // a charge: recorded by its reason
        ] {
            conn.execute(
                "INSERT INTO extract_state
                     (episode_id, model, prompt_version, candidates_created, failure, extracted_at)
                 VALUES (?1, 'm', ?2, 0, ?3, ?4)",
                params![id, PROMPT_VERSION, failure, at],
            )
            .unwrap();
        }
        crate::migrations::run_migrations(&conn).unwrap();
        let recorded: Vec<i64> = conn
            .prepare("SELECT reason_recorded FROM extract_state ORDER BY episode_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(recorded, vec![0, 1, 1]);
        assert_eq!(unexplained_marks(&conn).unwrap(), 1);
    }
}
