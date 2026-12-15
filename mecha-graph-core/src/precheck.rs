//! Candidate precheck (§11.1 direction): shrink the review queue to genuine
//! decisions. Most extraction candidates are re-observations of facts the
//! graph already holds, or repeats within the queue itself — neither needs a
//! human. This pass:
//!
//! 1. auto-rejects duplicates of live facts (and bumps the existing fact's
//!    `observation_count` — a re-observation is evidence, not noise),
//! 2. auto-rejects duplicates within the queue (first occurrence survives),
//! 3. detects semantic duplicates via embeddings when ollama is up
//!    (candidates are compared against same-subject live facts; ≥ the dup
//!    threshold auto-resolves, the band below is flagged in the payload for
//!    a one-glance review),
//! 4. flags contradictions with live facts on single-valued predicates —
//!    these are exactly the candidates a human MUST see,
//! 5. optionally auto-accepts the clean remainder (resolvable subject, no
//!    contradiction) — the §11.1 "review only conflicts" mode.
//!
//! Commitments (kind=commitment) are never auto-handled: they materialize
//! tasks, and a wrong task on the GTD board costs attention daily.

use crate::embed::Embedder;
use crate::error::Result;
use crate::fact::{self, FactCandidate};
use crate::graph;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

// These two numbers encode ONE MODEL'S COSINE SCALE, and nothing about them
// said so until 2026-08-20. That is the trap: they read as judgements about
// similarity, and they are judgements about similarity *as measured by a
// particular embedder*. Measured on identical text — the same claim in
// different words, versus unrelated text:
//
//   nomic-embed-text-v1.5   same 0.8650   unrelated 0.5579   (gap 0.31)
//   qwen3-embedding-0.6b    same 0.6926   unrelated 0.2786   (gap 0.41)
//
// A 0.93 written for the first scale means something else on the second, and
// would silently stop matching anything.
//
// Recalibrated for harrier-oss-v1-0.6b by matching the OPERATING POINT rather
// than the number: `dedupe-facts` swept over the same corpus twice, once
// against the pre-migration backup (nomic vectors) and once against the
// re-embedded store, choosing the threshold that selects the same population
// of same-subject pairs.
//
//   threshold   nomic(bak)   harrier(live)
//       0.99        23226         13160
//       0.97        24010         29200   <- matches nomic @ 0.93
//       0.95        24619         32362
//       0.93        29273         37344
//       0.83        85910         82566   <- matches nomic @ 0.83
//
// **This preserves the rate, not the accuracy.** If 0.93 was mis-set for
// nomic, 0.97 is mis-set identically for harrier: the calibration inherits
// what was true before rather than validating it. Doing better needs labelled
// duplicate pairs, and this corpus has no non-circular source for them — the
// structured triple does not determine the statement (same
// (subject, predicate, object) routinely holds two different claims), so the
// only oracle is a person. Until that exists, `precheck --auto-accept` is
// deciding on a rate nobody has checked.

/// Same-subject cosine at or above this is a duplicate statement — on
/// HARRIER's scale (`harrier-oss-v1-0.6b`), and only there. Precheck reads the
/// configured model's value (`Embedder::thresholds.dup`, from
/// [`crate::embed_model`]); this constant is harrier's entry in that table.
/// `embed_meta` records which model the live vectors came from.
pub const SEMANTIC_DUP_THRESHOLD: f64 = 0.97;
/// Band [flag, dup): kept, but annotated with the similar existing fact.
/// Harrier's value, like the one above (`thresholds.flag`).
pub const SEMANTIC_FLAG_THRESHOLD: f64 = 0.83;

// The two triage lanes below were set from the owner's own verdicts, not
// from a rate inherited from an older embedder. Calibration on 2026-09-23
// replayed 4,362 human-decided `llm` candidates against the graph as it
// stood when each was proposed:
//
//   subject known to nothing, named by 1-2 candidates   10% accepted (521)
//   subject a bare pronoun / "the group"-shaped          7% accepted  (41)
//   subject resolves to a node                          76% accepted
//   max same-subject cosine >= 0.90                     81% accepted (148)
//
// The last row is the surprise, and why redundancy is a FOLD and not a
// reject: the owner accepts restatements because they are true, and each
// accept minted a second copy of a fact the graph already held — only ~75
// of ~2,700 accepts in the sample merged into an existing fact. A verdict of
// "true" is not a verdict of "new".

/// Same-subject, same-predicate cosine at or above this (and below the dup
/// threshold) is a restatement: folded into the existing fact as an
/// observation. Harrier scale, like the two thresholds above
/// (`thresholds.restatement` is what precheck reads).
pub const RESTATEMENT_THRESHOLD: f64 = 0.90;

/// Subjects that name the owner without resolving to the owner's node. A
/// claim about the owner is never a one-off subject, however it is spelled.
const OWNER_WORDS: &[&str] = &["user", "the user", "i", "me", "myself"];

/// What the calibrated triage lanes decided about one candidate — kept on
/// the report so a dry run can be spot-checked item by item before any
/// lane is trusted to write.
#[derive(Debug, Clone, Serialize)]
pub struct TriageDecision {
    pub candidate_id: i64,
    /// `fold` or `one-off-subject`.
    pub lane: &'static str,
    pub statement: String,
    /// The existing fact a fold lands on, or the subject that did not resolve.
    pub detail: String,
}

/// The claim restates an existing fact closely enough to count as another
/// observation of it rather than a new claim. Pure, so the guard is
/// testable without an embedding server behind it. `band` is the model's
/// `[restatement, dup)` pair — the dup tier owns everything from its line up.
///
/// Every condition closes a way a high cosine lies:
/// - same predicate — "served on X's committee" vs "collaborates with X";
/// - same object, and an object at all — "advised A" vs "advised B" differ
///   by one name and embed close, and so do "uses tool X" vs "uses tool Y"
///   when the object is free text (the first dry run on the live queue
///   would have folded exactly that pair). Objects are compared as keys: the
///   node id when the object resolves, else its normalized text;
/// - no more words than the fact — a longer restatement may carry the detail
///   the fact lacks, and that is the human's call.
#[allow(clippy::too_many_arguments)]
fn is_restatement(
    sim: f64,
    band: (f64, f64),
    cand_predicate: &str,
    fact_predicate: &str,
    cand_object: Option<&str>,
    fact_object: Option<&str>,
    cand_words: usize,
    fact_words: usize,
) -> bool {
    (band.0..band.1).contains(&sim)
        && cand_predicate == fact_predicate
        && !NEVER_AUTO.contains(&cand_predicate)
        && cand_object.is_some()
        && cand_object == fact_object
        && cand_words <= fact_words
}

/// Predicates where two different live objects are a contradiction (§11.5) —
/// keep in sync with `fact::live_contradictions`.
pub(crate) const SINGLE_VALUED: &[&str] = &[
    "works_at",
    "located_in",
    "assigned_to",
    "pursued_via",
    "has_role",
];

/// Predicates that must NEVER auto-accept regardless of ladder rung —
/// settled 2026-08-12: having emailed someone does not make them a
/// colleague; ego-relation claims about people always face a human.
/// `knows_of` is deliberately absent: the guard is about claims of social
/// standing, and "I sat in their talk" is not one (V014).
pub(crate) const NEVER_AUTO: &[&str] = &["colleague_of", "friend_of", "family_of", "mentors"];

/// Conversation-recap predicates: the episode already captures that this was
/// talked about — a fact restating it is pure bloat. Auto-rejected.
const EPHEMERAL_PREDICATES: &[&str] = &[
    "discussed",
    "discusses",
    "discussing",
    "discussed_with",
    "mentioned",
    "mentions",
    "shared",
    "said",
    "talked_about",
    "talked_to",
    "spoke_about",
];

/// Property predicates that the extractor routinely hangs EVENTS on. The
/// class history is stark — `llm·has_role` runs 2% accepted — and the
/// rejected items are TRUE sentences under the wrong predicate: "Ana
/// finished main analyses", "Tess was in a silly mood that day" — the
/// recurring failure shape this precheck exists to catch.
const PROPERTY_PREDICATES: &[&str] = &["has_role", "is", "has", "demonstrated"];

/// Past-anchored markers: a statement anchored to a past moment is an
/// event, and the episode already captures events. Deliberately narrow —
/// word-boundary matched against the lowercased statement; present-tense
/// generalisations ("Omar is the managing director") always stay for the
/// human, because a durable property is exactly what these predicates are
/// FOR when the extractor uses them right.
const EVENTIVE_MARKERS: &[&str] = &[
    " was ",
    " were ",
    "that day",
    "yesterday",
    "this morning",
    "last night",
    "last week",
];

/// True when a property-predicate statement is anchored to a past moment.
fn eventive_under_property(predicate: &str, statement: &str) -> bool {
    if !PROPERTY_PREDICATES.contains(&predicate) {
        return false;
    }
    let s = format!(" {} ", statement.to_lowercase());
    EVENTIVE_MARKERS.iter().any(|m| s.contains(m))
}

/// Durable relations safe to auto-accept, keyed by **(proposer, predicate)**
/// — the same class the ladder and the review queue are keyed by, and the
/// only key that is honest here.
///
/// It used to be predicate alone, which was safe only by accident: every
/// producer of these seven happened to be `llm`. Extending the list on
/// 2026-08-16 is what exposed the flaw. `related_to` looks like a strong
/// class at 61% — until you split it by who proposed it:
///
///   llm            61% over 23 verdicts       8 pending
///   linker:knn     10% over 88 verdicts      42 pending
///   bee:suggested   0% over  3 verdicts     397 pending
///
/// A predicate-keyed entry would have opened the gate for all three, and
/// Bee's 397 are the ones carrying known misattributed-speaker risk. The
/// vet witness would still be required per candidate, but a witness is a
/// check on the extraction, not on a proposer whose speaker attribution is
/// unreliable in the first place.
///
/// The bar for entry is a class at or above ~50% acceptance over enough
/// verdicts to mean it — comparable to `authored` (59% over 155), which
/// was here from day one. Everything else (episodic `attended`, catch-all
/// `is`/`has`) still needs a human even in auto-accept mode: noise
/// compounds, review time does not.
const DURABLE_CLASSES: &[(&str, &str)] = &[
    ("llm", "works_at"),
    ("llm", "works_on"),
    ("llm", "collaborates_with"),
    ("llm", "member_of"),
    ("llm", "located_in"),
    ("llm", "authored"),
    ("llm", "uses"),
    // Added 2026-08-16 on the owner's call, from verdict history:
    ("llm", "related_to"),       // 61% / 23 — llm ONLY, see above
    ("llm", "contains"),         // 55% / 51
    ("llm", "discussed_during"), // 51% / 59
];

#[derive(Debug, Default, Serialize)]
pub struct PrecheckReport {
    pub scanned: usize,
    pub dup_of_fact: usize,
    pub dup_in_queue: usize,
    pub semantic_dup: usize,
    pub ephemeral_rejected: usize,
    pub contradiction_flagged: usize,
    pub similar_flagged: usize,
    pub auto_accepted: usize,
    /// Clean, novel, resolvable, nothing earned an accept: minted live at
    /// tier 'shadow' (review-on-use) — retrievable, discounted, unreviewed.
    pub shadow_minted: usize,
    pub left_for_review: usize,
    pub subject_backfilled: usize,
    pub predicate_canonicalized: usize,
    pub eventive_rejected: usize,
    pub subject_phrased: usize,
    pub subjects_minted: usize,
    pub subject_implied: usize,
    pub rejected_dup: usize,
    /// Paraphrase of a human-rejected claim, caught by the embedded
    /// rejection memory (review-on-use §5).
    pub rejected_semantic: usize,
    pub commitment_dup: usize,
    pub commitment_stale: usize,
    /// The embedding call failed mid-run and every semantic tier silently
    /// became a no-op. Carried in the report because a run where the guard
    /// could not work must SAY so — the nightly logged `semantic-dup 0`
    /// for a week and it read exactly like a clean queue.
    pub semantic_skipped: bool,
    /// Semantic tiers (or parts of them) that were OFF before the run began,
    /// one reason each: a threshold the configured embedding model has no
    /// calibrated value for, or stored vectors of another model or wording.
    /// Kept apart from `semantic_skipped` because the remedy is different —
    /// a setting to measure and write, not a server to restart — and just as
    /// loud: a tier that never ran reads exactly like a clean queue.
    pub semantic_off: Vec<String>,
    /// Candidates that would have been accepted or minted, left queued
    /// because the semantic tiers could not look
    /// ([`PrecheckOpts::require_semantic`]).
    pub held_blind: usize,
    /// Live facts with no vector: what the similar flag and the semantic
    /// dedup could not compare a candidate with. All of them is blind and
    /// holds the queue; some of them is the ordinary lag between a mint and
    /// the next `embed`, said so a quiet queue is not read as a checked one.
    pub unvectored_live_facts: usize,
    /// Statements the embedding server would take only shortened: compared
    /// on no vector rather than on a fragment's, and never auto-accepted —
    /// a lane that saw a fragment has not cleared the statement (found on
    /// review). Left in the queue for a person.
    pub cut_statements: usize,
    /// Of those, the ones clipped at the passage cap rather than refused by
    /// the server: held the same way, reported apart, because raising the
    /// server's batch does not reach them (review of #32).
    pub capped_statements: usize,
    /// Triage lane: restatements folded into an existing fact.
    pub restatement_folded: usize,
    /// Triage lane: claims about a subject nothing else knows.
    pub one_off_subject_rejected: usize,
    /// One entry per triage-lane decision, in scan order.
    pub triage: Vec<TriageDecision>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PrecheckOpts {
    pub auto_accept: bool,
    /// Count outcomes without writing anything.
    pub dry_run: bool,
    /// Run the calibrated triage lanes (fold restatements, reject one-off
    /// subjects). Off by default until a dry run has been spot-checked.
    pub triage: bool,
    /// The caller wanted the semantic tiers. When they cannot look — no
    /// embedder, another model's vectors, an uncalibrated dup or flag
    /// threshold, an embed call that failed mid-run — nothing is accepted
    /// and nothing is minted: the candidates stay queued for a run that can
    /// see. "Nothing similar" from a tier that never looked is not a
    /// finding, and the similar flag is the only thing that holds a
    /// near-twin back from either lane. On 2026-12-14 the on-demand
    /// embedding server died of a full GPU at the moment this pass woke it,
    /// and the pass accepted 855 candidates and minted 1,699 that the flag
    /// had held every night before. Off only for a caller that asked for a
    /// blind run in so many words (`precheck --no-semantic`).
    pub require_semantic: bool,
}

/// How long an unreviewed commitment stays proposable. A commitment is a
/// claim on the owner's attention *now*; one extracted from an episode this
/// old that nobody accepted is a dead task waiting to be rejected by hand —
/// which is what the 19%-accept, 730-deep commitment backlog was made of.
pub const COMMITMENT_STALE_DAYS: i64 = 30;

pub(crate) fn normalize(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The closest human-rejected statement to a candidate vector, if any —
/// pure so the memory's judgement is testable without an embedding
/// server behind it.
fn nearest_rejected<'a>(cv: &[f32], pool: &'a [(String, Vec<f32>)]) -> Option<(f64, &'a str)> {
    pool.iter()
        .map(|(what, v)| (cosine(cv, v), what.as_str()))
        .max_by(|a, b| a.0.total_cmp(&b.0))
}

pub(crate) fn cosine(a: &[f32], b: &[f32]) -> f64 {
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        dot += (*x as f64) * (*y as f64);
        na += (*x as f64) * (*x as f64);
        nb += (*y as f64) * (*y as f64);
    }
    if na <= 0.0 || nb <= 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

struct LiveFact {
    id: i64,
    uid: String,
    subject_id: String,
    predicate: String,
    object_id: Option<String>,
    object_value: Option<String>,
    statement: String,
    norm: String,
}

fn candidate_str(c: &FactCandidate, key: &str) -> Option<String> {
    c.payload
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// Resolve a name to a node id only when unambiguous; ambiguity means the
/// candidate needs the human path (or the entity page) — never guess here.
fn resolve_unique(conn: &Connection, name: &str) -> Result<Option<String>> {
    let mut matches = graph::resolve_entity_all(conn, name)?;
    if matches.len() == 1 {
        Ok(Some(matches.remove(0).id))
    } else {
        Ok(None)
    }
}

/// A fold is a corroboration, so it does everything `fact::propose`'s
/// re-sighting path does, not a subset of it:
/// - every sighting is recorded as a `fact_observation` row;
/// - the counter moves only for a NEW episode from a non-agent source — a
///   prompt-version bump re-reads the same episode, and the same evidence
///   read twice is not two observations;
/// - sensitivity rises to the MAX over contributing evidence — a personal
///   fact restated in a private transcript becomes private (§10: hops don't
///   launder, and a fold is a hop that skips the accept path);
/// - confidence is recomputed from the trail, so the evidence moves the
///   number retrieval ranks by.
fn fold_observation(
    conn: &Connection,
    fact_id: i64,
    episode_id: Option<i64>,
    confidence: Option<f64>,
) -> Result<()> {
    fact::record_observation(
        conn,
        fact_id,
        episode_id,
        "corroborated",
        "precheck:fold",
        confidence,
    )?;
    let counts = match episode_id {
        Some(eid) => {
            let seen_before: bool = conn.query_row(
                "SELECT COUNT(*) > 1 FROM fact_observation WHERE fact_id = ?1 AND episode_id = ?2",
                params![fact_id, eid],
                |r| r.get(0),
            )?;
            let agent_sourced: bool = conn
                .query_row(
                    "SELECT source LIKE 'probe%' OR source LIKE 'agent:%' FROM episode WHERE id = ?1",
                    params![eid],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(false);
            !seen_before && !agent_sourced
        }
        None => true,
    };
    if counts {
        bump_observation(conn, fact_id)?;
    }
    if let Some(eid) = episode_id {
        let episode_sens: Option<String> = conn
            .query_row(
                "SELECT sensitivity FROM episode WHERE id = ?1",
                params![eid],
                |r| r.get(0),
            )
            .optional()?;
        let fact_sens: String = conn.query_row(
            "SELECT sensitivity FROM fact WHERE id = ?1",
            params![fact_id],
            |r| r.get(0),
        )?;
        if let Some(es) = episode_sens {
            use crate::episode::sensitivity_rank;
            if sensitivity_rank(&es) > sensitivity_rank(&fact_sens) {
                conn.execute(
                    "UPDATE fact SET sensitivity = ?2 WHERE id = ?1",
                    params![fact_id, es],
                )?;
            }
        }
    }
    fact::recompute_confidence(conn, fact_id)?;
    Ok(())
}

fn bump_observation(conn: &Connection, fact_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE fact SET observation_count = observation_count + 1 WHERE id = ?1",
        params![fact_id],
    )?;
    Ok(())
}

pub fn precheck_pending(
    conn: &Connection,
    embedder: Option<&Embedder>,
    auto_accept: bool,
) -> Result<PrecheckReport> {
    precheck_pending_opts(conn, embedder, auto_accept, false)
}

// Recurrence cannot launder a non-referent: "they" said three times is
// still nobody.
const MINT_STOP: &[&str] = &[
    "he",
    "she",
    "they",
    "them",
    "it",
    "we",
    "you",
    "this",
    "that",
    "these",
    "those",
    "someone",
    "somebody",
    "everyone",
    "people",
    "user",
    "the user",
    "the team",
    "the group",
];

/// Reject reason of the triage one-off lane — a prefix other code matches.
pub(crate) const ONE_OFF_REASON: &str = "precheck: one-off subject";
/// Reject reason of the triage fold lane — likewise matched by prefix.
pub(crate) const FOLD_REASON: &str = "precheck: restatement of fact";

/// The subjects recurrence is counted over — by minting AND by the triage
/// one-off lane, which must share one denominator to split unknown names
/// between them. Pending claims, plus the lane's own earlier rejects: the
/// lane removes a claim from `proposed`, and if minting counted pending
/// alone, a name arriving once a night would be rejected twice and then
/// spared on the third night with a pending count of one — never minted,
/// never resolved, starved by the lane that was meant to hand it over. A
/// graph that never ran the lane has no such rejects, so minting's own
/// behaviour is unchanged. Read as TEXT so a subject stored as a JSON
/// number counts rather than silently lowering a tally that rejects.
///
/// Pending rows count as they always have. A lane reject counts only as a
/// DISTINCT claim (subject, normalized statement) not already in the pool:
/// those rejects are permanent, and neither the queue-local dup tier nor
/// rejection memory (human rejects only) collapses a re-queued copy, so a
/// row count would let one sentence re-extracted across three
/// prompt-version bumps reach the bar and mint a node. Pending rows are
/// read first so a reject that repeats a waiting claim adds nothing.
fn recurrence_pool_subjects(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT CAST(json_extract(payload, '$.subject') AS TEXT),
                COALESCE(CAST(json_extract(payload, '$.statement') AS TEXT),
                         CAST(json_extract(payload, '$.what') AS TEXT), ''),
                status = 'proposed'
         FROM fact_candidate
         WHERE (status = 'proposed'
                OR (status = 'rejected' AND COALESCE(reject_reason, '') LIKE ?1 || '%'))
           AND COALESCE(json_extract(payload, '$.subject'), '') != ''
         ORDER BY status = 'proposed' DESC",
    )?;
    let rows = stmt.query_map(params![ONE_OFF_REASON], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, bool>(2)?,
        ))
    })?;
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut subjects = Vec::new();
    for row in rows {
        let (subject, statement, pending) = row?;
        let fresh = seen.insert((subject.trim().to_lowercase(), normalize(&statement)));
        if pending || fresh {
            subjects.push(subject);
        }
    }
    Ok(subjects)
}

/// Whether minting could ever make a node for this (lowercased) subject.
fn mint_eligible(key: &str) -> bool {
    key.len() >= 3 && key.split_whitespace().count() <= 5 && !MINT_STOP.contains(&key)
}

/// Negation and change-of-state markers. A candidate carrying one never
/// folds: "no longer uses the kiln" embeds right beside "uses the kiln
/// daily", is shorter, and has the same predicate and object — it is the
/// retraction, and folding it would count it as a confirmation. Checked on
/// the candidate alone: live facts are positive by construction
/// (`fact_current`), so a marker in a fact's wording ("the kiln, not the
/// lathe") is a misread, and matching on it would admit the retraction.
const NEGATION_MARKERS: &[&str] = &[
    "not",
    "no",
    "never",
    "none",
    "nobody",
    "nothing",
    "neither",
    "nor",
    "without",
    "stopped",
    "quit",
    "former",
    "formerly",
    "anymore",
    "longer",
    "used to",
    "no longer",
    "isn t",
    "wasn t",
    "doesn t",
    "didn t",
    "don t",
    "won t",
    "can t",
    "cannot",
    "aren t",
    "weren t",
    "hasn t",
    "haven t",
];

/// True when a (normalized) statement carries a negation or state-change marker.
fn negated(norm: &str) -> bool {
    let padded = format!(" {norm} ");
    NEGATION_MARKERS
        .iter()
        .any(|m| padded.contains(&format!(" {m} ")))
}

/// A subject named by 3+ distinct pending claims and known to nothing in
/// the graph is a real thing in the owner's life — mint it as a topic node
/// so the claims about it can resolve, dedup, and be reviewed as a class.
const MINT_RECURRENCE: usize = 3;

/// Mint topic nodes for recurring unresolvable subjects.
///
/// Deliberately here in the sweep, never in `detect_entities` — detection
/// runs on every query, and a read path that writes would mint entities
/// from search text. And deliberately gated on recurrence: a node minted
/// on first sight compounds (it becomes a detection target and starts
/// collecting mentions — the phantom shape), while three independent
/// claims about one name is the same evidence bar summarize-eligibility
/// and the kNN linker already use. Only subjects that resolve to NOTHING
/// qualify — an ambiguous name still belongs to the human path.
fn mint_recurring_subjects(conn: &Connection, subjects: &[String], dry_run: bool) -> Result<usize> {
    let mut counts: HashMap<String, (String, usize)> = HashMap::new();
    for s in subjects {
        let key = s.trim().to_lowercase();
        if !mint_eligible(&key) {
            continue;
        }
        let e = counts.entry(key).or_insert((s.trim().to_string(), 0));
        e.1 += 1;
    }
    let mut minted = 0;
    for (_, (name, n)) in counts {
        if n < MINT_RECURRENCE {
            continue;
        }
        if !graph::resolve_entity_all(conn, &name)?.is_empty() {
            continue; // known, or ambiguous — either way, not ours to mint
        }
        if !dry_run {
            let id = format!("topic-{}", crate::ids::new_uid());
            let mut node = graph::Node::new(&id, "topic", &name);
            node.source = "precheck:mint".into();
            graph::upsert_node(conn, &node)?;
        }
        minted += 1;
    }
    Ok(minted)
}

/// `dry_run` counts every outcome without writing anything — no rejects, no
/// observation bumps, no payload annotations, no accepts.
///
/// **This wrapper banks blind**: it leaves `require_semantic` off, so with
/// no embedder it still accepts and mints. Production goes through
/// [`precheck_pending_with`] with the flag set; this is for tests.
pub fn precheck_pending_opts(
    conn: &Connection,
    embedder: Option<&Embedder>,
    auto_accept: bool,
    dry_run: bool,
) -> Result<PrecheckReport> {
    precheck_pending_with(
        conn,
        embedder,
        PrecheckOpts {
            auto_accept,
            dry_run,
            triage: false,
            require_semantic: false,
        },
    )
}

pub fn precheck_pending_with(
    conn: &Connection,
    embedder: Option<&Embedder>,
    opts: PrecheckOpts,
) -> Result<PrecheckReport> {
    let PrecheckOpts {
        auto_accept,
        dry_run,
        triage,
        require_semantic,
    } = opts;
    let mut auto_accept = auto_accept;
    // What the caller asked for, before the gate below may turn it off:
    // whether candidates are embedded at all follows the request, so a
    // missing flag line does not also silence the dup lanes that ARE
    // calibrated (found on review).
    let auto_accept_asked = auto_accept;
    let mut report = PrecheckReport::default();

    // The semantic tiers read cosines on the configured model's scale, so
    // each needs that model's threshold — never another model's. A missing
    // one switches off exactly the lanes that read it; stored vectors of a
    // different identity switch off all of them. Auto-accept rests on the
    // dup and flag tiers having found nothing, so it goes too when either
    // cannot run: "nothing similar" from a tier that never looked is not a
    // finding.
    //
    // No embedder at all (server down) and a mid-run embed failure are
    // just as blind, and were once left to bank: an outage is transient and
    // loud, where an unset threshold is permanent. The owner ruled on it
    // after 2026-12-14 — a blind run accepts and mints nothing
    // (`require_semantic`, applied below and in the decision loop), and
    // that night's vet verdicts wait for the next run that can see.
    let mut embedder = embedder;
    let (mut dup_th, mut flag_th, mut rest_th) = (None, None, None);
    if let Some(e) = embedder {
        let model = e.model.as_str();
        if let Some(said) = crate::embed::stored_identity_problem(conn, e)? {
            report.semantic_off.push(format!(
                "the stored vectors {said}, but the configured embedder is '{model}' ({} dims, \
                 '{}') — every semantic tier is off until `mecha-graph embed` rebuilds the \
                 index (`--rebuild` when the width matches)",
                e.dims,
                e.index_identity()
            ));
            embedder = None;
            if auto_accept {
                report.semantic_off.push(
                    "auto-accept is off for this run: it accepts only what the semantic tiers \
                     cleared, and none of them can run on another identity's vectors"
                        .to_string(),
                );
                auto_accept = false;
            }
        } else {
            use crate::embed_model::{unset_message, Threshold};
            dup_th = e.thresholds.dup;
            flag_th = e.thresholds.flag;
            rest_th = e.thresholds.restatement;
            if dup_th.is_none() {
                report.semantic_off.push(unset_message(
                    model,
                    e.dims,
                    e.max_chars,
                    Threshold::Dup,
                    "semantic dedup (and the rejection memory's paraphrase match)",
                ));
            }
            if flag_th.is_none() {
                report.semantic_off.push(unset_message(
                    model,
                    e.dims,
                    e.max_chars,
                    Threshold::Flag,
                    "the similar-statement flag",
                ));
            }
            if triage && (rest_th.is_none() || dup_th.is_none()) {
                let missing = if rest_th.is_none() {
                    Threshold::Restatement
                } else {
                    Threshold::Dup
                };
                report.semantic_off.push(unset_message(
                    model,
                    e.dims,
                    e.max_chars,
                    missing,
                    "the restatement fold lane",
                ));
            }
            if auto_accept && (dup_th.is_none() || flag_th.is_none()) {
                report.semantic_off.push(format!(
                    "auto-accept is off for this run: it accepts only what the semantic tiers \
                     cleared, and '{model}' has no calibrated {} to clear anything with",
                    if dup_th.is_none() {
                        Threshold::Dup.what()
                    } else {
                        Threshold::Flag.what()
                    }
                ));
                auto_accept = false;
            }
            if dup_th.is_none() && flag_th.is_none() {
                // Nothing would read a vector: do not ask for any.
                embedder = None;
            }
        }
    }
    for line in &report.semantic_off {
        eprintln!("precheck: {line}");
    }
    // Blind before the first candidate is read: nothing will compare a
    // statement with what the graph holds. The mid-run failure is the same
    // condition found later, and the decision loop reads both.
    //
    // An index with nothing in it is the same condition by another route:
    // the server answers and the thresholds are set, but no live fact has
    // a vector, so no candidate can be compared with the graph (a fork, a
    // restored backup before its first `embed`, a rebuild that failed).
    // Partial coverage is reported and does not hold: a fact minted by one
    // pass has no vector until the next `embed`, so "any gap" would hold
    // every second pass of an ordinary night.
    let (live_facts, unvectored): (i64, i64) = conn.query_row(
        "SELECT COUNT(*),
                SUM(f.id NOT IN (SELECT fact_id FROM vec_fact))
           FROM fact_current f",
        [],
        |r| Ok((r.get(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0))),
    )?;
    report.unvectored_live_facts = unvectored as usize;
    let index_empty = live_facts > 0 && unvectored == live_facts;
    if require_semantic && embedder.is_some() && index_empty {
        report.semantic_off.push(format!(
            "none of the {live_facts} live fact(s) has a vector, so no candidate can be \
             compared with the graph — nothing is accepted or minted until `mecha-graph embed` \
             has run"
        ));
    }
    let blind_at_start = require_semantic
        && (embedder.is_none() || dup_th.is_none() || flag_th.is_none() || index_empty);
    if blind_at_start {
        auto_accept = false;
    }
    // The fold band: both ends must be this model's.
    let fold_band = rest_th.zip(dup_th);
    // Ordered confidence DESC, so the items past the cap — the ones that
    // never get triaged — would be precisely the lowest-confidence tail
    // (the hardcoded-0.5 bee class). Truncation must be loud: a silently
    // shrunken scan reads exactly like a drained queue.
    const SCAN_CAP: i64 = 10_000;
    let candidates = fact::pending_candidates(conn, SCAN_CAP)?;
    if candidates.len() as i64 == SCAN_CAP {
        // The nightlies ALERT on this line: keep the string in step with
        // their grep.
        eprintln!(
            "precheck: queue at or past the {SCAN_CAP}-item scan cap — \
             the lowest-confidence tail is NOT being triaged"
        );
    }
    report.scanned = candidates.len();
    if candidates.is_empty() {
        return Ok(report);
    }
    // The recurrence pool, read once: minting and the triage tally must see
    // the same list, and the pool — every one-off reject, permanently — is
    // the one set here that grows without bound. Minting writes nodes, never
    // candidates, so the list is still exact when the tally reads it.
    let pool = recurrence_pool_subjects(conn)?;
    // Mint before the loop so this pass's resolve/dedup tiers already see
    // the new nodes.
    report.subjects_minted = mint_recurring_subjects(conn, &pool, dry_run)?;

    // Live facts, keyed for the deterministic tiers.
    let mut stmt = conn.prepare(
        "SELECT id, uid, subject_id, predicate, object_id, object_value, statement
         FROM fact_current",
    )?;
    let live: Vec<LiveFact> = stmt
        .query_map([], |r| {
            let statement: String = r.get(6)?;
            Ok(LiveFact {
                id: r.get(0)?,
                uid: r.get(1)?,
                subject_id: r.get(2)?,
                predicate: r.get(3)?,
                object_id: r.get(4)?,
                object_value: r.get(5)?,
                norm: String::new(),
                statement,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    let live: Vec<LiveFact> = live
        .into_iter()
        .map(|mut f| {
            f.norm = normalize(&f.statement);
            f
        })
        .collect();

    // (subject, predicate, object) triple → fact index; norm statement → idx.
    let mut by_triple: HashMap<(String, String, String), usize> = HashMap::new();
    let mut by_norm: HashMap<(String, String), usize> = HashMap::new();
    let mut by_subject: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, f) in live.iter().enumerate() {
        let obj = f
            .object_id
            .clone()
            .or_else(|| f.object_value.clone())
            .unwrap_or_default();
        by_triple.insert((f.subject_id.clone(), f.predicate.clone(), obj), i);
        by_norm.insert((f.subject_id.clone(), f.norm.clone()), i);
        by_subject.entry(f.subject_id.clone()).or_default().push(i);
    }

    // Rejection memory: normalized statements the OWNER already said no to.
    // Re-extraction (a prompt-version bump re-queues every episode) would
    // otherwise resurrect rejected claims — an identical sentence
    // re-proposed is not new evidence, it is the same extraction happening
    // again. Machine rejections (reason 'precheck: …') are deliberately
    // excluded: a dup-in-queue reject shares its norm with the surviving
    // twin, and counting it as memory would kill the survivor next sweep.
    let mut rejected_stmt = conn.prepare(
        "SELECT COALESCE(json_extract(payload, '$.statement'), '')
         FROM fact_candidate
         WHERE status = 'rejected'
           AND COALESCE(reject_reason, '') NOT LIKE 'precheck:%'",
    )?;
    let rejected_norms: std::collections::HashSet<String> = rejected_stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .filter_map(|s| s.ok())
        .map(|s| normalize(&s))
        .filter(|n| !n.is_empty())
        .collect();
    drop(rejected_stmt);

    // Semantic rejection memory (review-on-use §5): vectors of HUMAN-
    // rejected statements, built incrementally by `mecha-graph embed`. The exact
    // set above catches re-proposals verbatim; this catches the paraphrase
    // — same claim, different words — at the same 0.97 threshold the
    // live-fact dedup earned. Human rejects only, enforced at index build.
    let mut rejected_vecs: Vec<(String, Vec<f32>)> = Vec::new();
    if embedder.is_some() && dup_th.is_some() {
        crate::embed::ensure_vec_rejected(conn)?;
        let mut stmt = conn.prepare(
            "SELECT COALESCE(json_extract(c.payload, '$.statement'), ''), v.embedding
             FROM vec_rejected v JOIN fact_candidate c ON c.id = v.candidate_id",
        )?;
        let rows = stmt.query_map([], |r| {
            let stmt_text: String = r.get(0)?;
            let v = match r.get_ref(1)? {
                rusqlite::types::ValueRef::Text(t) => serde_json::from_slice::<Vec<f32>>(t).ok(),
                rusqlite::types::ValueRef::Blob(b) => Some(
                    b.as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_le_bytes(*c))
                        .collect(),
                ),
                _ => None,
            };
            Ok((stmt_text, v))
        })?;
        for row in rows {
            let (t, v) = row?;
            if let Some(v) = v {
                rejected_vecs.push((t, v));
            }
        }
    }

    // Stored fact embeddings (statement vectors, search_document space).
    // LIVE facts only: `vec_fact` keeps a row for every fact ever embedded,
    // so an unconstrained load lets a RETRACTED belief block its own
    // re-learning — a candidate resembling a corrected, decayed or
    // invalidated fact would be auto-rejected as a dup of something we no
    // longer believe, silently and forever. `fact_current` is also
    // positive-only, which is right here: a candidate is not a duplicate
    // of its own negation (contradictions have their own tier below).
    // Matches the deterministic tiers, which already read fact_current.
    let mut fact_vecs: HashMap<i64, Vec<f32>> = HashMap::new();
    if embedder.is_some() {
        let mut stmt = conn.prepare(
            "SELECT v.fact_id, v.embedding FROM vec_fact v
             JOIN fact_current f ON f.id = v.fact_id",
        )?;
        let rows = stmt.query_map([], |r| {
            let raw = r.get_ref(1)?;
            let v = match raw {
                rusqlite::types::ValueRef::Blob(b) if b.len() % 4 == 0 => Some(
                    b.as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_le_bytes(*c))
                        .collect::<Vec<f32>>(),
                ),
                rusqlite::types::ValueRef::Text(t) => serde_json::from_slice(t).ok(),
                _ => None,
            };
            Ok((r.get::<_, i64>(0)?, v))
        })?;
        for row in rows {
            let (id, v) = row?;
            if let Some(v) = v {
                fact_vecs.insert(id, v);
            }
        }
    }

    // Embed every candidate statement in one batch (document space, matching
    // vec_fact). Failure degrades to the deterministic tiers only.
    let statements: Vec<String> = candidates
        .iter()
        .map(|c| {
            candidate_str(c, "statement")
                .or_else(|| candidate_str(c, "what"))
                .unwrap_or_default()
        })
        .collect();
    // Chunked, because one request carrying the whole queue is how the
    // semantic tier silently died: a single 8,000-statement batch, and
    // `Embedder::embed` splits only on context overflow — a timeout or a
    // 5xx was swallowed into `vec![None]` and the run printed
    // `semantic-dup 0 · dup-in-queue 0` for a week, indistinguishable from
    // a clean queue. A failed chunk now announces itself, marks the report,
    // and stops asking (one timeout, not one per remaining chunk).
    const EMBED_CHUNK: usize = 256;
    // Candidates whose statement was cut to fit: no vector, no auto-accept.
    let mut cut_cands: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut capped_cands: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let cand_vecs: Vec<Option<Vec<f32>>> = match embedder {
        // `require_semantic` asks for the vectors whatever the store holds:
        // with no embedded live fact and no auto-accept this batch was once
        // skipped, and the intra-queue twin check and the rejection memory —
        // which need no live fact — went with it, silently (review of #33).
        Some(e) if !fact_vecs.is_empty() || auto_accept_asked || require_semantic => {
            let mut out: Vec<Option<Vec<f32>>> = Vec::with_capacity(statements.len());
            for chunk in statements.chunks(EMBED_CHUNK) {
                if report.semantic_skipped {
                    out.extend(std::iter::repeat_with(|| None).take(chunk.len()));
                    continue;
                }
                match e.embed_noting_cuts(chunk, crate::embed::EmbedTask::Document) {
                    Ok((vs, cut)) => {
                        let base = out.len();
                        for (i, v) in vs.into_iter().enumerate() {
                            if let Some(c) = cut.iter().find(|c| c.index == i) {
                                cut_cands.insert(base + i);
                                if c.by_cap {
                                    capped_cands.insert(base + i);
                                }
                                out.push(None);
                            } else {
                                out.push(Some(v));
                            }
                        }
                    }
                    Err(err) => {
                        eprintln!(
                            "precheck: embedding failed after {} of {} statements ({err}) — \
                             SEMANTIC TIERS OFF for the rest of this run",
                            out.len(),
                            statements.len()
                        );
                        report.semantic_skipped = true;
                        out.extend(std::iter::repeat_with(|| None).take(chunk.len()));
                    }
                }
            }
            out
        }
        _ => vec![None; candidates.len()],
    };
    report.cut_statements = cut_cands.len();
    report.capped_statements = capped_cands.len();

    // Triage: how many claims have named each subject.
    // Keyed in Rust, with the SAME key the lookup uses: SQLite's `lower`
    // folds ASCII only and its `trim` strips spaces only, so a SQL-side key
    // lost every count for a name opening on a non-ASCII capital — a
    // recurring "Émile" read as a one-off.
    // Counted over minting's own pool (see `recurrence_pool_subjects`).
    let mut subject_mentions: HashMap<String, usize> = HashMap::new();
    if triage {
        for s in &pool {
            *subject_mentions.entry(s.trim().to_lowercase()).or_default() += 1;
        }
    }

    // Queue-local dedup state (first occurrence wins).
    let mut seen_triple: HashSet<(String, String, String)> = HashSet::new();
    let mut seen_norm: HashSet<(String, String)> = HashSet::new();
    let mut kept_vecs: HashMap<String, Vec<(i64, Vec<f32>)>> = HashMap::new(); // subject → kept candidate vectors

    // Commitment triage state. Commitments used to `continue` past every
    // tier — no dedup, no rejection memory, no staleness — so the queue
    // grew monotonically and a PROMPT_VERSION bump re-proposed the whole
    // history (730 pending at 19% accept, 49 exact duplicates). They still
    // never auto-ACCEPT (a wrong task on the GTD board costs attention
    // daily), but repeats and dead deadlines are machine-disposable.
    // Machine rejects are excluded for the same reason `rejected_norms`
    // excludes them: this sweep's own duplicate-rejections would otherwise
    // enter the judged set on the NEXT sweep and kill the surviving twin —
    // reject one copy as "duplicate of X", then reject X itself as
    // "already reviewed". Only a human's verdict is asked-and-answered.
    let judged_commitments: HashSet<String> = {
        let mut stmt = conn.prepare(
            "SELECT COALESCE(json_extract(payload, '$.what'), '') FROM fact_candidate
             WHERE json_extract(payload, '$.kind') = 'commitment' AND status != 'proposed'
               AND COALESCE(reject_reason, '') NOT LIKE 'precheck:%'",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.filter_map(|w| w.ok())
            .map(|w| normalize(&w))
            .filter(|w| !w.is_empty())
            .collect()
    };
    let mut seen_commitments: HashSet<String> = HashSet::new();
    let today: String = conn.query_row("SELECT date('now')", [], |r| r.get(0))?;
    let stale_floor: String = conn.query_row(
        "SELECT datetime('now', ?1)",
        params![format!("-{COMMITMENT_STALE_DAYS} days")],
        |r| r.get(0),
    )?;

    for (ci, c) in candidates.iter().enumerate() {
        let is_commitment = c.payload.get("kind").and_then(|k| k.as_str()) == Some("commitment");
        if is_commitment {
            let what_norm = normalize(&statements[ci]);
            let reject = |reason: &str| -> Result<()> {
                if !dry_run {
                    fact::reject_candidate_opts(conn, c.id, reason, false)?;
                }
                Ok(())
            };
            if !what_norm.is_empty() && judged_commitments.contains(&what_norm) {
                reject("precheck: commitment already reviewed — asked and answered")?;
                report.commitment_dup += 1;
                continue;
            }
            if !what_norm.is_empty() && !seen_commitments.insert(what_norm) {
                reject("precheck: duplicate commitment within the queue")?;
                report.commitment_dup += 1;
                continue;
            }
            // Stale: the due date passed, or the source episode is older
            // than COMMITMENT_STALE_DAYS and nobody accepted it — but a
            // commitment carrying a live FUTURE due date is not stale
            // however old its episode: "submit the grant by December"
            // extracted six weeks ago is exactly the reminder worth
            // keeping. The due date is read char-safely (`get`, not a
            // byte slice — model-supplied text can put a multibyte char
            // anywhere) and only when it leads with a year; a `when` like
            // "next week" never marks anything stale.
            let due_date = candidate_str(c, "when").and_then(|w| {
                let d = w.get(..10)?.to_string();
                d.as_bytes()[..4]
                    .iter()
                    .all(u8::is_ascii_digit)
                    .then_some(d)
            });
            let due_passed = due_date
                .as_deref()
                .map(|d| d < &today[..10])
                .unwrap_or(false);
            let due_future = due_date
                .as_deref()
                .map(|d| d >= &today[..10])
                .unwrap_or(false);
            let episode_old = !due_future
                && match c.episode_id {
                    Some(eid) => conn
                        .query_row(
                            "SELECT occurred_at FROM episode WHERE id = ?1",
                            params![eid],
                            |r| r.get::<_, String>(0),
                        )
                        .optional()?
                        .map(|at| at < stale_floor)
                        .unwrap_or(false),
                    None => false,
                };
            if due_passed || episode_old {
                reject(if due_passed {
                    "precheck: stale commitment — its due date passed unaccepted"
                } else {
                    "precheck: stale commitment — episode past the staleness window, never accepted"
                })?;
                report.commitment_stale += 1;
                continue;
            }
            report.left_for_review += 1;
            continue;
        }
        let statement = &statements[ci];
        let norm = normalize(statement);
        let raw_predicate = candidate_str(c, "predicate").unwrap_or_default();
        // Canonicalize before ANY predicate-keyed lane: the queue clusters
        // on the payload predicate, and raw extractor spellings mint tiny
        // classes with no history — 661 tail clusters averaging two items.
        // Read-only lookup: a queue sweep must never register extractor
        // typos as vocabulary. The original spelling rides along in
        // `predicate_was`, because a rewrite that keeps no record of what
        // it rewrote cannot be audited.
        // Every payload write in this pass compounds into ONE value —
        // rebuilding from `c.payload` per lane let a later annotation
        // silently revert an earlier lane's edit (last write wins, with
        // stale data: the same shape as the indexes-outlive-row-state bugs).
        let mut live_payload = c.payload.clone();
        let predicate = if raw_predicate.is_empty() {
            raw_predicate.clone()
        } else {
            fact::resolve_predicate(conn, &raw_predicate)?
        };
        if predicate != raw_predicate {
            if let serde_json::Value::Object(map) = &mut live_payload {
                map.insert(
                    "predicate".into(),
                    serde_json::Value::String(predicate.clone()),
                );
                map.insert(
                    "predicate_was".into(),
                    serde_json::Value::String(raw_predicate.clone()),
                );
            }
            if !dry_run {
                fact::update_candidate_payload(conn, c.id, &live_payload)?;
            }
            report.predicate_canonicalized += 1;
        }
        if !norm.is_empty() && rejected_norms.contains(&norm) {
            if !dry_run {
                fact::reject_candidate_opts(
                    conn,
                    c.id,
                    "precheck: re-proposal of a claim the review already rejected",
                    false,
                )?;
            }
            report.rejected_dup += 1;
            continue;
        }
        if let Some(cv) = &cand_vecs[ci] {
            if let (Some((sim, what)), Some(dup)) = (nearest_rejected(cv, &rejected_vecs), dup_th) {
                if sim >= dup {
                    if !dry_run {
                        fact::reject_candidate_opts(
                            conn,
                            c.id,
                            &format!(
                                "precheck: paraphrase of a claim the review already rejected (cosine {sim:.3} to '{what}')"
                            ),
                            false,
                        )?;
                    }
                    report.rejected_semantic += 1;
                    continue;
                }
            }
        }
        if EPHEMERAL_PREDICATES.contains(&predicate.as_str()) {
            if !dry_run {
                fact::reject_candidate_opts(
                    conn,
                    c.id,
                    "precheck: conversational recap — the episode already captures this",
                    false,
                )?;
            }
            report.ephemeral_rejected += 1;
            continue;
        }
        // Event-vs-property typing: a past-anchored statement under a
        // property predicate is a true sentence and a wrong fact — the
        // episode already holds the event. Same doctrine as the recap lane,
        // one level up: the predicate promised a property and the statement
        // delivered a moment.
        if eventive_under_property(&predicate, statement) {
            if !dry_run {
                fact::reject_candidate_opts(
                    conn,
                    c.id,
                    "precheck: eventive statement under a property predicate — true of a moment, and the episode already captures it",
                    false,
                )?;
            }
            report.eventive_rejected += 1;
            continue;
        }
        // Subject healing: staging resolved the subject against the graph of
        // its day, and a later merge can make a then-ambiguous name resolve.
        // When the staged subject is empty, re-detect against today's graph
        // and persist the binding — unambiguous detections only; ambiguity
        // still belongs to the human path.
        let mut subject_name = candidate_str(c, "subject").unwrap_or_default();
        // A subject healed in THIS pass was never counted — not by the
        // mention tally, not by `mint_recurring_subjects` — so the one-off
        // lane would read three healed claims about one name as three
        // one-offs, on the very pass before minting would have caught them.
        let mut healed_this_pass = false;
        if subject_name.trim().is_empty() && !statement.is_empty() {
            let (detected, _ambiguous) = crate::router::detect_entities(conn, statement)?;
            let identity = detected
                .iter()
                .find(|d| d.node_type == "person")
                .or_else(|| detected.first())
                .map(|d| d.name.clone());
            // A known entity wins; failing that, the statement's own noun
            // phrase — a topic-shaped subject, marked as such so nobody
            // mistakes it for a resolved identity. Owner-binding is the
            // LAST rung and only for Bee's fact API: those claims are about
            // the wearer by contract, and a verb-first sentence with no
            // subject noun ("Takes propranolol before presentations")
            // implies the owner. Marked subject_implied — whether the claim
            // is TRUE stays review's question, since the wearable credits
            // unknown speakers to the owner; but an unaddressable claim can
            // never even be judged.
            let (found, marker) = match identity {
                Some(name) => (Some(name), "subject_backfilled"),
                None => match crate::router::subject_phrase(statement) {
                    Some(p) => (Some(p), "subject_phrase"),
                    None if c.proposed_by.as_deref() == Some("bee:suggested") => {
                        (graph::owner_node(conn)?.map(|n| n.name), "subject_implied")
                    }
                    None => (None, ""),
                },
            };
            if let Some(name) = found {
                if let serde_json::Value::Object(map) = &mut live_payload {
                    map.insert("subject".into(), serde_json::Value::String(name.clone()));
                    map.insert(marker.into(), serde_json::Value::Bool(true));
                }
                if !dry_run {
                    fact::update_candidate_payload(conn, c.id, &live_payload)?;
                }
                match marker {
                    "subject_backfilled" => report.subject_backfilled += 1,
                    "subject_phrase" => report.subject_phrased += 1,
                    _ => report.subject_implied += 1,
                }
                subject_name = name;
                healed_this_pass = true;
            }
        }
        // One resolve serves both questions: exactly one match is an
        // identity; zero (not merely ambiguous) is what the one-off lane asks.
        let subject_matches = graph::resolve_entity_all(conn, &subject_name)?;
        let subject_known = !subject_matches.is_empty();
        let subject_id = (subject_matches.len() == 1).then(|| subject_matches[0].id.clone());
        // Dedup scope: the resolved node id when we have one, else the
        // literal subject string. Identical statements are duplicates
        // whether or not we know who "The Windmill River" is — gating
        // dedup on resolution left the unresolvable majority of the queue
        // completely undeduplicated.
        let subject_key = subject_id
            .clone()
            .unwrap_or_else(|| format!("~{}", subject_name.trim().to_lowercase()));

        // Tier 1 (resolved subjects only): exact duplicate of a live fact.
        let mut triple: Option<(String, String, String)> = None;
        if let Some(sid) = &subject_id {
            let object_id = match candidate_str(c, "object") {
                Some(o) if !o.is_empty() => resolve_unique(conn, &o)?,
                _ => None,
            };
            let obj_key = object_id
                .or_else(|| candidate_str(c, "object_value"))
                .unwrap_or_default();
            let t = (sid.clone(), predicate.clone(), obj_key);
            let norm_key = (sid.clone(), norm.clone());
            let dup_idx = (!t.2.is_empty())
                .then(|| by_triple.get(&t))
                .flatten()
                .or_else(|| (!norm.is_empty()).then(|| by_norm.get(&norm_key)).flatten());
            if let Some(&i) = dup_idx {
                if !dry_run {
                    bump_observation(conn, live[i].id)?;
                    fact::reject_candidate_opts(
                        conn,
                        c.id,
                        &format!(
                            "precheck: duplicate of fact {} (observation bumped)",
                            live[i].uid
                        ),
                        false,
                    )?;
                }
                report.dup_of_fact += 1;
                continue;
            }
            triple = Some(t);
        }

        // Tier 2: duplicate within the queue — ALL candidates, resolved or not.
        let norm_key = (subject_key.clone(), norm.clone());
        if (triple
            .as_ref()
            .map(|t| !t.2.is_empty() && !seen_triple.insert(t.clone()))
            .unwrap_or(false))
            || (!norm.is_empty() && !seen_norm.insert(norm_key))
        {
            if !dry_run {
                fact::reject_candidate_opts(
                    conn,
                    c.id,
                    "precheck: duplicate within the queue",
                    false,
                )?;
            }
            report.dup_in_queue += 1;
            continue;
        }

        // Tier 3: semantic duplicate / similar. Fact comparison needs a
        // resolved subject; candidate-vs-candidate works for everyone via
        // the subject_key grouping.
        let mut flagged_similar: Option<(f64, String)> = None;
        // The live fact this candidate would fold into, when the triage
        // lane runs and the match passes `is_restatement`. Decided after the
        // contradiction tier: a fold must never swallow a conflict.
        let mut fold_target: Option<usize> = None;
        if let Some(cv) = &cand_vecs[ci] {
            let mut best: Option<(f64, String, Option<usize>)> = None; // (sim, statement, live idx)
            if let Some(sid) = &subject_id {
                for &i in by_subject.get(sid).map(|v| v.as_slice()).unwrap_or(&[]) {
                    if let Some(fv) = fact_vecs.get(&live[i].id) {
                        let sim = cosine(cv, fv);
                        if best.as_ref().map(|b| sim > b.0).unwrap_or(true) {
                            best = Some((sim, live[i].statement.clone(), Some(i)));
                        }
                    }
                }
            }
            let fold_lane = triage && c.proposed_by.as_deref() == Some("llm");
            if let Some(band) = fold_band.filter(|_| fold_lane) {
                if let Some((sim, _, Some(i))) = &best {
                    let f = &live[*i];
                    let cand_object = match candidate_str(c, "object") {
                        Some(o) if !o.trim().is_empty() => {
                            Some(resolve_unique(conn, &o)?.unwrap_or_else(|| normalize(&o)))
                        }
                        _ => candidate_str(c, "object_value").map(|v| normalize(&v)),
                    };
                    let fact_object = f
                        .object_id
                        .clone()
                        .or_else(|| f.object_value.as_deref().map(normalize));
                    if is_restatement(
                        *sim,
                        band,
                        &predicate,
                        &f.predicate,
                        cand_object.as_deref().filter(|o| !o.is_empty()),
                        fact_object.as_deref().filter(|o| !o.is_empty()),
                        norm.split_whitespace().count(),
                        f.norm.split_whitespace().count(),
                    ) && !negated(&norm)
                    {
                        fold_target = Some(*i);
                    }
                }
            }
            for (kid, kv) in kept_vecs
                .get(&subject_key)
                .map(|v| v.as_slice())
                .unwrap_or(&[])
            {
                let sim = cosine(cv, kv);
                if best.as_ref().map(|b| sim > b.0).unwrap_or(true) {
                    best = Some((sim, format!("candidate #{kid}"), None));
                }
            }
            match best {
                Some((sim, what, idx)) if dup_th.is_some_and(|dup| sim >= dup) => {
                    if !dry_run {
                        if let Some(i) = idx {
                            bump_observation(conn, live[i].id)?;
                        }
                        fact::reject_candidate_opts(
                            conn,
                            c.id,
                            &format!("precheck: semantic duplicate of {what} (cosine {sim:.3})"),
                            false,
                        )?;
                    }
                    report.semantic_dup += 1;
                    continue;
                }
                Some((sim, what, _)) if flag_th.is_some_and(|flag| sim >= flag) => {
                    flagged_similar = Some((sim, what));
                }
                _ => {}
            }
        }

        // Dedup is done; contradictions and auto-accept need identity.
        let Some(subject_id) = subject_id else {
            // Triage: a subject the graph knows NOTHING about (not merely
            // ambiguous — an ambiguous name is a known one) and that almost
            // no other claim names. The recurrence bar is the minting bar,
            // so this lane and `mint_recurring_subjects` partition the
            // unknown names between them: three mentions earns a node, fewer
            // is a passing mention. Bare pronouns never earn one.
            if triage && !healed_this_pass && c.proposed_by.as_deref() == Some("llm") {
                let key = subject_name.trim().to_lowercase();
                // NEVER_AUTO: a social-standing claim faces a human even
                // when nobody knows its subject yet.
                let one_off = !key.is_empty()
                    && !OWNER_WORDS.contains(&key.as_str())
                    && !NEVER_AUTO.contains(&predicate.as_str())
                    && !subject_known
                    // A name minting can never mint (too short, too long)
                    // is left for a human rather than counted toward a
                    // node that will not come.
                    && (MINT_STOP.contains(&key.as_str())
                        || (mint_eligible(&key)
                            && subject_mentions.get(&key).copied().unwrap_or(0)
                                < MINT_RECURRENCE));
                if one_off {
                    if !dry_run {
                        fact::reject_candidate_opts(
                            conn,
                            c.id,
                            &format!(
                                "{ONE_OFF_REASON} — known to nothing in the graph and \
                                 named by too few claims to be a recurring thing"
                            ),
                            false,
                        )?;
                    }
                    report.one_off_subject_rejected += 1;
                    report.triage.push(TriageDecision {
                        candidate_id: c.id,
                        lane: "one-off-subject",
                        statement: statement.clone(),
                        detail: subject_name.trim().to_string(),
                    });
                    continue;
                }
            }
            if !dry_run {
                if let Some((sim, what)) = &flagged_similar {
                    if let serde_json::Value::Object(map) = &mut live_payload {
                        map.insert(
                            "precheck_similar_to".into(),
                            serde_json::Value::String(format!("{what} (cosine {sim:.3})")),
                        );
                    }
                    fact::update_candidate_payload(conn, c.id, &live_payload)?;
                }
            }
            if flagged_similar.is_some() {
                report.similar_flagged += 1;
            }
            if let Some(cv) = &cand_vecs[ci] {
                kept_vecs
                    .entry(subject_key)
                    .or_default()
                    .push((c.id, cv.clone()));
            }
            report.left_for_review += 1;
            continue;
        };

        // Tier 4: contradiction on single-valued predicates → must be human-reviewed.
        let mut contradiction = None;
        if SINGLE_VALUED.contains(&predicate.as_str()) {
            let object_id = match candidate_str(c, "object") {
                Some(o) if !o.is_empty() => resolve_unique(conn, &o)?,
                _ => None,
            };
            for &i in by_subject
                .get(&subject_id)
                .map(|v| v.as_slice())
                .unwrap_or(&[])
            {
                let f = &live[i];
                if f.predicate == predicate && f.object_id.is_some() && f.object_id != object_id {
                    contradiction = Some(f.statement.clone());
                    break;
                }
            }
        }

        // Triage fold: a restatement of a live fact is one more observation
        // of it. After the contradiction tier on purpose — a conflicting
        // claim is exactly what a human must see, however close it embeds.
        if let (Some(i), None) = (fold_target, &contradiction) {
            if !dry_run {
                fold_observation(conn, live[i].id, c.episode_id, c.confidence)?;
                fact::reject_candidate_opts(
                    conn,
                    c.id,
                    &format!(
                        "{FOLD_REASON} {} folded in (observation recorded)",
                        live[i].uid
                    ),
                    false,
                )?;
            }
            report.restatement_folded += 1;
            report.triage.push(TriageDecision {
                candidate_id: c.id,
                lane: "fold",
                statement: statement.clone(),
                detail: live[i].statement.clone(),
            });
            continue;
        }

        // Annotate the payload so the TUI detail pane shows why it's held.
        if !dry_run && (flagged_similar.is_some() || contradiction.is_some()) {
            if let serde_json::Value::Object(map) = &mut live_payload {
                if let Some((sim, what)) = &flagged_similar {
                    map.insert(
                        "precheck_similar_to".into(),
                        serde_json::Value::String(format!("{what} (cosine {sim:.3})")),
                    );
                }
                if let Some(existing) = &contradiction {
                    map.insert(
                        "precheck_contradicts".into(),
                        serde_json::Value::String(existing.clone()),
                    );
                }
            }
            fact::update_candidate_payload(conn, c.id, &live_payload)?;
        }
        // Flagged and contradicted candidates stay in the queue, so they
        // must join the kept-vector pool like every other survivor — these
        // two exits used to skip the push, which made everything they held
        // invisible to the intra-queue semantic dedup for the rest of the
        // sweep: the near-duplicate of a near-duplicate sailed through.
        if contradiction.is_some() || flagged_similar.is_some() {
            if let Some(cv) = &cand_vecs[ci] {
                kept_vecs
                    .entry(subject_key.clone())
                    .or_default()
                    .push((c.id, cv.clone()));
            }
        }
        if contradiction.is_some() {
            report.contradiction_flagged += 1;
            report.left_for_review += 1;
            continue;
        }
        if flagged_similar.is_some() {
            report.similar_flagged += 1;
            report.left_for_review += 1;
            continue;
        }

        // Tier 5: clean and novel — auto-accept durable relations, plus
        // whatever the autonomy ladder has earned: trusted classes accept
        // outright; sampled classes accept 9-in-10 and hold a spot-check
        // (candidate id mod 10 — deterministic, so re-runs agree).
        let rung_ok = if auto_accept {
            let (key, commitment) = cluster_key(&c.payload);
            if commitment {
                false
            } else {
                match crate::ladder::get_rung(conn, c.proposed_by.as_deref().unwrap_or("?"), &key)?
                {
                    crate::ladder::Rung::Trusted => true,
                    crate::ladder::Rung::Sampled => c.id % 10 != 0,
                    crate::ladder::Rung::Staged => false,
                }
            }
        } else {
            false
        };
        // The day-one durable allowlist additionally requires a supported
        // verification verdict — the vet judge saw the claim BESIDE its
        // origin evidence and its relation label, which is the only tier
        // that catches an extractor mistype wearing a durable predicate
        // ("Ada read 'Big Red Barn'" typed as authored would auto-enter
        // otherwise; a lexical lane cannot see that). Ladder rungs are
        // exempt: Trusted/Sampled were EARNED from the owner's own verdict
        // history, and vet-gating them would demote what review promoted.
        let vetted_supported = || -> Result<bool> {
            let ok: bool = conn.query_row(
                "SELECT COUNT(*) > 0 FROM agent_verdict
                 WHERE candidate_id = ?1 AND mechanism = 'verification' AND verdict = 'supported'",
                params![c.id],
                |r| r.get(0),
            )?;
            Ok(ok)
        };
        // Matched on the (proposer, predicate) class, never the predicate
        // alone — a strong predicate from a weak proposer is a weak claim.
        let durable_class = DURABLE_CLASSES
            .contains(&(c.proposed_by.as_deref().unwrap_or("?"), predicate.as_str()));
        let blind = blind_at_start || (require_semantic && report.semantic_skipped);
        let auto_ok = auto_accept
            && !blind
            && !cut_cands.contains(&ci)
            && !NEVER_AUTO.contains(&predicate.as_str())
            && (rung_ok || (durable_class && vetted_supported()?));
        if auto_ok && dry_run {
            report.auto_accepted += 1; // resolvable + conflict-free would accept
        } else if auto_ok {
            // Auto-lane: no human looked at this fact — not verified/user.
            match fact::accept_candidate_opts(conn, c.id, false, false) {
                Ok(_) => {
                    report.auto_accepted += 1;
                    if let Some(cv) = &cand_vecs[ci] {
                        kept_vecs
                            .entry(subject_key.clone())
                            .or_default()
                            .push((c.id, cv.clone()));
                    }
                    continue;
                }
                Err(_) => {
                    report.left_for_review += 1; // e.g. unknown predicate — human path
                }
            }
        } else if is_commitment {
            // Commitments stay a queue: a claim on the owner's attention
            // is reviewed as a task, deliberately — not discovered
            // mid-retrieval after the due date passed.
            report.left_for_review += 1;
        } else if cut_cands.contains(&ci) {
            // "Clean and novel" is what a shadow mint rests on, and a
            // statement the dup lane could not compare whole is neither
            // known clean nor known novel: held for a person, not minted
            // (found on review — its fragment matched a live fact).
            report.left_for_review += 1;
        } else if blind {
            // Neither lane: an accept and a mint both rest on the flag tier
            // having found nothing, and it did not look. Counted in a dry
            // run too, which must report what the real run would do.
            report.left_for_review += 1;
            report.held_blind += 1;
        } else if dry_run {
            report.shadow_minted += 1; // resolvable would mint
        } else {
            // Review-on-use (docs/REVIEW-ON-USE.md): clean, novel, and
            // nothing earned an accept — the fact goes live as SHADOW
            // (rank-discounted, labeled unreviewed) and earns its human
            // verdict when a query pulls it, not while it sits here.
            // A mint refusal means the subject would not resolve; binding
            // a name the graph does not know is human work, so the
            // candidate stays queued.
            match fact::mint_shadow_candidate(conn, c.id) {
                Ok(_) => report.shadow_minted += 1,
                Err(_) => report.left_for_review += 1,
            }
        }
        if let Some(cv) = &cand_vecs[ci] {
            kept_vecs
                .entry(subject_key)
                .or_default()
                .push((c.id, cv.clone()));
        }
    }
    Ok(report)
}

// ─── Live-fact near-duplicate pass (`mecha-graph dedupe-facts`) ─────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct FactDupPair {
    pub keep_uid: String,
    pub keep_statement: String,
    pub drop_uid: String,
    pub drop_statement: String,
    pub similarity: f64,
}

/// Near-duplicate live facts on the same subject. `exact` compares
/// punctuation/case-normalized statements for equality — the only tier safe
/// to auto-apply (embeddings score "attended X on 03-31" vs "on 04-02" as
/// near-identical, but those are different events). Non-exact uses stored
/// statement embeddings (no ollama round-trip). Keep side: more
/// observations, then newer. Never applies anything — callers list, or
/// supersede the `drop_uid`s explicitly.
pub fn live_fact_dups(conn: &Connection, threshold: f64, exact: bool) -> Result<Vec<FactDupPair>> {
    let mut stmt = conn.prepare(
        "SELECT f.id, f.uid, f.subject_id, f.statement, f.observation_count,
                f.ingested_at, v.embedding
         FROM fact_current f LEFT JOIN vec_fact v ON v.fact_id = f.id",
    )?;
    struct Row {
        uid: String,
        subject: String,
        statement: String,
        observations: i64,
        ingested: String,
        vec: Vec<f32>,
    }
    let rows: Vec<Row> = stmt
        .query_map([], |r| {
            let raw = r.get_ref(6)?;
            let vec = match raw {
                rusqlite::types::ValueRef::Blob(b) if b.len() % 4 == 0 => b
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| f32::from_le_bytes(*c))
                    .collect(),
                rusqlite::types::ValueRef::Text(t) => serde_json::from_slice(t).unwrap_or_default(),
                _ => Vec::new(), // includes NULL from the LEFT JOIN
            };
            Ok(Row {
                uid: r.get(1)?,
                subject: r.get(2)?,
                statement: r.get(3)?,
                observations: r.get(4)?,
                ingested: r.get(5)?,
                vec,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;

    let mut by_subject: HashMap<&str, Vec<&Row>> = HashMap::new();
    for r in rows.iter().filter(|r| exact || !r.vec.is_empty()) {
        by_subject.entry(r.subject.as_str()).or_default().push(r);
    }

    let norms: HashMap<&str, String> = rows
        .iter()
        .map(|r| (r.uid.as_str(), normalize(&r.statement)))
        .collect();
    let mut pairs = Vec::new();
    for group in by_subject.values() {
        for i in 0..group.len() {
            for j in (i + 1)..group.len() {
                let sim = if exact {
                    let (a, b) = (&norms[group[i].uid.as_str()], &norms[group[j].uid.as_str()]);
                    if a.is_empty() || a != b {
                        continue;
                    }
                    1.0
                } else {
                    cosine(&group[i].vec, &group[j].vec)
                };
                if sim < threshold {
                    continue;
                }
                // Keep more-observed, then newer.
                let keep_i = match group[i].observations.cmp(&group[j].observations) {
                    std::cmp::Ordering::Greater => true,
                    std::cmp::Ordering::Less => false,
                    std::cmp::Ordering::Equal => group[i].ingested >= group[j].ingested,
                };
                let (keep, drop) = if keep_i {
                    (group[i], group[j])
                } else {
                    (group[j], group[i])
                };
                pairs.push(FactDupPair {
                    keep_uid: keep.uid.clone(),
                    keep_statement: keep.statement.clone(),
                    drop_uid: drop.uid.clone(),
                    drop_statement: drop.statement.clone(),
                    similarity: sim,
                });
            }
        }
    }
    pairs.sort_by(|a, b| {
        b.similarity
            .partial_cmp(&a.similarity)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(pairs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_memory;
    use crate::graph::{upsert_node, Node};

    /// Stage under a chosen proposer. The durable lane is keyed on the
    /// (proposer, predicate) class, so a test exercising it has to say who
    /// proposed — `stage`'s "test" is deliberately not on the allowlist.
    fn stage_by(
        conn: &Connection,
        proposer: &str,
        subject: &str,
        predicate: &str,
        object: Option<&str>,
        statement: &str,
    ) -> i64 {
        let p = fact::ProposedFact {
            subject: subject.into(),
            predicate: predicate.into(),
            object: object.map(Into::into),
            object_value: None,
            statement: statement.into(),
            valid_from: None,
            confidence: Some(0.9),
            tags: None,
            ..Default::default()
        };
        fact::propose_fact(conn, &p, proposer, None).unwrap()
    }

    fn stage(
        conn: &Connection,
        subject: &str,
        predicate: &str,
        object: Option<&str>,
        statement: &str,
    ) -> i64 {
        let p = fact::ProposedFact {
            subject: subject.into(),
            predicate: predicate.into(),
            object: object.map(Into::into),
            object_value: None,
            statement: statement.into(),
            valid_from: None,
            confidence: Some(0.9),
            tags: None,
            ..Default::default()
        };
        fact::propose_fact(conn, &p, "test", None).unwrap()
    }

    /// Stage a candidate under a named proposer, and file the vet witness
    /// the durable lane requires.
    fn stage_as(conn: &Connection, proposer: &str, predicate: &str, statement: &str) -> i64 {
        let p = fact::ProposedFact {
            subject: "Nadia".into(),
            predicate: predicate.into(),
            object: Some("Aim 2".into()),
            object_value: None,
            statement: statement.into(),
            valid_from: None,
            confidence: Some(0.9),
            tags: None,
            ..Default::default()
        };
        let id = fact::propose_fact(conn, &p, proposer, None).unwrap();
        conn.execute(
            "INSERT INTO agent_verdict (candidate_id, mechanism, verdict, basis)
             VALUES (?1, 'verification', 'supported', 'test witness')",
            params![id],
        )
        .unwrap();
        id
    }

    /// The durable lane is keyed on the CLASS, not the predicate.
    ///
    /// It was predicate-only, and safe only by accident: every producer of
    /// the original seven happened to be `llm`. Extending the list exposed
    /// it — `related_to` reads as a 61% class until you split it by
    /// proposer, where `bee:suggested` is 0% over 397 pending items whose
    /// speaker attribution is known to be unreliable. A predicate-keyed
    /// entry would have auto-accepted all of them on a vet witness that
    /// checks the extraction, not the attribution.
    #[test]
    fn the_durable_lane_matches_a_class_not_a_bare_predicate() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("aim2", "project", "Aim 2")).unwrap();

        // Same predicate, same witness, different proposer.
        stage_as(&conn, "llm", "related_to", "Nadia relates to Aim 2.");
        let rep = precheck_pending(&conn, None, true).unwrap();
        assert_eq!(
            rep.auto_accepted, 1,
            "llm/related_to is on the allowlist and vetted — it may enter"
        );

        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("aim2", "project", "Aim 2")).unwrap();
        stage_as(
            &conn,
            "bee:suggested",
            "related_to",
            "Nadia relates to Aim 2.",
        );
        let rep = precheck_pending(&conn, None, true).unwrap();
        assert_eq!(
            rep.auto_accepted, 0,
            "the SAME predicate from an unlisted proposer must still queue"
        );
    }

    #[test]
    fn a_restatement_folds_only_when_nothing_about_it_is_new() {
        let band = (RESTATEMENT_THRESHOLD, SEMANTIC_DUP_THRESHOLD);
        let fold = |sim, cp, fp, co, fo, cw, fw| is_restatement(sim, band, cp, fp, co, fo, cw, fw);
        let (a, b) = (Some("node-a"), Some("node-b"));
        assert!(
            fold(0.92, "advised", "advised", a, a, 4, 6),
            "a shorter paraphrase folds"
        );
        assert!(
            fold(0.92, "uses", "uses", Some("tool x"), Some("tool x"), 5, 5),
            "a text object folds when the text matches"
        );
        assert!(
            !fold(0.95, "uses", "uses", Some("tool x"), Some("tool y"), 5, 5),
            "a different text object is a different claim"
        );
        assert!(
            !fold(0.95, "is", "is", None, None, 5, 5),
            "with no object, the cosine alone is all there is — and it lies"
        );
        assert!(
            !fold(0.89, "advised", "advised", a, a, 4, 6),
            "below the band stays"
        );
        assert!(
            !fold(0.97, "advised", "advised", a, a, 4, 6),
            "the dup tier owns everything from its threshold up"
        );
        assert!(
            !fold(0.95, "advised", "collaborates_with", a, a, 4, 6),
            "another predicate is another claim"
        );
        assert!(
            !fold(0.95, "advised", "advised", a, b, 4, 6),
            "one name apart embeds close and is a different claim"
        );
        assert!(
            !fold(0.95, "advised", "advised", None, a, 4, 6),
            "an unresolved object is not the fact's object"
        );
        assert!(
            !fold(0.95, "advised", "advised", a, a, 7, 6),
            "a longer restatement may carry new detail"
        );
        assert!(
            !fold(0.95, "mentors", "mentors", a, a, 4, 6),
            "social-standing claims always face a human"
        );
    }

    fn stage_llm(conn: &Connection, subject: &str, statement: &str) -> i64 {
        let p = fact::ProposedFact {
            subject: subject.into(),
            predicate: "related_to".into(),
            statement: statement.into(),
            confidence: Some(0.9),
            ..Default::default()
        };
        fact::propose_fact(conn, &p, "llm", None).unwrap()
    }

    fn status_of(conn: &Connection, id: i64) -> String {
        conn.query_row(
            "SELECT status FROM fact_candidate WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn the_one_off_lane_rejects_only_names_nothing_else_knows() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        let known = stage_llm(&conn, "Nadia", "Nadia prefers morning meetings.");
        let one_off = stage_llm(&conn, "Quillon Varga", "Quillon Varga sells kiosks.");
        let pronoun = stage_llm(&conn, "the group", "The group met on Tuesday.");
        let owner = stage_llm(&conn, "user", "The user prefers tea.");
        // Three pending claims make a recurring name: minting's bar.
        stage_llm(&conn, "Oriel Fenn", "Oriel Fenn runs a lab.");
        stage_llm(&conn, "Oriel Fenn", "Oriel Fenn studies bees.");
        let recurring = stage_llm(&conn, "Oriel Fenn", "Oriel Fenn moved labs.");
        let unmintable = stage_llm(
            &conn,
            "the long winding river by the mill",
            "The long winding river by the mill floods in spring.",
        );
        let social = {
            let p = fact::ProposedFact {
                subject: "Tamsin Rook".into(),
                predicate: "colleague_of".into(),
                object: Some("Nadia".into()),
                statement: "Tamsin Rook is a colleague of Nadia.".into(),
                ..Default::default()
            };
            fact::propose_fact(&conn, &p, "llm", None).unwrap()
        };
        let from_elsewhere = {
            let p = fact::ProposedFact {
                subject: "Quillon Varga".into(),
                predicate: "related_to".into(),
                statement: "Quillon Varga repairs kiosks.".into(),
                ..Default::default()
            };
            fact::propose_fact(&conn, &p, "test", None).unwrap()
        };

        // Off by default: the nightly's behaviour does not change. A dry
        // run, so this pass cannot shadow-mint anything the triage pass
        // below is meant to be tested on.
        let r = precheck_pending_opts(&conn, None, false, true).unwrap();
        assert_eq!(r.one_off_subject_rejected, 0);
        assert!(r.triage.is_empty());

        let opts = PrecheckOpts {
            triage: true,
            dry_run: true,
            ..Default::default()
        };
        let r = precheck_pending_with(&conn, None, opts).unwrap();
        let hit: HashSet<i64> = r.triage.iter().map(|d| d.candidate_id).collect();
        assert_eq!(hit, HashSet::from([one_off, pronoun]), "{:?}", r.triage);
        assert_eq!(
            status_of(&conn, one_off),
            "proposed",
            "a dry run writes nothing"
        );

        let r = precheck_pending_with(
            &conn,
            None,
            PrecheckOpts {
                dry_run: false,
                ..opts
            },
        )
        .unwrap();
        assert_eq!(r.one_off_subject_rejected, 2);
        assert_eq!(status_of(&conn, one_off), "rejected");
        assert_eq!(status_of(&conn, pronoun), "rejected");
        for (id, why) in [
            (known, "a resolved subject is never one-off"),
            (owner, "the owner, however spelled, is never one-off"),
            (recurring, "a name with three claims is recurring"),
            (
                unmintable,
                "a name minting can never mint is a human's, not a one-off",
            ),
            (
                social,
                "a social-standing claim faces a human, known subject or not",
            ),
            (
                from_elsewhere,
                "the lane was calibrated on llm candidates only",
            ),
        ] {
            assert_ne!(status_of(&conn, id), "rejected", "{why}");
        }
        let reason: String = conn
            .query_row(
                "SELECT reject_reason FROM fact_candidate WHERE id = ?1",
                params![one_off],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            reason.starts_with("precheck:"),
            "a machine reject must stay out of rejection memory and the human record"
        );
        // Written inline, not via the constant: stored reasons are read back
        // by prefix (`recurrence_pool_subjects`), so rewording the constant
        // would silently drop every historical reject from the pool.
        assert!(
            reason.starts_with("precheck: one-off subject"),
            "the stored prefix is persisted state: {reason}"
        );
    }

    fn triage_run(conn: &Connection, embedder: Option<&Embedder>) -> PrecheckReport {
        let opts = PrecheckOpts {
            triage: true,
            ..Default::default()
        };
        precheck_pending_with(conn, embedder, opts).unwrap()
    }

    #[test]
    fn a_recurring_name_keeps_its_count_whatever_its_first_letter() {
        // The tally was keyed by SQLite's ASCII-only `lower`, the lookup by
        // Rust's Unicode one: a recurring name opening on "É" never matched
        // its own count.
        // A dry run, so minting cannot resolve the name and only the
        // lane's own tally stands between it and a reject.
        let conn = open_memory().unwrap();
        for s in [
            "Émile Brun keeps bees.",
            "Émile Brun sells honey.",
            "Émile Brun moved hives.",
        ] {
            stage_llm(&conn, "Émile Brun", s);
        }
        let opts = PrecheckOpts {
            triage: true,
            dry_run: true,
            ..Default::default()
        };
        let r = precheck_pending_with(&conn, None, opts).unwrap();
        assert_eq!(r.one_off_subject_rejected, 0, "{:?}", r.triage);
    }

    #[test]
    fn a_name_arriving_once_a_night_is_minted_on_its_third_night() {
        // The lane and minting must count one pool. When the lane counted
        // every status and minting pending only, nights one and two were
        // rejected, night three was spared by the lane's count of three —
        // and minting, seeing one pending claim, never made the node.
        let conn = open_memory().unwrap();
        let night = |n: usize| -> (i64, PrecheckReport) {
            let id = stage_llm(&conn, "Oriel Fenn", &format!("Oriel Fenn noted thing {n}."));
            (id, triage_run(&conn, None))
        };
        let (first, _) = night(1);
        let (second, _) = night(2);
        assert_eq!(status_of(&conn, first), "rejected");
        assert_eq!(status_of(&conn, second), "rejected");
        let (third, r) = night(3);
        assert_eq!(r.subjects_minted, 1, "the third mention earns a node");
        assert_ne!(
            status_of(&conn, third),
            "rejected",
            "and the claim that earned it resolves instead of being rejected"
        );
    }

    #[test]
    fn a_subject_healed_this_pass_is_not_judged_on_counts_that_never_saw_it() {
        // Three claims with no subject, all healed to the same noun phrase
        // in this pass: neither the tally nor minting ran on that name yet,
        // so calling each a one-off would reject the recurring thing the
        // next sweep would have minted.
        let conn = open_memory().unwrap();
        for s in [
            "The Windmill River has trout.",
            "The Windmill River has bass.",
            "The Windmill River has pike.",
        ] {
            stage_llm(&conn, "", s);
        }
        let r = triage_run(&conn, None);
        assert_eq!(r.subject_phrased, 3, "the premise: all three were healed");
        assert_eq!(r.one_off_subject_rejected, 0, "{:?}", r.triage);
    }

    /// The test schema's vector width; the stub's 3-d vectors are zero-padded
    /// to it, which leaves every cosine unchanged.
    const TEST_DIMS: usize = 768;

    fn padded(v: &[f32]) -> Vec<f32> {
        let mut out = v.to_vec();
        out.resize(TEST_DIMS, 0.0);
        out
    }

    /// A stand-in embedding server: each input maps to the fixed 3-d vector
    /// of the first key it contains, so a test sets cosines by choosing text.
    fn stub_embedder(vectors: &'static [(&'static str, [f32; 3])]) -> Embedder {
        stub_embedder_refusing(vectors, None)
    }

    /// The stub, refusing as llama-server does any request holding an
    /// input that contains `marker` and is longer than `limit` chars.
    fn stub_embedder_refusing(
        vectors: &'static [(&'static str, [f32; 3])],
        refuse: Option<(&'static str, usize)>,
    ) -> Embedder {
        use std::io::{BufRead, BufReader, Read, Write};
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
                    let lower = line.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                reader.read_exact(&mut body).unwrap();
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let too_long = refuse.and_then(|(marker, limit)| {
                    req["input"].as_array().and_then(|a| {
                        a.iter()
                            .filter_map(|t| t.as_str())
                            .find(|t| t.contains(marker) && t.chars().count() > limit)
                            .map(|t| (t.chars().count(), limit))
                    })
                });
                if let Some((asked, limit)) = too_long {
                    let msg = format!(
                        "{{\"error\":{{\"code\":500,\"message\":\"input ({asked} tokens) is too large to process. increase the physical batch size (current batch size: {limit})\"}}}}"
                    );
                    let _ = write!(
                        stream,
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        msg.len(),
                        msg
                    );
                    continue;
                }
                let data: Vec<serde_json::Value> = req["input"]
                    .as_array()
                    .map(|a| a.as_slice())
                    .unwrap_or(&[])
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let text = t.as_str().unwrap_or("");
                        let v = vectors
                            .iter()
                            .find(|(k, _)| text.contains(k))
                            .map(|(_, v)| padded(v))
                            .unwrap_or_else(|| padded(&[0.0, 0.0, 1.0]));
                        serde_json::json!({ "index": i, "embedding": v })
                    })
                    .collect();
                let out = serde_json::json!({ "data": data }).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    out.len(),
                    out
                );
            }
        });
        let mut e = Embedder::default();
        e.base_url = format!("http://{addr}");
        e.dims = TEST_DIMS;
        // Pinned, not read from whatever config the machine running the
        // tests has: these tests are about harrier's lanes.
        e.model = crate::embed_model::HARRIER.into();
        e.thresholds = crate::embed_model::HARRIER_THRESHOLDS;
        // The cap too: a machine whose config sets `embed_max_chars` failed
        // four of these on a setting the tests never meant to read.
        e.max_chars =
            crate::embed_model::resolve_max_chars(&e.model, &Default::default(), |_| None);
        e
    }

    fn live_fact_with_vector(conn: &Connection, statement: &str, object: &str, v: [f32; 3]) -> i64 {
        let p = fact::ProposedFact {
            subject: "Nadia".into(),
            predicate: "uses".into(),
            object_value: Some(object.into()),
            statement: statement.into(),
            ..Default::default()
        };
        let cid = fact::propose_fact(conn, &p, "test", None).unwrap();
        fact::accept_candidate(conn, cid).unwrap();
        let id: i64 = conn
            .query_row(
                "SELECT id FROM fact WHERE statement = ?1",
                params![statement],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO vec_fact (fact_id, embedding) VALUES (?1, ?2)",
            params![id, serde_json::to_string(&padded(&v)).unwrap()],
        )
        .unwrap();
        // The stub's identity, unless the test recorded another: vectors
        // with no recorded identity are unknown, and unknown is not clean.
        conn.execute(
            "INSERT OR IGNORE INTO embed_meta (id, model, dims, instruction) VALUES (1, ?1, ?2, ?3)",
            params![
                crate::embed_model::HARRIER,
                TEST_DIMS as i64,
                format!("document|cap={}", crate::embed_model::DEFAULT_MAX_CHARS)
            ],
        )
        .unwrap();
        id
    }

    #[test]
    fn the_fold_lane_folds_a_restatement_and_nothing_that_differs() {
        // Each case sits at cosine 0.95 to the fact and at most ~0.90 to the
        // others, so the fold band — not the in-queue dedup — decides.
        static VECS: &[(&str, [f32; 3])] = &[
            ("the kiln.", [0.95, 0.3122499, 0.0]),
            ("lathe", [0.95, 0.0, 0.3122499]),
            ("weekday", [0.95, -0.3122499, 0.0]),
            ("a kiln.", [0.95, 0.0, -0.3122499]),
        ];
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        let fact_id = live_fact_with_vector(
            &conn,
            "Nadia uses the lab's shared kiln daily.",
            "kiln",
            [1.0, 0.0, 0.0],
        );
        let stage_uses = |statement: &str, object: &str, proposer: &str| {
            let p = fact::ProposedFact {
                subject: "Nadia".into(),
                predicate: "uses".into(),
                object_value: Some(object.into()),
                statement: statement.into(),
                ..Default::default()
            };
            fact::propose_fact(&conn, &p, proposer, None).unwrap()
        };
        // The folding case names its object as free TEXT that resolves to no
        // node — the shape the first live dry run got wrong.
        let fold = {
            let p = fact::ProposedFact {
                subject: "Nadia".into(),
                predicate: "uses".into(),
                object: Some("Kiln".into()),
                statement: "NADIA uses the kiln.".into(),
                ..Default::default()
            };
            fact::propose_fact(&conn, &p, "llm", None).unwrap()
        };
        let other_object = stage_uses("NADIA uses the lathe.", "lathe", "llm");
        let longer = stage_uses(
            "NADIA uses the shared kiln every single weekday morning.",
            "KILN",
            "llm",
        );
        let other_proposer = stage_uses("NADIA uses a kiln.", "Kiln.", "test");
        let e = stub_embedder(VECS);
        let obs = |c: &Connection| -> i64 {
            c.query_row(
                "SELECT observation_count FROM fact WHERE id = ?1",
                params![fact_id],
                |r| r.get(0),
            )
            .unwrap()
        };
        // Every case differs from the fact's object only after
        // normalization, so tier 1's exact-triple dedup passes them all
        // through and the fold lane is what decides.
        let before = obs(&conn);

        let dry = PrecheckOpts {
            triage: true,
            dry_run: true,
            ..Default::default()
        };
        let r = precheck_pending_with(&conn, Some(&e), dry).unwrap();
        assert!(!r.semantic_skipped, "the stub must answer");
        assert_eq!(r.restatement_folded, 1, "{:?}", r.triage);
        assert_eq!(obs(&conn), before, "a dry run bumps nothing");

        let r = triage_run(&conn, Some(&e));
        let folded: Vec<i64> = r.triage.iter().map(|d| d.candidate_id).collect();
        assert_eq!(
            folded,
            vec![fold],
            "object text normalizes: 'Kiln' is 'kiln'"
        );
        assert_eq!(status_of(&conn, fold), "rejected");
        let reason: String = conn
            .query_row(
                "SELECT reject_reason FROM fact_candidate WHERE id = ?1",
                params![fold],
                |r| r.get(0),
            )
            .unwrap();
        // Inline, not via FOLD_REASON: `fact::class_prior` excludes fold
        // rejects by their STORED prefix, so rewording the constant would
        // silently return every historical fold to the class prior.
        assert!(
            reason.starts_with("precheck: restatement of fact"),
            "the stored prefix is persisted state: {reason}"
        );
        assert_eq!(
            obs(&conn),
            before + 1,
            "the fold is an observation of the fact"
        );
        for (id, why) in [
            (other_object, "a different text object is a different claim"),
            (longer, "a longer restatement may carry new detail"),
            (
                other_proposer,
                "the lane was calibrated on llm candidates only",
            ),
        ] {
            assert_ne!(status_of(&conn, id), "rejected", "{why}");
        }
    }

    /// A store with a near-twin of a live fact and a restatement of it —
    /// what the dup tier and the fold lane each catch on harrier's scale.
    fn twin_and_restatement(conn: &Connection) {
        upsert_node(conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        live_fact_with_vector(
            conn,
            "Nadia uses the lab's shared kiln daily.",
            "kiln",
            [1.0, 0.0, 0.0],
        );
        for (statement, object) in [
            ("Nadia uses the shared kiln, twin.", "the kiln room"),
            ("NADIA uses the kiln.", "Kiln"),
        ] {
            let p = fact::ProposedFact {
                subject: "Nadia".into(),
                predicate: "uses".into(),
                object_value: Some(object.into()),
                statement: statement.into(),
                ..Default::default()
            };
            fact::propose_fact(conn, &p, "llm", None).unwrap();
        }
    }

    static TWIN_VECS: &[(&str, [f32; 3])] = &[
        ("twin", [1.0, 0.0, 0.0]),
        ("the kiln.", [0.95, 0.3122499, 0.0]),
    ];

    /// The twin's fragment would match the live fact; the whole twin is
    /// refused by the server as too long.
    static CUT_VECS: &[(&str, [f32; 3])] = &[
        ("twin", [1.0, 0.0, 0.0]),
        ("uses the sha", [1.0, 0.0, 0.0]),
        ("the kiln.", [0.95, 0.3122499, 0.0]),
    ];

    /// A statement the server takes only shortened is compared on no vector
    /// — never on its fragment's — and is counted, not auto-accepted.
    #[test]
    fn a_cut_statement_is_not_judged_on_its_fragment() {
        let conn = open_memory().unwrap();
        twin_and_restatement(&conn);
        let e = stub_embedder_refusing(CUT_VECS, Some(("twin", 20)));
        let r = precheck_pending_with(&conn, Some(&e), DRY_TRIAGE_AUTO).unwrap();
        assert_eq!(r.cut_statements, 1, "the twin was cut to fit");
        assert_eq!(
            r.semantic_dup, 0,
            "its fragment's vector matched the fact; it is not used"
        );
        assert!(!r.semantic_skipped, "a cut is not a failed embed");
    }

    /// And on a real run it is held for a person: not rejected on its
    /// fragment, not auto-accepted, and not shadow-minted either — a mint
    /// rests on "clean and novel", which nobody established.
    #[test]
    fn a_cut_statement_is_held_for_a_person() {
        let conn = open_memory().unwrap();
        twin_and_restatement(&conn);
        let e = stub_embedder_refusing(CUT_VECS, Some(("twin", 20)));
        let opts = PrecheckOpts {
            dry_run: false,
            ..DRY_TRIAGE_AUTO
        };
        let r = precheck_pending_with(&conn, Some(&e), opts).unwrap();
        assert_eq!(r.cut_statements, 1);
        assert_eq!(r.shadow_minted, 0, "{r:?}");
        let twin: String = conn
            .query_row(
                "SELECT status FROM fact_candidate WHERE json_extract(payload, '$.statement') LIKE '%twin%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(twin, "proposed", "still in the queue");
    }

    const DRY_TRIAGE_AUTO: PrecheckOpts = PrecheckOpts {
        auto_accept: true,
        dry_run: true,
        triage: true,
        require_semantic: false,
    };

    /// **Asking for the semantic tiers gets them, whatever the store
    /// holds.** Two near-twins in the queue and no embedded live fact: the
    /// embed batch used to be skipped unless auto-accept was asked for, so
    /// both minted and nothing said the twin check had not run.
    #[test]
    fn twins_in_the_queue_are_compared_when_no_live_fact_has_a_vector() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        for (statement, object) in [
            ("Nadia uses the shared kiln, twin.", "the kiln room"),
            ("NADIA uses the kiln.", "Kiln"),
        ] {
            let p = fact::ProposedFact {
                subject: "Nadia".into(),
                predicate: "uses".into(),
                object_value: Some(object.into()),
                statement: statement.into(),
                ..Default::default()
            };
            fact::propose_fact(&conn, &p, "llm", None).unwrap();
        }
        let e = stub_embedder(TWIN_VECS);
        let opts = PrecheckOpts {
            dry_run: true,
            require_semantic: true,
            ..Default::default()
        };
        let r = precheck_pending_with(&conn, Some(&e), opts).unwrap();
        assert_eq!((r.shadow_minted, r.similar_flagged), (1, 1), "{r:?}");
        assert_eq!(r.held_blind, 0, "it looked: {r:?}");
    }

    /// **An index with nothing in it is blind too.** The server answers and
    /// the thresholds are set, but the one live fact has no vector, so its
    /// near-twin in the queue has nothing to be compared with.
    #[test]
    fn a_live_graph_with_no_vectors_holds_the_queue() {
        let conn = open_memory().unwrap();
        twin_and_restatement(&conn);
        conn.execute("DELETE FROM vec_fact", []).unwrap();
        let e = stub_embedder(TWIN_VECS);
        let opts = PrecheckOpts {
            dry_run: true,
            require_semantic: true,
            ..Default::default()
        };
        let r = precheck_pending_with(&conn, Some(&e), opts).unwrap();
        assert_eq!((r.auto_accepted, r.shadow_minted), (0, 0), "{r:?}");
        assert!(r.held_blind > 0, "{r:?}");
        assert_eq!(r.unvectored_live_facts, 1);
        assert!(
            r.semantic_off.iter().any(|l| l.contains("has a vector")),
            "{:?}",
            r.semantic_off
        );
    }

    /// **A run that cannot see accepts nothing and mints nothing.** The
    /// similar flag is what holds a near-twin out of both lanes, so with no
    /// embedder there is nothing between a candidate and the graph. The
    /// same store without `require_semantic` mints — which is the behaviour
    /// this replaced, and what `--no-semantic` still asks for.
    #[test]
    fn a_blind_run_leaves_the_queue_as_it_found_it() {
        let conn = open_memory().unwrap();
        let ids: Vec<i64> = [
            "Oriel Fenn keeps bees.",
            "Oriel Fenn sells honey.",
            "Oriel Fenn moved hives.",
        ]
        .iter()
        .map(|s| stage_llm(&conn, "Oriel Fenn", s))
        .collect();
        let facts = |conn: &Connection| -> i64 {
            conn.query_row("SELECT COUNT(*) FROM fact", [], |r| r.get(0))
                .unwrap()
        };
        let before = facts(&conn);

        let seeing = PrecheckOpts {
            auto_accept: true,
            require_semantic: true,
            ..Default::default()
        };
        let r = precheck_pending_with(&conn, None, seeing).unwrap();
        assert_eq!((r.auto_accepted, r.shadow_minted), (0, 0), "{r:?}");
        assert_eq!(r.held_blind, ids.len(), "{r:?}");
        assert_eq!(facts(&conn), before, "no fact written");
        for id in &ids {
            assert_eq!(status_of(&conn, *id), "proposed");
        }
        // A dry run reports the same thing the real one did.
        let dry = PrecheckOpts {
            dry_run: true,
            ..seeing
        };
        let r = precheck_pending_with(&conn, None, dry).unwrap();
        assert_eq!((r.shadow_minted, r.held_blind), (0, ids.len()), "{r:?}");

        // Asked for blind in so many words: the old behaviour.
        let asked_blind = PrecheckOpts {
            auto_accept: true,
            ..Default::default()
        };
        let r = precheck_pending_with(&conn, None, asked_blind).unwrap();
        assert_eq!(r.shadow_minted, ids.len(), "{r:?}");
        assert_eq!(r.held_blind, 0);
    }

    /// **A model with no calibrated thresholds runs no semantic lane**, and
    /// says so — it never borrows harrier's numbers. The same store on
    /// harrier's thresholds dedups the twin and folds the restatement,
    /// which is what makes the zeros below a finding and not a dead stub.
    #[test]
    fn a_model_with_its_lines_unset_runs_no_semantic_lane() {
        let conn = open_memory().unwrap();
        twin_and_restatement(&conn);

        let harrier = stub_embedder(TWIN_VECS);
        let r = precheck_pending_with(&conn, Some(&harrier), DRY_TRIAGE_AUTO).unwrap();
        assert_eq!(r.semantic_dup, 1, "harrier's dup line catches the twin");
        assert_eq!(r.restatement_folded, 1, "and its fold band the restatement");
        assert!(r.semantic_off.is_empty(), "{:?}", r.semantic_off);

        let mut gemma = stub_embedder(TWIN_VECS);
        gemma.model = crate::embed_model::EMBEDDINGGEMMA_2.into();
        gemma.thresholds = Default::default();
        // The fixture's vectors now count as gemma's, so this isolates the
        // threshold gate from the identity one.
        crate::embed::set_embed_meta(&conn, &gemma.model, gemma.dims, &gemma.index_identity())
            .unwrap();
        let r = precheck_pending_with(&conn, Some(&gemma), DRY_TRIAGE_AUTO).unwrap();
        assert_eq!(r.semantic_dup, 0, "no dup line, no semantic dedup");
        assert_eq!(r.restatement_folded, 0, "no fold band, no fold");
        assert_eq!(r.similar_flagged, 0, "no flag line, no flag");
        assert_eq!(r.auto_accepted, 0);
        let off = r.semantic_off.join("\n");
        for needle in [
            "embeddinggemma-2",
            "embed_dup_threshold",
            "MECHA_GRAPH_EMBED_DUP_THRESHOLD",
            "embed_flag_threshold",
            "embed_restatement_threshold",
            "auto-accept is off",
        ] {
            assert!(off.contains(needle), "missing {needle:?} in:\n{off}");
        }
        assert!(!r.semantic_skipped, "uncalibrated is not a failed embed");

        // One threshold set: only the lane that reads it comes back.
        gemma.thresholds.flag = Some(0.83);
        let r = precheck_pending_with(&conn, Some(&gemma), DRY_TRIAGE_AUTO).unwrap();
        assert_eq!(r.semantic_dup, 0, "the dup line is still unset");
        assert_eq!(r.restatement_folded, 0);
        assert_eq!(
            r.similar_flagged, 2,
            "the flag line is set: both are flagged"
        );
        assert!(r
            .semantic_off
            .iter()
            .any(|l| l.contains("embed_dup_threshold")));
        assert!(!r
            .semantic_off
            .iter()
            .any(|l| l.contains("embed_flag_threshold")));
    }

    /// Stored vectors of another model are not compared with this one's:
    /// every semantic tier is off, and the report says why.
    #[test]
    fn vectors_of_another_identity_are_not_compared() {
        let conn = open_memory().unwrap();
        twin_and_restatement(&conn);
        crate::embed::set_embed_meta(&conn, "some-older-embedder", TEST_DIMS, "document").unwrap();
        let e = stub_embedder(TWIN_VECS);
        let r = precheck_pending_with(&conn, Some(&e), DRY_TRIAGE_AUTO).unwrap();
        assert_eq!(r.semantic_dup, 0);
        assert_eq!(r.restatement_folded, 0);
        assert!(
            r.semantic_off
                .iter()
                .any(|l| l.contains("some-older-embedder") && l.contains("--rebuild")),
            "{:?}",
            r.semantic_off
        );
        // No tier looked, so nothing was cleared: auto-accept goes too
        // (found on review — it stayed on in exactly this, the worst case).
        assert!(
            r.semantic_off
                .iter()
                .any(|l| l.contains("auto-accept is off")),
            "{:?}",
            r.semantic_off
        );

        // harrier's own wording, written before the cap was recorded: its cap
        // is unknown, so it is refused until a rebuild (the owner's ruling,
        // review of #32) ...
        crate::embed::set_embed_meta(&conn, crate::embed_model::HARRIER, TEST_DIMS, "document")
            .unwrap();
        let r = precheck_pending_with(&conn, Some(&e), DRY_TRIAGE_AUTO).unwrap();
        assert_eq!(r.semantic_dup, 0, "{:?}", r.semantic_off);
        assert!(
            r.semantic_off
                .iter()
                .any(|l| l.contains("before the passage cap was recorded")),
            "{:?}",
            r.semantic_off
        );
        // ... and the identity a rebuild records matches.
        crate::embed::set_embed_meta(
            &conn,
            crate::embed_model::HARRIER,
            TEST_DIMS,
            &e.index_identity(),
        )
        .unwrap();
        let r = precheck_pending_with(&conn, Some(&e), DRY_TRIAGE_AUTO).unwrap();
        assert_eq!(r.semantic_dup, 1, "{:?}", r.semantic_off);
    }

    #[test]
    fn a_fold_never_swallows_a_contradiction() {
        // The candidate restates one live fact (same text object, cosine
        // 0.95) AND contradicts another on a single-valued predicate. The
        // restatement is real; the conflict is what a human must see. Text
        // objects on purpose: a same-NODE restatement never reaches the fold
        // lane — tier 1's exact-triple dedup takes it first.
        static VECS: &[(&str, [f32; 3])] = &[("NADIA", [0.95, 0.3122499, 0.0])];
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("acme", "org", "Acme")).unwrap();
        let works_at = |object: Option<&str>, value: Option<&str>, statement: &str, v: [f32; 3]| {
            let p = fact::ProposedFact {
                subject: "Nadia".into(),
                predicate: "works_at".into(),
                object: object.map(Into::into),
                object_value: value.map(Into::into),
                statement: statement.into(),
                ..Default::default()
            };
            let cid = fact::propose_fact(&conn, &p, "test", None).unwrap();
            fact::accept_candidate(&conn, cid).unwrap();
            let fid: i64 = conn
                .query_row(
                    "SELECT id FROM fact WHERE statement = ?1",
                    params![statement],
                    |r| r.get(0),
                )
                .unwrap();
            conn.execute(
                "INSERT INTO vec_fact (fact_id, embedding) VALUES (?1, ?2)",
                params![fid, serde_json::to_string(&padded(&v)).unwrap()],
            )
            .unwrap();
            // The stub's identity, unless the test recorded another: vectors
            // with no recorded identity are unknown, and unknown is not clean.
            conn.execute(
                "INSERT OR IGNORE INTO embed_meta (id, model, dims, instruction) VALUES (1, ?1, ?2, 'document')",
                params![crate::embed_model::HARRIER, TEST_DIMS as i64],
            )
            .unwrap();
        };
        works_at(
            Some("Acme"),
            None,
            "Nadia works at Acme in the design group.",
            [0.0, 1.0, 0.0],
        );
        works_at(
            None,
            Some("the co-op"),
            "Nadia works at the co-op on weekends and holidays.",
            [1.0, 0.0, 0.0],
        );
        let live: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fact_current WHERE predicate = 'works_at'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(live, 2, "the premise: both are live");
        let p = fact::ProposedFact {
            subject: "Nadia".into(),
            predicate: "works_at".into(),
            object: Some("The Co-op".into()),
            statement: "NADIA works at the co-op.".into(),
            ..Default::default()
        };
        let restating = fact::propose_fact(&conn, &p, "llm", None).unwrap();
        let r = triage_run(&conn, Some(&stub_embedder(VECS)));
        assert_eq!(r.restatement_folded, 0, "{:?}", r.triage);
        assert_eq!(r.contradiction_flagged, 1);
        assert_eq!(status_of(&conn, restating), "proposed");
    }

    #[test]
    fn one_sentence_re_extracted_three_times_is_still_one_claim() {
        // The lane's rejects are permanent pool rows, and neither tier 2
        // (queue-local) nor rejection memory (human rejects only) collapses
        // a re-queued copy — so a row count reached the minting bar on the
        // third prompt-version bump and made a phantom node.
        let conn = open_memory().unwrap();
        for night in 1..=3 {
            let id = stage_llm(&conn, "Quillon Varga", "Quillon Varga sells kiosks.");
            let r = triage_run(&conn, None);
            assert_eq!(
                r.subjects_minted, 0,
                "night {night}: three copies are one claim"
            );
            assert_eq!(status_of(&conn, id), "rejected", "night {night}");
        }
    }

    #[test]
    fn negation_markers_are_read_on_word_boundaries() {
        for yes in [
            "nadia no longer uses the kiln",
            "nadia doesn t use it",
            "nadia is not here",
            "the former chair",
        ] {
            assert!(negated(yes), "{yes}");
        }
        for no in [
            "nadia uses the kiln",
            "nadia notes the knot",
            "a nonlinear model",
            "known issues",
        ] {
            assert!(!negated(no), "{no}");
        }
    }

    #[test]
    fn a_denial_never_folds_into_the_fact_it_denies() {
        // Same subject, predicate and object, shorter, cosine 0.95: every
        // other guard waves a retraction through.
        static VECS: &[(&str, [f32; 3])] = &[("no longer", [0.95, 0.3122499, 0.0])];
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        let fact_id = live_fact_with_vector(
            &conn,
            // A stray "not" in the positive fact's wording: matching the
            // two sides' markers would read this as agreement and fold.
            "Nadia uses the lab's shared kiln, not the lathe, for glazing.",
            "kiln",
            [1.0, 0.0, 0.0],
        );
        let p = fact::ProposedFact {
            subject: "Nadia".into(),
            predicate: "uses".into(),
            object: Some("Kiln".into()),
            statement: "NADIA no longer uses the kiln.".into(),
            ..Default::default()
        };
        let denial = fact::propose_fact(&conn, &p, "llm", None).unwrap();
        let r = triage_run(&conn, Some(&stub_embedder(VECS)));
        assert_eq!(r.restatement_folded, 0, "{:?}", r.triage);
        assert_ne!(status_of(&conn, denial), "rejected");
        let obs: i64 = conn
            .query_row(
                "SELECT observation_count FROM fact WHERE id = ?1",
                params![fact_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            obs, 1,
            "a retraction is not an observation of what it retracts"
        );
    }

    #[test]
    fn a_fold_counts_each_episode_once_and_never_an_agent_s() {
        use crate::episode::{upsert_episode, Episode};
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        let fact_id =
            live_fact_with_vector(&conn, "Nadia uses the kiln daily.", "kiln", [1.0, 0.0, 0.0]);
        let ep = |source: &str, id: &str, sensitivity: &str| -> i64 {
            let e = Episode {
                id: 0,
                uid: String::new(),
                source: source.into(),
                source_id: id.into(),
                source_ref: None,
                body: format!("episode {id}"),
                occurred_at: "2026-08-01 12:00:00".into(),
                occurred_end: None,
                ingested_at: String::new(),
                lat: None,
                lon: None,
                location: None,
                sensitivity: sensitivity.into(),
                scope_id: None,
                meta: None,
                raw: None,
            };
            upsert_episode(&conn, &e).unwrap().0
        };
        let (note, agent) = (
            ep("reflect.note", "n1", "private"),
            ep("agent:mecha", "a1", "personal"),
        );
        let state = || -> (String, f64) {
            conn.query_row(
                "SELECT sensitivity, confidence FROM fact WHERE id = ?1",
                params![fact_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        let (sens0, conf0) = state();
        assert_eq!(sens0, "personal", "the premise");
        let obs = || -> (i64, i64) {
            conn.query_row(
                "SELECT observation_count, (SELECT COUNT(*) FROM fact_observation WHERE fact_id = ?1)
                 FROM fact WHERE id = ?1",
                params![fact_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        let (count0, rows0) = obs();
        fold_observation(&conn, fact_id, Some(note), Some(0.9)).unwrap();
        fold_observation(&conn, fact_id, Some(note), Some(0.9)).unwrap();
        fold_observation(&conn, fact_id, Some(agent), Some(0.9)).unwrap();
        let (count, rows) = obs();
        assert_eq!(rows - rows0, 3, "every sighting is recorded");
        assert_eq!(
            count - count0,
            1,
            "one new non-agent episode is one observation; a re-read and an agent's are not"
        );
        let (sens, conf) = state();
        assert_eq!(
            sens, "private",
            "restated in a private episode, the fact is private: a fold is a hop, and hops don't launder"
        );
        assert!(
            conf > conf0,
            "the evidence moves the score: {conf0} -> {conf}"
        );
    }

    #[test]
    fn triage_rejects_are_not_verdicts_on_the_class_prior() {
        // The one-off lane rejects a class's low-accept tail by selection,
        // and a fold rejects a claim for being true: neither may drag the
        // Beta prior every future fact of the class is born with.
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        for i in 0..6 {
            let id = stage_llm(&conn, "Nadia", &format!("Nadia fact {i}."));
            if i < 4 {
                fact::accept_candidate(&conn, id).unwrap();
            } else {
                fact::reject_candidate(&conn, id, "not worth keeping").unwrap();
            }
        }
        let before = fact::class_prior(&conn, "llm", "related_to").unwrap();
        assert!(before.is_some(), "the premise: enough history for a prior");
        for (i, reason) in [ONE_OFF_REASON, FOLD_REASON].iter().enumerate() {
            for j in 0..20 {
                let id = stage_llm(&conn, "Nadia", &format!("Nadia lane {i} {j}."));
                fact::reject_candidate_opts(&conn, id, &format!("{reason} — test"), false).unwrap();
            }
        }
        assert_eq!(
            fact::class_prior(&conn, "llm", "related_to").unwrap(),
            before
        );
    }

    #[test]
    fn a_rejected_claim_stays_rejected_through_reextraction() {
        // A prompt-version bump re-queues every episode, and the same
        // extraction happening again is not new evidence. Without this
        // guard, re-extraction resurrects every claim the owner said no to.
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        let first = stage(
            &conn,
            "Nadia",
            "related_to",
            None,
            "Nadia prefers morning meetings.",
        );
        fact::reject_candidate(&conn, first, "not worth keeping").unwrap();

        // Re-extraction proposes the same sentence again.
        let again = stage(
            &conn,
            "Nadia",
            "related_to",
            None,
            "Nadia prefers morning meetings!",
        );
        let r = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(r.rejected_dup, 1);
        let status: String = conn
            .query_row(
                "SELECT status FROM fact_candidate WHERE id = ?1",
                params![again],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "rejected", "rejection memory holds");
    }

    #[test]
    fn a_verb_first_bee_claim_binds_to_the_owner_and_only_then() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("person-ada", "person", "Ada B Lovelace")).unwrap();

        // No owner set yet: the claim stays unaddressed — implied-subject
        // binding must never guess who the graph is about.
        let p = fact::ProposedFact {
            subject: "".into(),
            predicate: "related_to".into(),
            object: None,
            object_value: None,
            statement: "Takes propranolol before giving presentations.".into(),
            valid_from: None,
            confidence: Some(0.5),
            tags: None,
            ..Default::default()
        };
        let bee = fact::propose_fact(&conn, &p, "bee:suggested", None).unwrap();
        let llm = fact::propose_fact(&conn, &p, "llm", None).unwrap();
        let r = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(r.subject_implied, 0, "no owner, no binding");

        crate::graph::set_owner(&conn, "person-ada").unwrap();
        let r = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(r.subject_implied, 1, "bee binds; llm does not");

        let get = |id: i64| -> serde_json::Value {
            let s: String = conn
                .query_row(
                    "SELECT payload FROM fact_candidate WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .unwrap();
            serde_json::from_str(&s).unwrap()
        };
        let v = get(bee);
        assert_eq!(v["subject"], "Ada B Lovelace");
        assert_eq!(v["subject_implied"], true, "marked implied, not detected");
        let v = get(llm);
        assert_eq!(
            v["subject"], "",
            "an llm extraction's missing subject implies nobody — only Bee's \
             fact API is about the wearer by contract"
        );
    }

    #[test]
    fn a_recurring_unknown_subject_earns_a_node_and_a_stranger_does_not() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();

        // Three distinct claims about a name the graph does not know.
        stage(
            &conn,
            "Volvo V60",
            "has",
            None,
            "The Volvo V60 has a new roof rack.",
        );
        stage(
            &conn,
            "Volvo V60",
            "related_to",
            None,
            "The Volvo V60 registration renews in May.",
        );
        stage(
            &conn,
            "volvo v60",
            "related_to",
            None,
            "The Volvo V60 needs new wiper blades.",
        );
        // Two claims only: below the recurrence bar.
        stage(
            &conn,
            "Toyota Sienna",
            "related_to",
            None,
            "The Toyota Sienna has a rattle at idle.",
        );
        stage(
            &conn,
            "Toyota Sienna",
            "related_to",
            None,
            "The Toyota Sienna seats seven.",
        );
        // Recurring but KNOWN — never re-minted.
        stage(&conn, "Nadia", "related_to", None, "Nadia runs the pilot.");
        stage(
            &conn,
            "Nadia",
            "related_to",
            None,
            "Nadia presented on Tuesday!",
        );
        stage(
            &conn,
            "Nadia",
            "related_to",
            None,
            "Nadia likes oat lattes.",
        );
        // Recurring pronoun — recurrence cannot launder a non-referent.
        stage(&conn, "they", "related_to", None, "They fixed the fence.");
        stage(
            &conn,
            "they",
            "related_to",
            None,
            "They repainted the barn.",
        );
        stage(
            &conn,
            "they",
            "related_to",
            None,
            "They cleared the driveway.",
        );

        let r = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(r.subjects_minted, 1, "only the recurring unknown mints");

        let minted: (String, String) = conn
            .query_row(
                "SELECT node_type, source FROM nodes WHERE canonical_name = 'volvo v60'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(minted, ("topic".into(), "precheck:mint".into()));
        let toyota: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE canonical_name LIKE '%toyota%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(toyota, 0);
        // Minted before the loop: this same pass already resolves the
        // subject, so the claims dedup and review as a class.
        let they: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE canonical_name = 'they'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(they, 0);

        // A second pass mints nothing new — the node now resolves.
        let r2 = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(r2.subjects_minted, 0, "minting is idempotent");
    }

    #[test]
    fn payload_edits_compound_rather_than_clobber() {
        // Regression: each lane used to rebuild its write from the payload
        // as loaded at scan start, so the contradiction annotation written
        // second silently reverted the canonicalization written first —
        // last write wins, with stale data.
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("bayview", "org", "Bayview Institute")).unwrap();
        upsert_node(&conn, &Node::new("nyu", "org", "NYU")).unwrap();
        fact::assert_fact(
            &conn,
            "nadia",
            "works_at",
            Some("bayview"),
            None,
            "Nadia works at Bayview Institute.",
            None,
            None,
            0.9,
            "manual",
        )
        .unwrap();
        let cid = stage(
            &conn,
            "Nadia",
            "works_at",
            Some("NYU"),
            "Nadia is employed by NYU now.",
        );
        conn.execute(
            "UPDATE fact_candidate SET payload = json_set(payload, '$.predicate', 'employed_by')
             WHERE id = ?1",
            params![cid],
        )
        .unwrap();

        let r = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(r.predicate_canonicalized, 1);
        assert_eq!(r.contradiction_flagged, 1);

        let payload: String = conn
            .query_row(
                "SELECT payload FROM fact_candidate WHERE id = ?1",
                params![cid],
                |r| r.get(0),
            )
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(v["predicate"], "works_at", "canonicalization survives");
        assert_eq!(v["predicate_was"], "employed_by");
        assert!(
            v["precheck_contradicts"]
                .as_str()
                .unwrap()
                .contains("Bayview Institute"),
            "and the annotation landed beside it"
        );
    }

    #[test]
    fn a_claim_about_nothing_known_gets_its_own_noun_phrase() {
        // 85 of 200 bee candidates named no entity the graph knows — "The
        // gutter cleaning service is scheduled…" is about the service, and
        // the subject must be its noun phrase headed for a topic node,
        // never a default to the owner.
        let conn = open_memory().unwrap();
        let cid = stage(
            &conn,
            "",
            "related_to",
            None,
            "The gutter cleaning service is scheduled for July 6.",
        );
        let r = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(r.subject_phrased, 1);
        assert_eq!(r.subject_backfilled, 0);

        let payload: String = conn
            .query_row(
                "SELECT payload FROM fact_candidate WHERE id = ?1",
                params![cid],
                |r| r.get(0),
            )
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(v["subject"], "gutter cleaning service");
        assert_eq!(
            v["subject_phrase"], true,
            "marked as a phrase, not an identity"
        );
        // Still waits for a human: a topic subject resolves to no node
        // until accept creates one.
        let status: String = conn
            .query_row(
                "SELECT status FROM fact_candidate WHERE id = ?1",
                params![cid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "proposed");
    }

    #[test]
    fn a_moment_is_not_a_property() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("tess", "person", "Tess")).unwrap();
        // Past-anchored under a property predicate: rejected — the episode
        // already holds the event.
        let eventive = stage(
            &conn,
            "Tess",
            "is",
            None,
            "Tess was in a particularly silly mood that day.",
        );
        // Present-tense property claim: clean and novel — mints shadow.
        let property = stage(&conn, "Tess", "is", None, "Tess is the younger twin.");
        // The same past-anchored wording under an EVENT predicate is fine —
        // attended is supposed to hold moments.
        let event_pred = stage(
            &conn,
            "Tess",
            "attended",
            None,
            "Tess was at the library on Tuesday.",
        );
        let r = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(r.eventive_rejected, 1);

        let status = |id: i64| -> String {
            conn.query_row(
                "SELECT status FROM fact_candidate WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(status(eventive), "rejected");
        assert_eq!(status(property), "shadow");
        assert_eq!(status(event_pred), "shadow");
    }

    #[test]
    fn a_spelling_variant_joins_its_canonical_class() {
        // The 661-cluster tail is mostly spelling: `working_on` and
        // "was used for" cluster apart from anything with history because
        // the queue keys on the raw payload predicate. Canonicalize at the
        // sweep, keep the original in predicate_was, register nothing.
        let conn = open_memory().unwrap();
        // propose_fact now canonicalizes at staging, so legacy rows — staged
        // before that change — are simulated by rewriting the payload back
        // to the raw spelling. The sweep lane exists exactly for them.
        let cid_alias = stage(
            &conn,
            "Nadia",
            "works_on",
            None,
            "Nadia is working on the pilot study.",
        );
        conn.execute(
            "UPDATE fact_candidate SET payload = json_set(payload, '$.predicate', 'working_on')
             WHERE id = ?1",
            params![cid_alias],
        )
        .unwrap();
        let cid_spacing = stage(
            &conn,
            "The scanner",
            "was_used_for",
            None,
            "The scanner was used for the pilot.",
        );
        conn.execute(
            "UPDATE fact_candidate SET payload = json_set(payload, '$.predicate', 'was used for')
             WHERE id = ?1",
            params![cid_spacing],
        )
        .unwrap();
        let r = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(r.predicate_canonicalized, 2);

        let get = |id: i64| -> serde_json::Value {
            let s: String = conn
                .query_row(
                    "SELECT payload FROM fact_candidate WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .unwrap();
            serde_json::from_str(&s).unwrap()
        };
        let v = get(cid_alias);
        assert_eq!(v["predicate"], "works_on", "alias folds to canonical");
        assert_eq!(v["predicate_was"], "working_on", "the rewrite is auditable");
        let v = get(cid_spacing);
        assert_eq!(v["predicate"], "was_used_for", "spacing folds");
        // An unknown predicate is folded but NEVER registered: a queue
        // sweep must not grow the vocabulary.
        let registered: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM predicate WHERE name = 'was_used_for'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!registered);
    }

    #[test]
    fn an_empty_subject_heals_once_identity_resolves() {
        // A staged subject is a snapshot: a candidate staged while "ada" was
        // ambiguous keeps an empty subject after the merge fixes the graph.
        // Precheck re-detects against today's graph and persists the binding.
        let conn = open_memory().unwrap();
        let mut ada = Node::new("person-ada", "person", "Ada B Lovelace");
        ada.aliases = vec!["ada".into()];
        upsert_node(&conn, &ada).unwrap();

        let cid = stage(
            &conn,
            "",
            "related_to",
            None,
            "Ada is prototyping a new eye tracker.",
        );
        let report = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(report.subject_backfilled, 1);

        let payload: String = conn
            .query_row(
                "SELECT payload FROM fact_candidate WHERE id = ?1",
                params![cid],
                |r| r.get(0),
            )
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(v["subject"], "Ada B Lovelace");
        assert_eq!(v["subject_backfilled"], true);
        // Healing binds; it never decides. The bound candidate mints as a
        // SHADOW fact (review-on-use) — retrievable but unreviewed, which
        // is still not a verdict: reviewed_by stays NULL.
        let (status, reviewed_by): (String, Option<String>) = conn
            .query_row(
                "SELECT status, reviewed_by FROM fact_candidate WHERE id = ?1",
                params![cid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "shadow");
        assert_eq!(reviewed_by, None);
    }

    #[test]
    fn test_precheck_dedups_and_flags() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("bayview", "org", "Bayview Institute")).unwrap();
        upsert_node(&conn, &Node::new("nyu", "org", "NYU")).unwrap();

        // Live fact the graph already holds.
        fact::assert_fact(
            &conn,
            "nadia",
            "works_at",
            Some("bayview"),
            None,
            "Nadia works at Bayview Institute.",
            None,
            None,
            0.9,
            "manual",
        )
        .unwrap();

        // 1: exact dup of the live fact (same triple).
        stage(
            &conn,
            "Nadia",
            "works_at",
            Some("Bayview Institute"),
            "Nadia is working at Bayview Institute",
        );
        // 2+3: same statement twice in the queue (first survives, second drops).
        stage(
            &conn,
            "Nadia",
            "related_to",
            None,
            "Nadia runs the pilot study.",
        );
        stage(
            &conn,
            "Nadia",
            "related_to",
            None,
            "Nadia runs the pilot study!",
        );
        // 4: contradiction on a single-valued predicate.
        stage(
            &conn,
            "Nadia",
            "works_at",
            Some("NYU"),
            "Nadia works at NYU now.",
        );

        let report = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(report.scanned, 4);
        assert_eq!(report.dup_of_fact, 1);
        assert_eq!(report.dup_in_queue, 1);
        assert_eq!(report.contradiction_flagged, 1);
        assert_eq!(report.shadow_minted, 1); // the clean survivor goes live as shadow
        assert_eq!(report.left_for_review, 1); // the contradiction holds for a human

        // Re-observation strengthened the existing fact.
        let obs: i64 = conn.query_row(
            "SELECT observation_count FROM fact WHERE subject_id='nadia' AND predicate='works_at' AND valid_to IS NULL",
            [], |r| r.get(0)).unwrap();
        assert_eq!(obs, 2);

        // The contradiction carries its context for the reviewer.
        let pending = fact::pending_candidates(&conn, 10).unwrap();
        let contra = pending
            .iter()
            .find(|c| c.payload.get("precheck_contradicts").is_some());
        assert!(contra.is_some(), "contradiction must be flagged in payload");
    }

    #[test]
    fn test_retracted_fact_does_not_block_relearning() {
        // Regression (2026-08-13): the deterministic dup tier reads
        // fact_current, but the semantic tier loaded every vec_fact row —
        // so a corrected/decayed/invalidated belief silently auto-rejected
        // any candidate resembling it, forever. A retraction must not
        // become a permanent veto on learning the thing again.
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("bayview", "org", "Bayview Institute")).unwrap();
        let uid = fact::assert_fact(
            &conn,
            "nadia",
            "works_at",
            Some("bayview"),
            None,
            "Nadia works at Bayview Institute.",
            None,
            None,
            0.9,
            "manual",
        )
        .unwrap();
        fact::supersede_fact(&conn, &uid, None).unwrap();

        // The same claim arrives again — it must reach the graph (as a
        // shadow fact under review-on-use), not die.
        stage(
            &conn,
            "Nadia",
            "works_at",
            Some("Bayview Institute"),
            "Nadia works at Bayview Institute.",
        );
        let report = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(
            report.dup_of_fact, 0,
            "a retracted belief is not a live duplicate"
        );
        assert_eq!(report.shadow_minted, 1);
    }

    #[test]
    fn test_precheck_dedups_unresolvable_subjects() {
        let conn = open_memory().unwrap();
        // No node for "The Windmill River" — subjects don't resolve, and
        // dedup must work anyway (this was the gap: unresolved candidates
        // skipped every dedup tier).
        stage(
            &conn,
            "The Windmill River",
            "related_to",
            None,
            "The Windmill River is a quiet river.",
        );
        stage(
            &conn,
            "The Windmill River",
            "related_to",
            None,
            "The Windmill River is a quiet river!",
        );
        stage(
            &conn,
            "The Windmill River",
            "related_to",
            None,
            "The Windmill River has many sandbars.",
        );

        let r = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(
            r.dup_in_queue, 1,
            "normalized-identical statements dedupe without resolution"
        );
        // Three sightings of the same unknown subject cross the
        // recurring-subject bar, so a node is minted, the survivors
        // resolve, and both go live as shadow facts.
        assert_eq!(r.shadow_minted, 2);
        assert_eq!(r.left_for_review, 0);
    }

    #[test]
    fn test_precheck_ephemeral_and_durable_gates() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("aim2", "project", "Aim 2")).unwrap();

        // Recap predicate: auto-rejected outright.
        stage(
            &conn,
            "Nadia",
            "discussed",
            None,
            "Nadia discussed the pilot results.",
        );
        // Durable predicate WITH a supported verification verdict:
        // auto-accepted.
        let vetted = stage_by(
            &conn,
            "llm", // the durable lane is keyed on (proposer, predicate)
            "Nadia",
            "works_on",
            Some("Aim 2"),
            "Nadia works on Aim 2.",
        );
        fact::record_verdict(
            &conn,
            vetted,
            "verification",
            "supported",
            "the episode says so",
            None,
        )
        .unwrap();
        // Durable but UNVETTED: stays. The day-one allowlist alone no
        // longer admits — vet must have seen the claim beside its evidence,
        // because a lexical lane cannot catch an extractor mistype wearing
        // a durable predicate ("read a book" filed as authored).
        stage_by(
            &conn,
            "llm",
            "Nadia",
            "works_on",
            None,
            "Nadia leads the Aim 2 outreach effort.",
        );
        // Valid but non-durable predicate: no accept earned — mints shadow.
        stage(
            &conn,
            "Nadia",
            "related_to",
            Some("Aim 2"),
            "Nadia is related to Aim 2.",
        );

        let r = precheck_pending(&conn, None, true).unwrap();
        assert_eq!(r.ephemeral_rejected, 1);
        assert_eq!(r.auto_accepted, 1);
        // The unvetted-durable and the non-durable both go live as shadow
        // rather than queueing — that is the review-on-use inversion.
        assert_eq!(r.shadow_minted, 2);
        assert_eq!(r.left_for_review, 0);
    }

    #[test]
    fn test_review_clusters_groups_history_and_samples() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("iris", "person", "Iris")).unwrap();
        upsert_node(&conn, &Node::new("aim2", "project", "Aim 2")).unwrap();
        upsert_node(&conn, &Node::new("aim3", "project", "Aim 3")).unwrap();
        // Four pending works_on + one pending has_role, then verdict history
        // on works_on: 1 accepted, 1 rejected.
        for i in 0..4 {
            stage(
                &conn,
                "Nadia",
                "works_on",
                Some("Aim 2"),
                &format!("Nadia works on Aim 2 (v{i})"),
            );
        }
        stage(&conn, "Nadia", "has_role", None, "Nadia is a postdoc");
        let a = stage(
            &conn,
            "Iris",
            "works_on",
            Some("Aim 2"),
            "Iris works on Aim 2",
        );
        let r = stage(
            &conn,
            "Iris",
            "works_on",
            Some("Aim 3"),
            "Iris works on Aim 3",
        );
        fact::accept_candidate(&conn, a).unwrap();
        fact::reject_candidate(&conn, r, "test").unwrap();

        let clusters = review_clusters(&conn, 2).unwrap();
        assert_eq!(clusters.len(), 2, "two (proposer, predicate) clusters");
        let top = &clusters[0];
        assert_eq!(top.predicate, "works_on");
        assert_eq!(top.pending, 4, "largest cluster first");
        assert_eq!(
            (top.accepted_hist, top.rejected_hist),
            (1, 1),
            "verdict history joins on the same key"
        );
        assert_eq!(top.samples.len(), 2);
        assert!(!top.commitment);
        assert_eq!(clusters[1].predicate, "has_role");
    }

    /// A class's displayed rate must count the OWNER's verdicts and nothing
    /// else.
    ///
    /// The contaminated form counted precheck's own dedup rejects, and the
    /// cluster view is read immediately before verdicting a whole class —
    /// so a class that merely produces duplicates argued the reviewer into
    /// rejecting a class they in fact accept. On the live graph this
    /// displayed `llm/has` as 18% against a true 67%, and showed three
    /// classes at 0% on which no human had ever voted.
    ///
    /// Fails on the old behaviour: without the filter the rate reads 1/5
    /// (20%) rather than 1/1 (100%).
    #[test]
    fn a_class_rate_counts_human_verdicts_and_never_our_own_dedup() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("aim2", "project", "Aim 2")).unwrap();

        // Something left pending, so the class appears in the view at all.
        stage(&conn, "Nadia", "works_on", Some("Aim 2"), "pending one");

        // One human accept — the entire human record for this class.
        let human = stage(&conn, "Nadia", "works_on", Some("Aim 2"), "human said yes");
        fact::accept_candidate(&conn, human).unwrap();

        // Four rejects the pipeline made itself. `by_user: false` is what a
        // machine lane passes, and the reason carries the `precheck:` prefix
        // the filter keys on.
        for i in 0..4 {
            let id = stage(
                &conn,
                "Nadia",
                "works_on",
                Some("Aim 2"),
                &format!("dup {i}"),
            );
            fact::reject_candidate_opts(&conn, id, "precheck: duplicate of fact", false).unwrap();
        }

        let cl = review_clusters(&conn, 0)
            .unwrap()
            .into_iter()
            .find(|c| c.predicate == "works_on")
            .expect("the class is in the view");

        assert_eq!(
            (cl.accepted_hist, cl.rejected_hist),
            (1, 0),
            "only the human verdict counts toward the rate"
        );
        assert_eq!(
            cl.machine_rejected, 4,
            "the pipeline's own rejects are reported, beside the rate and never inside it"
        );

        // And the rollup inherits both properties, because it is built from
        // these rows rather than from a second query that could drift.
        let p = proposer_stats(&conn)
            .unwrap()
            .into_iter()
            .find(|p| p.proposer == "test")
            .expect("the staging helper proposes as `test`");
        assert_eq!(p.accept_rate(), Some(1.0));
        assert_eq!(p.machine_rejected, 4);
    }

    /// An unjudged class has no rate — not a rate of zero.
    ///
    /// "Never reviewed" and "always rejected" are opposite findings, and
    /// rendering them alike is what made an untouched mechanism holding 17%
    /// of the queue read as a demonstrably bad one.
    #[test]
    fn a_proposer_with_no_human_verdicts_has_no_rate_rather_than_zero() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("aim2", "project", "Aim 2")).unwrap();
        let id = stage_by(
            &conn,
            "bee:suggested",
            "Nadia",
            "related_to",
            Some("Aim 2"),
            "never judged",
        );
        fact::reject_candidate_opts(&conn, id, "precheck: ephemeral", false).unwrap();
        stage_by(
            &conn,
            "bee:suggested",
            "Nadia",
            "related_to",
            Some("Aim 2"),
            "still pending",
        );

        let p = proposer_stats(&conn)
            .unwrap()
            .into_iter()
            .find(|p| p.proposer == "bee:suggested")
            .expect("proposer present");
        assert_eq!(p.judged(), 0);
        assert_eq!(p.accept_rate(), None, "no denominator, no rate");
        assert_eq!(p.accept_lb, None, "and no confidence bound to quote");
        assert_eq!(p.machine_rejected, 1);
    }

    #[test]
    fn test_precheck_auto_accept_leaves_conflicts() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("aim2", "project", "Aim 2")).unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();

        let vetted = stage_by(
            &conn,
            "llm", // the durable lane is keyed on (proposer, predicate)
            "Nadia",
            "works_on",
            Some("Aim 2"),
            "Nadia works on Aim 2.",
        );
        fact::record_verdict(
            &conn,
            vetted,
            "verification",
            "supported",
            "the episode says so",
            None,
        )
        .unwrap();
        // Unknown subject: must stay for the human A-accept path.
        stage(
            &conn,
            "Dr Unknown",
            "related_to",
            None,
            "Dr Unknown said something.",
        );

        let report = precheck_pending(&conn, None, true).unwrap();
        assert_eq!(report.auto_accepted, 1);
        assert_eq!(report.left_for_review, 1);
        let pending = fact::pending_candidates(&conn, 10).unwrap();
        assert_eq!(pending.len(), 1);
    }

    /// The paraphrase memory judges by nearest neighbour: the same claim
    /// in different words clears the bar, an unrelated claim does not,
    /// and an empty pool judges nothing.
    #[test]
    fn nearest_rejected_finds_the_paraphrase_not_the_stranger() {
        let a = vec![1.0f32, 0.0, 0.0];
        let almost_a = vec![0.999f32, 0.04, 0.0];
        let b = vec![0.0f32, 1.0, 0.0];
        let pool = vec![
            ("Vera works at the annex".to_string(), almost_a),
            ("Vera plays the oboe".to_string(), b),
        ];
        let (sim, what) = nearest_rejected(&a, &pool).unwrap();
        assert!(sim >= SEMANTIC_DUP_THRESHOLD);
        assert_eq!(what, "Vera works at the annex");
        let far = vec![0.0f32, 0.0, 1.0];
        let (sim, _) = nearest_rejected(&far, &pool).unwrap();
        assert!(sim < SEMANTIC_DUP_THRESHOLD);
        assert!(nearest_rejected(&a, &[]).is_none());
    }

    #[test]
    fn test_ladder_rung_extends_auto_accept() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("aim2", "project", "Aim 2")).unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();

        // 'about' is NOT in DURABLE_PREDICATES — staged class, no accept:
        // the candidate mints shadow instead.
        stage(
            &conn,
            "Nadia",
            "about",
            Some("Aim 2"),
            "Nadia note about Aim 2.",
        );
        let report = precheck_pending(&conn, None, true).unwrap();
        assert_eq!(report.auto_accepted, 0, "staged class must not accept");
        assert_eq!(report.shadow_minted, 1);

        // Promote the (test, about) class to trusted, then a fresh
        // candidate in the same class auto-accepts.
        conn.execute(
            "INSERT INTO class_ledger (proposer, predicate, rung) VALUES ('test','about','trusted')",
            [],
        )
        .unwrap();
        // A fresh triple — the first candidate's shadow fact is live, so
        // re-proposing ITS triple would corroborate, not accept.
        stage(
            &conn,
            "Nadia",
            "about",
            None,
            "Nadia talked about future plans.",
        );
        let report = precheck_pending(&conn, None, true).unwrap();
        assert_eq!(
            report.auto_accepted, 1,
            "trusted class auto-accepts beyond the allowlist"
        );

        // Machine rejects must not have created/moved ladder streaks.
        let streak: i64 = conn
            .query_row(
                "SELECT streak FROM class_ledger WHERE proposer='test' AND predicate='about'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(streak, 0, "auto-lane must not move the ladder it feeds");
    }

    fn stage_commitment(conn: &Connection, what: &str, when: Option<&str>, status: &str) -> i64 {
        conn.execute(
            "INSERT INTO fact_candidate (payload, proposed_by, status, confidence)
             VALUES (?1, 'llm:commitment', ?2, 0.8)",
            params![
                serde_json::json!({
                    "kind": "commitment", "who": "Nadia", "what": what,
                    "when": when, "direction": "owed_to_me", "confidence": 0.8
                })
                .to_string(),
                status
            ],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn commitments_are_triaged_not_exempt() {
        let conn = open_memory().unwrap();
        // Already judged (either way) → asked and answered.
        stage_commitment(&conn, "Send the pilot data", None, "rejected");
        stage_commitment(&conn, "send the pilot data", None, "proposed");
        // Twice in the queue → one survives.
        stage_commitment(&conn, "Review the draft", None, "proposed");
        stage_commitment(&conn, "review the draft", None, "proposed");
        // Due date long past → dead task, machine-disposable.
        stage_commitment(
            &conn,
            "Book the scanner slot",
            Some("2020-01-01"),
            "proposed",
        );
        // Fresh, undated, unjudged → still the human's call.
        stage_commitment(&conn, "Draft the white paper", None, "proposed");

        let report = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(
            report.commitment_dup, 2,
            "one judged repeat + one in-queue twin"
        );
        assert_eq!(report.commitment_stale, 1);
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fact_candidate
                 WHERE status = 'proposed' AND json_extract(payload,'$.kind') = 'commitment'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            left, 2,
            "the surviving twin and the fresh commitment stay for review"
        );
        // And never auto-ACCEPT, even with the flag on: a wrong task on the
        // GTD board costs attention daily.
        assert_eq!(report.auto_accepted, 0);
    }

    #[test]
    fn a_machine_rejected_twin_never_kills_the_survivor() {
        let conn = open_memory().unwrap();
        stage_commitment(&conn, "Review the draft", None, "proposed");
        stage_commitment(&conn, "review the draft", None, "proposed");
        // Sweep 1: one twin is machine-rejected as an in-queue duplicate.
        let r1 = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(r1.commitment_dup, 1);
        // Sweep 2: the survivor must NOT match the judged set through its
        // twin's precheck rejection — only a human verdict is
        // asked-and-answered.
        let r2 = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(
            r2.commitment_dup, 0,
            "the machine's own reject is not a verdict"
        );
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fact_candidate WHERE status = 'proposed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 1, "the surviving twin outlives repeated sweeps");
    }

    #[test]
    fn a_future_due_date_outranks_an_old_episode() {
        let conn = open_memory().unwrap();
        let (ep_id, _) = crate::episode::upsert_episode(
            &conn,
            &crate::episode::Episode {
                id: 0,
                uid: String::new(),
                source: "bee.conversation".into(),
                source_id: "old".into(),
                source_ref: None,
                body: "grant planning".into(),
                occurred_at: "2020-01-01 10:00:00".into(),
                occurred_end: None,
                ingested_at: String::new(),
                lat: None,
                lon: None,
                location: None,
                sensitivity: "personal".into(),
                scope_id: None,
                meta: None,
                raw: None,
            },
        )
        .unwrap();
        conn.execute(
            "INSERT INTO fact_candidate (payload, proposed_by, episode_id, confidence)
             VALUES (?1, 'llm:commitment', ?2, 0.8)",
            params![
                serde_json::json!({
                    "kind": "commitment", "who": "Nadia",
                    "what": "Submit the grant renewal",
                    "when": "2999-12-01", "direction": "owed_by_me", "confidence": 0.8
                })
                .to_string(),
                ep_id
            ],
        )
        .unwrap();
        // And a `when` that panics a byte slice: digit-led so the guard
        // admits it, with a multibyte char straddling byte 10 — `w[..10]`
        // on this string is a panic, `get(..10)` is a None.
        stage_commitment(
            &conn,
            "Fix the encoding",
            Some("2026-08-3übermorgen"),
            "proposed",
        );

        let report = precheck_pending(&conn, None, false).unwrap();
        assert_eq!(
            report.commitment_stale, 0,
            "a live future due date is a reminder worth keeping, however old its episode"
        );
        assert_eq!(report.left_for_review, 2);
    }

    #[test]
    fn commitment_triage_dry_run_touches_nothing() {
        let conn = open_memory().unwrap();
        stage_commitment(&conn, "Send the pilot data", None, "rejected");
        stage_commitment(&conn, "send the pilot data", Some("2020-01-01"), "proposed");
        let report = precheck_pending_opts(&conn, None, false, true).unwrap();
        assert_eq!(report.commitment_dup, 1);
        let untouched: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fact_candidate WHERE status = 'proposed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(untouched, 1, "a dry run counts and changes nothing");
    }
}

// ─── Cluster review (PLAN.md Wave 1d) ────────────────────────────────────────

/// One review cluster: pending candidates sharing (proposer, predicate),
/// with historical verdicts on the same key as a precision prior. The
/// feature-feedback result (Raghavan et al., JMLR 2006): one verdict on a
/// class is worth hundreds on instances.
#[derive(Debug, Serialize)]
pub struct ReviewCluster {
    pub proposed_by: String,
    /// Predicate, or "(kind)" for kind-shaped candidates (e.g. commitments).
    pub predicate: String,
    pub pending: usize,
    pub conf_min: f64,
    pub conf_max: f64,
    /// Historical HUMAN verdicts on this same (proposer, predicate) key —
    /// the free precision prior mined from past review decisions.
    ///
    /// Machine rejects (`reject_reason LIKE 'precheck:%'`) are excluded — the
    /// filter `ladder::human_record` already applies, here for a sharper
    /// reason. This is the number a person reads immediately before
    /// verdicting a whole class, so counting our own dedup passes as their
    /// rejections argues them into rejecting classes they in fact accept.
    /// Measured 2026-08-22 on the contaminated form: `llm/has` displayed 18%
    /// against a true 67% over 48 human verdicts, `llm/has_role` 7% against
    /// 53%, and three classes displayed a 0% accept rate on which no human
    /// had ever voted at all.
    pub accepted_hist: i64,
    pub rejected_hist: i64,
    /// Rejections this pipeline made itself — dups, ephemerals. Reported
    /// beside the human record rather than folded into it: a duplicate-heavy
    /// class is worth seeing as duplicate-heavy, which is an argument about
    /// the extractor rather than about the predicate.
    pub machine_rejected: i64,
    /// Commitments materialize tasks — never bulk-verdict them.
    pub commitment: bool,
    /// Autonomy-ladder rung (V012): staged | sampled | trusted.
    pub rung: String,
    /// Consecutive human accepts toward the next promotion.
    pub streak: i64,
    /// Spread sample of statements (stride over the cluster, not top-N,
    /// so the sample is typical rather than the highest-confidence edge).
    pub samples: Vec<String>,
}

/// The (predicate, is_commitment) grouping key for a candidate payload.
/// Public because every surface that verdicts a cluster (CLI bulk flags,
/// TUI cluster view) must select members by exactly this rule.
pub fn cluster_key(payload: &serde_json::Value) -> (String, bool) {
    if let Some(p) = payload.get("predicate").and_then(|v| v.as_str()) {
        return (p.to_string(), false);
    }
    let kind = payload
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("none");
    (format!("({kind})"), kind == "commitment")
}

fn candidate_text(payload: &serde_json::Value) -> String {
    for k in ["statement", "what"] {
        if let Some(s) = payload.get(k).and_then(|v| v.as_str()) {
            return s.to_string();
        }
    }
    "-".into()
}

/// Group the pending queue by (proposer, predicate) with per-key verdict
/// history and spread samples. Sorted by pending count, largest first —
/// the order in which one interaction resolves the most items.
pub fn review_clusters(conn: &Connection, sample_n: usize) -> Result<Vec<ReviewCluster>> {
    // Verdict history per key (the whole table, not just pending). Human
    // accepts and rejects are counted apart from the pipeline's own rejects
    // — see `ReviewCluster::accepted_hist` for what folding them together
    // cost.
    let mut hist: HashMap<(String, String), (i64, i64, i64)> = HashMap::new();
    {
        // The human predicate is the ladder's, shared so the rate a person
        // reads before verdicting a class is the rate promotion runs on —
        // machine accepts (auto lanes, cascades) excluded beside the
        // machine rejects that were already out.
        let human = crate::ladder::HUMAN_VERDICT_SQL;
        let mut stmt = conn.prepare(&format!(
            "SELECT COALESCE(proposed_by,'?'),
                    COALESCE(json_extract(payload,'$.predicate'),
                             '(' || COALESCE(json_extract(payload,'$.kind'),'none') || ')'),
                    SUM(status='accepted' AND {human}),
                    SUM(status='rejected' AND {human}),
                    SUM(NOT {human})
             FROM fact_candidate WHERE status IN ('accepted','rejected')
             GROUP BY 1, 2"
        ))?;
        for row in stmt.query_map([], |r| {
            Ok((
                (r.get::<_, String>(0)?, r.get::<_, String>(1)?),
                (r.get(2)?, r.get(3)?, r.get(4)?),
            ))
        })? {
            let (k, v) = row?;
            hist.insert(k, v);
        }
    }

    let pending = fact::pending_candidates(conn, 100_000)?;
    let mut groups: std::collections::BTreeMap<(String, String, bool), Vec<&FactCandidate>> =
        std::collections::BTreeMap::new();
    for c in &pending {
        let (pred, commitment) = cluster_key(&c.payload);
        let pb = c.proposed_by.clone().unwrap_or_else(|| "?".into());
        groups.entry((pb, pred, commitment)).or_default().push(c);
    }

    // Ladder state per class (absent = staged, streak 0).
    let rungs: HashMap<(String, String), (String, i64)> = crate::ladder::ladder_rows(conn)?
        .into_iter()
        .map(|(p, pr, r, s)| ((p, pr), (r.as_str().to_string(), s)))
        .collect();

    let mut clusters = Vec::new();
    for ((pb, pred, commitment), members) in groups {
        let mut confs: Vec<f64> = members.iter().filter_map(|c| c.confidence).collect();
        if confs.is_empty() {
            confs.push(0.0); // keep min/max finite (JSON has no Infinity)
        }
        // Stride sample: typical members, not the top-confidence edge.
        let stride = (members.len() / sample_n.max(1)).max(1);
        let samples: Vec<String> = members
            .iter()
            .step_by(stride)
            .take(sample_n)
            .map(|c| candidate_text(&c.payload))
            .collect();
        let (a, r, mach) = hist
            .get(&(pb.clone(), pred.clone()))
            .copied()
            .unwrap_or((0, 0, 0));
        let (rung, streak) = rungs
            .get(&(pb.clone(), pred.clone()))
            .cloned()
            .unwrap_or_else(|| ("staged".into(), 0));
        clusters.push(ReviewCluster {
            proposed_by: pb,
            predicate: pred,
            pending: members.len(),
            conf_min: confs.iter().cloned().fold(f64::INFINITY, f64::min),
            conf_max: confs.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
            accepted_hist: a,
            rejected_hist: r,
            machine_rejected: mach,
            commitment,
            rung,
            streak,
            samples,
        });
    }
    clusters.sort_by_key(|c| std::cmp::Reverse(c.pending));
    Ok(clusters)
}

/// One proposing mechanism's record — the gossip harness, a linker, the LLM
/// extractor, Bee's suggestions, a rule.
///
/// The layer above `ReviewCluster`, and it answers a question the cluster
/// view structurally cannot: *is this mechanism worth running?* A proposer
/// spreads across many predicates (the extractor alone holds ~90), so its
/// own hit rate is invisible in a list of 733 (proposer, predicate) rows —
/// and the mechanisms are what get switched on, tuned, and switched off.
///
/// Rates here are HUMAN verdicts only, for the reason in
/// [`ReviewCluster::accepted_hist`]. A mechanism whose output is mostly
/// duplicates is a different problem from one whose output is mostly wrong,
/// so `machine_rejected` is reported beside the record and never inside it.
#[derive(Debug, Serialize)]
pub struct ProposerStat {
    pub proposer: String,
    pub pending: usize,
    /// Distinct (proposer, predicate) classes with something pending.
    pub classes: usize,
    pub accepted_hist: i64,
    pub rejected_hist: i64,
    pub machine_rejected: i64,
    /// Wilson lower bound on the human accept rate — the same statistic the
    /// autonomy ladder promotes on, so a proposer's headline number and the
    /// gate its classes face are read off one scale. `None` when no human
    /// has voted: an unknown rate must not render as zero, which is the
    /// distinction that made the whole queue look like junk.
    pub accept_lb: Option<f64>,
    /// When the oldest thing still pending arrived. Depth says how much is
    /// waiting; this says how long — and a queue that reached 6,434 items
    /// unnoticed is a story about the second number, not the first.
    /// `None` when nothing is pending.
    pub oldest: Option<String>,
}

impl ProposerStat {
    /// Human verdicts recorded, accepts and rejects together.
    pub fn judged(&self) -> i64 {
        self.accepted_hist + self.rejected_hist
    }
    /// Raw human accept rate. `None` over an empty denominator — "nothing
    /// went wrong" and "nothing happened" are different answers.
    pub fn accept_rate(&self) -> Option<f64> {
        match self.judged() {
            0 => None,
            n => Some(self.accepted_hist as f64 / n as f64),
        }
    }
}

/// Roll the pending queue up by proposing mechanism.
///
/// Built from [`review_clusters`] rather than from its own query, so the two
/// views can never disagree about what a class is or what its record says —
/// the cluster key and the human-only filter are defined once.
pub fn proposer_stats(conn: &Connection) -> Result<Vec<ProposerStat>> {
    let clusters = review_clusters(conn, 0)?;
    let mut by: std::collections::BTreeMap<String, ProposerStat> =
        std::collections::BTreeMap::new();
    for cl in &clusters {
        let e = by
            .entry(cl.proposed_by.clone())
            .or_insert_with(|| ProposerStat {
                proposer: cl.proposed_by.clone(),
                pending: 0,
                classes: 0,
                accepted_hist: 0,
                rejected_hist: 0,
                machine_rejected: 0,
                accept_lb: None,
                oldest: None,
            });
        e.pending += cl.pending;
        e.classes += 1;
        e.accepted_hist += cl.accepted_hist;
        e.rejected_hist += cl.rejected_hist;
        e.machine_rejected += cl.machine_rejected;
    }
    let mut out: Vec<ProposerStat> = by.into_values().collect();
    for s in &mut out {
        s.accept_lb = match s.judged() {
            0 => None,
            n => Some(crate::ladder::wilson_lower_bound(s.accepted_hist, n)),
        };
    }
    // One query for the ages rather than threading a timestamp through the
    // cluster rollup: the clusters are grouped for a different purpose and
    // carrying a min through them would make every caller pay for it.
    {
        let mut stmt = conn.prepare(
            "SELECT proposed_by, MIN(created_at) FROM fact_candidate
             WHERE status = 'proposed' GROUP BY proposed_by",
        )?;
        let ages: std::collections::HashMap<String, String> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        for s in &mut out {
            s.oldest = ages.get(&s.proposer).cloned();
        }
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.pending));
    Ok(out)
}
