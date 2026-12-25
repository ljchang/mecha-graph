//! Auto-linking cascade (§7): cheapest and most precise first. Tier 1
//! (deterministic keys) lives in the sources; this module implements:
//!
//! - **Tier 2** — NPMI co-occurrence over `mention`. Plain co-occurrence links
//!   everything to the graph's center; NPMI corrects for frequency.
//!   Threshold ~0.3, ≥3 co-occurrences. Writes `related_to` facts.
//! - **Tier 3** — temporal join: Bee conversations × calendar events by
//!   interval overlap → attendees plausibly present in the recording.
//!   Probabilistic, not fact (§7 warning): confidence well under 1.0,
//!   extractor='temporal_join', weight = coverage fraction.
//!
//! Tiers 4 (embedding kNN) and 5 (structural link prediction) staged review
//! candidates, as did the Horn rules; all three were removed on 2026-12-14
//! (see [`run_cascade`]).

use crate::episode::add_mention;
use crate::error::Result;
use crate::fact;
use rusqlite::{params, Connection};
use serde::Serialize;

#[derive(Debug, Default, Serialize)]
pub struct LinkReport {
    pub npmi_facts: usize,
    pub temporal_mentions: usize,
    /// Why the temporal join attributed as little as it did.
    pub temporal: TemporalReport,
}

/// The temporal join's own accounting.
///
/// `temporal_mentions` alone cannot answer the question anyone actually has,
/// which is whether a small number means "the wearable was off" or "the join
/// threw the recording away". Those have opposite remedies — one is physics,
/// the other is a tunable — and they were indistinguishable from one line of
/// output. Every counter here is a rejection reason, so the shortfall is
/// attributable.
#[derive(Debug, Default, Serialize)]
pub struct TemporalReport {
    /// Bee recordings usable by the join at all — an episode with no
    /// `occurred_end` is invisible to it, since coverage needs a duration.
    pub bee_with_end: usize,
    pub bee_without_end: usize,
    /// Overlapping (recording, event) pairs found before any filtering.
    pub overlaps: usize,
    /// Overlaps discarded for covering less than [`TEMPORAL_MIN_COVERAGE`]
    /// of the meeting — the tunable, and the one to look at first.
    pub below_coverage: usize,
    /// Overlaps that passed coverage but whose event listed no person
    /// attendee, so there was nobody to attribute. A calendar habit, not a
    /// recording problem.
    pub no_attendees: usize,
    /// Overlaps that produced at least one attribution.
    pub attributed_pairs: usize,
    /// A few of the events behind `no_attendees`, because the count alone
    /// cannot separate the two cases it lumps together: a solo block that
    /// SHOULD have no attendees ("Childcare", "Write") and a real meeting
    /// whose invitees never resolved to person nodes. The first is correct
    /// behaviour; the second is recoverable precision. Titles tell them
    /// apart at a glance, and nothing else in the pipeline does.
    pub no_attendee_samples: Vec<String>,
    /// Attributions from a person NAMED IN THE TITLE rather than invited —
    /// `extractor='temporal_title'`, its own weaker confidence band, and
    /// counted separately so its precision can be judged (and reverted) on
    /// its own evidence rather than hidden inside the attendee number.
    pub title_attributions: usize,
    /// Overlaps that yielded people ONLY via the title — the pairs this
    /// tier rescued, which produced nothing at all before.
    pub title_only_pairs: usize,
}

// ─── Tier 2: NPMI co-occurrence ──────────────────────────────────────────────

pub const NPMI_THRESHOLD: f64 = 0.3;
pub const NPMI_MIN_COOCCUR: i64 = 3;

/// Node types worth co-occurrence linking. Event nodes co-occur trivially
/// with their own attendees (same episode) — that's already a Tier-1 fact.
const NPMI_TYPES: &str = "('person','project','org','topic','place')";

/// Episodes mentioning both nodes — a co-occurrence fact's input set.
/// Also the Verifier's re-derivation input (see `verify::rederive_npmi`).
pub fn shared_episodes(conn: &Connection, a: &str, b: &str) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT ma.episode_id FROM mention ma
         JOIN mention mb ON mb.episode_id = ma.episode_id
         WHERE ma.node_id = ?1 AND mb.node_id = ?2",
    )?;
    let ids = stmt
        .query_map(params![a, b], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(ids)
}

pub fn link_npmi(conn: &Connection) -> Result<usize> {
    // N = episodes that have at least one mention (the co-occurrence universe).
    let n_total: i64 =
        conn.query_row("SELECT COUNT(DISTINCT episode_id) FROM mention", [], |r| {
            r.get(0)
        })?;
    if n_total < 10 {
        return Ok(0); // not enough signal to compute meaningful probabilities
    }

    // Pair counts and marginals in one pass.
    let sql = format!(
        "WITH m AS (
             SELECT DISTINCT mention.episode_id, mention.node_id FROM mention
             JOIN nodes ON nodes.id = mention.node_id
             WHERE nodes.node_type IN {NPMI_TYPES}
         ),
         counts AS (SELECT node_id, COUNT(*) c FROM m GROUP BY node_id)
         SELECT a.node_id, b.node_id, COUNT(*) AS co, ca.c, cb.c
         FROM m a
         JOIN m b ON a.episode_id = b.episode_id AND a.node_id < b.node_id
         JOIN counts ca ON ca.node_id = a.node_id
         JOIN counts cb ON cb.node_id = b.node_id
         GROUP BY a.node_id, b.node_id
         HAVING co >= ?1"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows: Vec<(String, String, i64, i64, i64)> = stmt
        .query_map(params![NPMI_MIN_COOCCUR], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<std::result::Result<_, _>>()?;

    let n = n_total as f64;
    let mut created = 0;
    for (a, b, co, ca, cb) in rows {
        let p_ab = co as f64 / n;
        let p_a = ca as f64 / n;
        let p_b = cb as f64 / n;
        let pmi = (p_ab / (p_a * p_b)).ln();
        let npmi = pmi / -(p_ab.ln());
        if npmi < NPMI_THRESHOLD {
            continue;
        }

        // Skip pairs already connected by any live fact (either direction).
        let connected: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM fact_current
             WHERE (subject_id = ?1 AND object_id = ?2)
                OR (subject_id = ?2 AND object_id = ?1)",
            params![a, b],
            |r| r.get(0),
        )?;
        if connected {
            continue;
        }

        let name = |id: &str| -> Result<String> {
            Ok(
                conn.query_row("SELECT name FROM nodes WHERE id = ?1", params![id], |r| {
                    r.get(0)
                })?,
            )
        };
        let (na, nb) = (name(&a)?, name(&b)?);
        let uid = fact::assert_fact(
            conn,
            &a,
            "related_to",
            Some(&b),
            None,
            &format!("{na} and {nb} frequently co-occur ({co} shared episodes, NPMI {npmi:.2})"),
            None,
            None,
            (npmi).min(0.85), // Tier-2 precision bar is 0.85 — cap confidence there
            "npmi",
        )?;
        // The derivation's full input set: sensitivity MAX over all of it
        // (aggregation is a hop — V008), clock anchored to the newest.
        // Not one row per input: those would read as N corroborations.
        fact::attach_derivation(conn, &uid, &shared_episodes(conn, &a, &b)?)?;
        created += 1;
    }
    Ok(created)
}

// ─── Tier 3: temporal join (calendar × Bee) ──────────────────────────────────

/// Minimum fraction of the meeting covered by the recording before we
/// attribute attendance. Time-only overlap is weak evidence (§7).
pub const TEMPORAL_MIN_COVERAGE: f64 = 0.25;

pub fn link_temporal(conn: &Connection) -> Result<usize> {
    Ok(link_temporal_reported(conn)?.0)
}

/// As [`link_temporal`], and says why it attributed what it did.
pub fn link_temporal_reported(conn: &Connection) -> Result<(usize, TemporalReport)> {
    let mut rep = TemporalReport::default();

    // How much of the wearable's output the join can even see. A recording
    // with no end time has no duration, so coverage is undefined and the
    // SQL below skips it silently — counted here so "the join found little"
    // can be told apart from "the join was handed little".
    let (with_end, without_end): (i64, i64) = conn.query_row(
        "SELECT SUM(occurred_end IS NOT NULL), SUM(occurred_end IS NULL)
         FROM episode WHERE source = 'bee.conversation'",
        [],
        |r| {
            Ok((
                r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                r.get::<_, Option<i64>>(1)?.unwrap_or(0),
            ))
        },
    )?;
    rep.bee_with_end = with_end as usize;
    rep.bee_without_end = without_end as usize;

    // Bee conversations overlapping calendar events, with coverage weight.
    let mut stmt = conn.prepare(
        "SELECT bee.id, cal.id,
                (julianday(MIN(cal.occurred_end, bee.occurred_end))
               - julianday(MAX(cal.occurred_at, bee.occurred_at)))
              / NULLIF(julianday(cal.occurred_end) - julianday(cal.occurred_at), 0) AS w
         FROM episode cal
         JOIN episode bee
           ON bee.source = 'bee.conversation'
          AND bee.occurred_end IS NOT NULL
          AND bee.occurred_at < cal.occurred_end
          AND bee.occurred_end > cal.occurred_at
         WHERE cal.source = 'calendar.event' AND cal.occurred_end IS NOT NULL",
    )?;
    let overlaps: Vec<(i64, i64, Option<f64>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;

    rep.overlaps = overlaps.len();

    let mut created = 0;
    for (bee_id, cal_id, w) in overlaps {
        let w = w.unwrap_or(0.0).clamp(0.0, 1.0);
        if w < TEMPORAL_MIN_COVERAGE {
            rep.below_coverage += 1;
            continue;
        }

        // Attendees of the calendar episode (Tier-1 mentions, persons only)
        // were plausibly present for what Bee recorded — attributed discussion
        // without diarization. Overlap ≠ attendance: keep confidence < 1.
        let mut stmt = conn.prepare_cached(
            "SELECT m.node_id FROM mention m
             JOIN nodes n ON n.id = m.node_id
             WHERE m.episode_id = ?1 AND m.extractor = 'attendee' AND n.node_type = 'person'",
        )?;
        let attendees: Vec<String> = stmt
            .query_map(params![cal_id], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;

        // A named person with no invite: the second tier.
        //
        // 312 of 808 overlapping pairs had no ATTENDEE at all, and sampling
        // their titles showed why — they are meetings the owner booked by
        // writing the name down rather than sending an invite: "Meet with
        // Ana", "Lunch w/ Bob?", "Dinner w/ Alice Smith", one even
        // carrying the address ("booked: Sam sam.smith.gr@…"). The
        // alias scan had ALREADY found those people and written mentions on
        // the calendar episode; this join simply refused to look at them,
        // filtering on extractor='attendee'.
        //
        // So look — but never at the same strength. An ATTENDEE field is a
        // record that someone was invited; a name in a title is the owner's
        // shorthand, and shorthand lies in a specific way: "Read Casey's
        // Dissertation" names Casey, who is emphatically not in the room.
        // The evidence is weaker per attribution AND wrong in a whole class
        // of cases, so it gets its own lower band rather than a discount on
        // the same one. Both stay far below Tier-1, which is the promise
        // this join has always made: overlap is not attendance.
        let mut stmt = conn.prepare_cached(
            "SELECT m.node_id FROM mention m
             JOIN nodes n ON n.id = m.node_id
             WHERE m.episode_id = ?1 AND m.extractor = 'alias' AND n.node_type = 'person'",
        )?;
        let named: Vec<String> = stmt
            .query_map(params![cal_id], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;

        if attendees.is_empty() {
            rep.no_attendees += 1;
            if named.is_empty() && rep.no_attendee_samples.len() < 15 {
                // Sample only what STILL yields nobody — with the title tier
                // in place, these are the genuinely attendee-less events
                // ("Haircut"), and that is the residue worth eyeballing.
                if let Ok(title) = conn.query_row(
                    "SELECT COALESCE(body,'') FROM episode WHERE id = ?1",
                    params![cal_id],
                    |r| r.get::<_, String>(0),
                ) {
                    let first = title.lines().next().unwrap_or("").trim().to_string();
                    if !first.is_empty() {
                        rep.no_attendee_samples
                            .push(first.chars().take(70).collect());
                    }
                }
            }
        } else {
            rep.attributed_pairs += 1;
        }

        let confidence = 0.35 + 0.4 * w; // 0.35..0.75, never Tier-1 territory
        for person in &attendees {
            add_mention(conn, bee_id, person, "temporal_join", confidence)?;
            created += 1;
        }

        // Title-named people the invite list did not already cover.
        let title_confidence = 0.20 + 0.25 * w; // 0.20..0.45, below every attendee
        for person in named.iter().filter(|p| !attendees.contains(p)) {
            add_mention(conn, bee_id, person, "temporal_title", title_confidence)?;
            created += 1;
            rep.title_attributions += 1;
        }
        if attendees.is_empty() && !named.is_empty() {
            rep.title_only_pairs += 1;
        }

        // Also link the event node itself to the recording episode.
        let mut stmt = conn.prepare_cached(
            "SELECT m.node_id FROM mention m
             JOIN nodes n ON n.id = m.node_id
             WHERE m.episode_id = ?1 AND n.node_type = 'event'",
        )?;
        let events: Vec<String> = stmt
            .query_map(params![cal_id], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        for ev in events {
            add_mention(conn, bee_id, &ev, "temporal_join", confidence)?;
        }
    }
    Ok((created, rep))
}

// ─── One-shot repair: node ids where names belong ────────────────────────────

/// Does this string have the shape of a node id — `<kind>-<uuid>`?
///
/// Used only to decide whether a candidate whose subject resolves to nothing
/// gets **reported** as wreckage from the id-in-a-name-field bug. Nothing is
/// rewritten on this: a rewrite happens only when the string is provably a
/// live node's id.
///
/// Deliberately strict, and the first cut was not. An unresolvable subject
/// is the ordinary condition of a pending candidate — `cannot resolve
/// subject` is the commonest accept failure in the queue — so "lowercase
/// words joined by hyphens" reported 243 candidates as damage when 121 were
/// affected in total. `gaze-kit` and `social-connection` are names somebody
/// meant; only a real uuid tail makes it an id.
pub fn looks_like_node_id(s: &str) -> bool {
    s.split_once('-')
        .is_some_and(|(kind, rest)| !kind.is_empty() && uuid::Uuid::parse_str(rest).is_ok())
}

/// What [`repair_node_id_payloads`] found and did.
#[derive(Debug, Default, Serialize)]
pub struct IdPayloadRepair {
    pub candidates_scanned: usize,
    /// Pending candidates whose `subject`/`object` held a node id and now
    /// hold that node's display name.
    pub payloads_repaired: usize,
    /// Candidates naming an id no node has — nothing to rewrite them to, so
    /// they are left pending and reported. A human decides; a guess here
    /// would invent the subject of somebody's belief.
    pub unresolvable: Vec<i64>,
    /// Placeholders that are tasks on the board — a task captured with an
    /// id pasted into its name — which `merge_nodes` refuses to fold into a
    /// container, since the task row would land on it. Skipped and named
    /// rather than aborting the pass after earlier merges had committed
    /// (found on review); `mecha-graph task-project` or a rename is the
    /// remedy, by hand.
    pub placeholders_skipped: Vec<String>,
    /// Listed placeholder and target ids. Only the owner can merge them.
    pub listed_skipped: Vec<(String, String)>,
    /// `(placeholder id, the node it was standing in for, facts moved)`.
    ///
    /// The third number is the one to read before running this. A placeholder
    /// with facts on it is a belief somebody *accepted* while its subject
    /// stood for nothing; the merge re-points it at the real entity, which is
    /// what the belief's own statement always said. That is a repair, but it
    /// is also a belief changing what it is about, so it is counted out loud
    /// rather than folded into the total.
    pub placeholders_merged: Vec<(String, String, i64)>,
    /// Placeholders whose name is not any live node's id — reported, never
    /// touched. It may be a real entity somebody named oddly.
    pub placeholders_orphaned: Vec<String>,
}

/// Repair the damage from a producer writing node ids into `subject` and
/// `object`, which are names: `linker:knn` did until 24fa9be (the tier was
/// removed on 2026-12-14; its candidates stay in the queue).
///
/// Two repairs, in this order, because the first changes what the second
/// sees:
///
/// 1. **Placeholder nodes**, minted by `accept --create-subjects` on one of
///    these candidates: their *display name* is another node's id, so they
///    are duplicates of a node we can name exactly. Merged into it, which
///    also leaves the id as an alias of the real node — inert for name
///    lookup, and the one spelling that makes an unrepaired candidate
///    resolve somewhere true instead of at a placeholder.
///
///    That last part is why this is not cosmetic. Once a placeholder exists,
///    the *next* candidate carrying that id **resolves** — to the
///    placeholder — so it accepts cleanly and asserts a belief about a node
///    that stands for nothing. A queue item that fails loudly is a bug; one
///    that succeeds into a fiction is the kind this repair exists for.
///
/// 2. **Pending candidate payloads**: `subject`/`object` rewritten from the
///    id to the node's name. Every pending candidate is scanned, not just
///    `linker:knn`'s — `kg_upsert` shares this payload shape, so the same
///    mistake can arrive from an agent, and the check (is this string a
///    node id?) is exact either way.
///
/// Accepted facts are **not** touched: they hold `subject_id`, which was
/// always an id and always correct. This is only about the name-shaped
/// fields of things still waiting for a verdict.
pub fn repair_node_id_payloads(conn: &Connection, dry_run: bool) -> Result<IdPayloadRepair> {
    let mut rep = IdPayloadRepair::default();

    // 1. Placeholders: a node whose display name is some *other* node's id.
    // `id != name` excludes the ordinary case of a node deliberately named
    // after itself, which is what test fixtures and some seeded topics do.
    let placeholders: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, name FROM nodes
             WHERE name IN (SELECT id FROM nodes) AND id != name",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        rows
    };
    for (dup_id, names_id) in placeholders {
        // Probed before the match rather than inside a guard, so the one
        // fallible read here is visibly a read and not a branch condition
        // (found on review).
        let dup_listed = crate::projects::listed(conn, &dup_id)?;
        if dup_listed {
            rep.listed_skipped.push((dup_id, names_id));
            continue;
        }
        let dup_is_task = crate::gtd::is_task(conn, &dup_id)?;
        match crate::graph::get_node(conn, &names_id)? {
            // The same predicate `merge_nodes` refuses on — the kept node's
            // *type* — so a container by type that carries a task row is
            // skipped here rather than aborting the pass there.
            Some(real) if real.node_type != "task" && dup_is_task => {
                rep.placeholders_skipped.push(dup_id);
            }
            Some(real) => {
                let facts: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM fact
                     WHERE subject_id = ?1 OR object_id = ?1",
                    params![dup_id],
                    |r| r.get(0),
                )?;
                if !dry_run {
                    crate::graph::merge_nodes_by(
                        conn,
                        &real.id,
                        &dup_id,
                        &crate::gtd::Who {
                            actor: Some("harness"),
                            surface: Some("repair-node-ids"),
                        },
                    )?;
                }
                rep.placeholders_merged.push((dup_id, real.id, facts));
            }
            None => rep.placeholders_orphaned.push(dup_id),
        }
    }

    // 2. Pending payloads: ids in the name-shaped fields.
    let rows: Vec<(i64, String)> = {
        let mut stmt =
            conn.prepare("SELECT id, payload FROM fact_candidate WHERE status = 'proposed'")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        rows
    };
    for (cid, raw) in rows {
        rep.candidates_scanned += 1;
        let Ok(mut payload) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let mut changed = false;
        let mut stranded = false;
        for field in ["subject", "object"] {
            let Some(value) = payload.get(field).and_then(|v| v.as_str()) else {
                continue;
            };
            // Only strings that ARE a node id. A name that merely looks
            // id-shaped is left exactly as it is: this repair rewrites what
            // it can prove, never what it recognises.
            let looks_like_id = looks_like_node_id(value);
            match crate::graph::get_node(conn, value)? {
                Some(node) => {
                    if let serde_json::Value::Object(map) = &mut payload {
                        map.insert(field.into(), serde_json::Value::String(node.name));
                        changed = true;
                    }
                }
                // An id-shaped string that resolves to nothing: the node was
                // merged or redacted after the proposal. Nothing to rewrite
                // it to, so say so rather than leave it looking repaired.
                None if looks_like_id && crate::graph::resolve_entity(conn, value)?.is_none() => {
                    stranded = true;
                }
                None => {}
            }
        }
        if changed {
            if !dry_run {
                fact::update_candidate_payload(conn, cid, &payload)?;
            }
            rep.payloads_repaired += 1;
        } else if stranded {
            rep.unresolvable.push(cid);
        }
    }
    Ok(rep)
}

/// Retrofit provenance onto co-occurrence facts written before
/// `attach_derivation` existed: they cite no episode, so they were
/// unverifiable, defaulted to the `personal` tier regardless of what
/// they were derived from, and had no world-time clock. Recomputes each
/// one's contributing set and attaches it. Returns (scanned, retiered).
pub fn backfill_npmi_derivation(conn: &Connection) -> Result<(usize, usize)> {
    let rows: Vec<(String, String, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT uid, subject_id, object_id, sensitivity FROM fact
             WHERE extractor = 'npmi' AND object_id IS NOT NULL
               AND episode_id IS NULL
               AND valid_to IS NULL AND invalidated_at IS NULL",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<std::result::Result<_, _>>()?;
        rows
    };
    let (mut scanned, mut retiered) = (0, 0);
    for (uid, a, b, before) in rows {
        let shared = shared_episodes(conn, &a, &b)?;
        if shared.is_empty() {
            continue; // the mentions are gone; leave it for the Verifier to refute
        }
        fact::attach_derivation(conn, &uid, &shared)?;
        scanned += 1;
        if let Some(f) = fact::get_fact_by_uid(conn, &uid)? {
            if f.sensitivity != before {
                retiered += 1;
            }
        }
    }
    Ok((scanned, retiered))
}

/// Backfill first-name aliases for existing persons (new persons get them at
/// creation). Deterministic; collisions are disambiguation's job.
pub fn backfill_firstname_aliases(conn: &Connection) -> Result<usize> {
    let n = conn.execute(
        "INSERT OR IGNORE INTO node_alias (node_id, alias, source)
         SELECT id, substr(canonical_name, 1, instr(canonical_name, ' ') - 1), 'firstname'
         FROM nodes
         WHERE node_type = 'person' AND instr(canonical_name, ' ') > 3",
        [],
    )?;
    Ok(n)
}

/// Run the cascade in order (§7: cheapest and most precise first): the tiers
/// that write direct, deterministic output (alias backfill, temporal join,
/// NPMI), which decay and the rollups read.
///
/// The three tiers that staged candidates for human review (kNN,
/// structural, the Horn rules) were removed on 2026-12-14: they ran at 4–14%
/// human accept (`linker:knn` 18 accepted / 115 rejected, the rules 2/52)
/// and had been opt-in and off since. Their candidates stay in the queue.
pub fn run_cascade(conn: &Connection) -> Result<LinkReport> {
    let mut report = LinkReport::default();
    backfill_firstname_aliases(conn)?;
    let (n, trep) = link_temporal_reported(conn)?; // 3 before 2: its mentions feed NPMI
    report.temporal_mentions = n;
    report.temporal = trep;
    report.npmi_facts = link_npmi(conn)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_memory;
    use crate::episode::{upsert_episode, Episode};
    use crate::graph::{upsert_node, Node};

    fn ep(src: &str, sid: &str, at: &str, end: Option<&str>) -> Episode {
        Episode {
            id: 0,
            uid: String::new(),
            source: src.into(),
            source_id: sid.into(),
            source_ref: None,
            body: format!("episode {sid}"),
            occurred_at: at.into(),
            occurred_end: end.map(|s| s.into()),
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
    fn test_npmi_links_frequent_pairs_not_hubs() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("aim2", "project", "Aim 2")).unwrap();
        upsert_node(&conn, &Node::new("hub", "person", "Hub Person")).unwrap();

        // 12 episodes. Nadia+Aim2 co-occur in 4 (exclusively together);
        // hub appears in all 12 (co-occurs with everyone incidentally).
        for i in 0..12 {
            let (id, _) = upsert_episode(
                &conn,
                &ep("note", &format!("e{i}"), "2026-01-01 10:00:00", None),
            )
            .unwrap();
            add_mention(&conn, id, "hub", "manual", 1.0).unwrap();
            if i < 4 {
                add_mention(&conn, id, "nadia", "manual", 1.0).unwrap();
                add_mention(&conn, id, "aim2", "manual", 1.0).unwrap();
            }
        }

        let n = link_npmi(&conn).unwrap();
        assert!(n >= 1);
        let facts = fact::facts_for_node(&conn, "nadia", 10, crate::trust::Quotes::Omit).unwrap();
        // Pair is ordered lexicographically: (aim2, nadia).
        let to_aim2 = facts
            .iter()
            .find(|f| f.object_id.as_deref() == Some("aim2") || f.subject_id == "aim2");
        assert!(to_aim2.is_some(), "exclusive pair must link");
        // The hub's NPMI with nadia: p(hub,nadia)=4/12 = p(nadia) → npmi vs
        // frequency-corrected — hub-nadia has npmi ~ pmi/-(ln p_ab) where
        // pmi = ln(1/p_hub)=ln(12/12)=0 → npmi 0 < threshold. No hub link.
        let hub_link = facts
            .iter()
            .find(|f| f.object_id.as_deref() == Some("hub") || f.subject_id == "hub");
        assert!(
            hub_link.is_none(),
            "hub co-occurrence must be frequency-corrected away"
        );
    }

    #[test]
    fn test_temporal_join_attributes_attendees() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("june", "person", "June")).unwrap();

        // Meeting 14:00–15:00; Bee recording 14:10–14:50 (coverage 0.67).
        let (cal, _) = upsert_episode(
            &conn,
            &ep(
                "calendar.event",
                "c1",
                "2026-07-30 14:00:00",
                Some("2026-07-30 15:00:00"),
            ),
        )
        .unwrap();
        add_mention(&conn, cal, "june", "attendee", 1.0).unwrap();
        let (bee, _) = upsert_episode(
            &conn,
            &ep(
                "bee.conversation",
                "b1",
                "2026-07-30 14:10:00",
                Some("2026-07-30 14:50:00"),
            ),
        )
        .unwrap();
        // Non-overlapping recording: must NOT be attributed.
        upsert_episode(
            &conn,
            &ep(
                "bee.conversation",
                "b2",
                "2026-07-30 20:00:00",
                Some("2026-07-30 20:30:00"),
            ),
        )
        .unwrap();

        let n = link_temporal(&conn).unwrap();
        assert_eq!(n, 1);

        let m: (String, f64) = conn.query_row(
            "SELECT extractor, confidence FROM mention WHERE episode_id = ?1 AND node_id = 'june'",
            params![bee], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(m.0, "temporal_join");
        assert!(
            m.1 < 1.0,
            "overlap ≠ attendance: confidence must stay under 1.0"
        );
        assert!(m.1 > 0.5, "2/3 coverage should score reasonably");
    }

    /// The repair, and the compounding failure that makes it worth having.
    ///
    /// A candidate carrying a node id in `subject` fails to accept — until
    /// somebody answers that failure with `--create-subjects`, which mints a
    /// node whose *display name* is the id. From then on the id **resolves**,
    /// to that placeholder, and the next candidate carrying it accepts
    /// silently into a fiction. The assertion below that matters is the last
    /// one: after the repair the subject resolves to the real node, not to
    /// the placeholder that was standing where it should have been.
    #[test]
    fn test_repair_rewrites_ids_to_names_and_merges_placeholders() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("topic-1f0a", "topic", "Hyperalignment")).unwrap();
        upsert_node(
            &conn,
            &Node::new("topic-9b3c", "topic", "Functional Alignment"),
        )
        .unwrap();
        // What `accept --create-subjects` left behind: a node named after
        // another node's id.
        upsert_node(&conn, &Node::new("topic-dead", "topic", "topic-1f0a")).unwrap();

        let staged = |subject: &str, object: &str| fact::ProposedFact {
            subject: subject.into(),
            predicate: "related_to".into(),
            object: Some(object.into()),
            object_value: None,
            statement: "Hyperalignment and Functional Alignment — likely related".into(),
            valid_from: None,
            confidence: Some(0.7),
            tags: None,
            ..Default::default()
        };
        let broken = fact::propose_fact(
            &conn,
            &staged("topic-1f0a", "topic-9b3c"),
            "linker:knn",
            None,
        )
        .unwrap();
        // A candidate that was always fine must come through untouched.
        let fine = fact::propose_fact(
            &conn,
            &staged("Hyperalignment", "Functional Alignment"),
            "llm",
            None,
        )
        .unwrap();

        // Before: the id resolves — to the placeholder. This is the silent
        // case, and it is why "it accepts" is not evidence of anything.
        assert_eq!(
            crate::graph::resolve_entity(&conn, "topic-1f0a")
                .unwrap()
                .map(|n| n.id),
            Some("topic-dead".into()),
            "the placeholder is what an id resolves to before the repair"
        );

        let dry = repair_node_id_payloads(&conn, true).unwrap();
        assert_eq!(dry.payloads_repaired, 1);
        assert_eq!(dry.placeholders_merged.len(), 1);
        assert_eq!(
            fact::pending_candidates(&conn, 10).unwrap().len(),
            2,
            "a dry run writes nothing"
        );
        assert!(
            crate::graph::get_node(&conn, "topic-dead")
                .unwrap()
                .is_some(),
            "nor does it merge"
        );

        let r = repair_node_id_payloads(&conn, false).unwrap();
        assert_eq!(r.candidates_scanned, 2);
        assert_eq!(r.payloads_repaired, 1, "only the one holding ids");
        assert_eq!(
            r.placeholders_merged,
            vec![("topic-dead".to_string(), "topic-1f0a".to_string(), 0)]
        );
        assert!(r.unresolvable.is_empty());

        let by_id = |id: i64| {
            fact::pending_candidates(&conn, 10)
                .unwrap()
                .into_iter()
                .find(|c| c.id == id)
                .unwrap()
                .payload
        };
        assert_eq!(by_id(broken)["subject"], "Hyperalignment");
        assert_eq!(by_id(broken)["object"], "Functional Alignment");
        assert_eq!(by_id(fine)["subject"], "Hyperalignment", "left alone");

        // The placeholder is gone, and the id now resolves to the real node
        // — so even an unrepaired candidate carrying it lands somewhere true.
        assert!(crate::graph::get_node(&conn, "topic-dead")
            .unwrap()
            .is_none());
        assert_eq!(
            crate::graph::resolve_entity(&conn, "topic-1f0a")
                .unwrap()
                .map(|n| n.id),
            Some("topic-1f0a".into())
        );
        // And the repaired candidate accepts, which is the whole point.
        fact::accept_candidate(&conn, broken).unwrap();
    }

    /// A name that merely looks id-shaped is not an id: not rewritten, and
    /// not even reported. The repair acts on what it can prove against
    /// `nodes.id`, and reports only on a real `<kind>-<uuid>`.
    ///
    /// Both halves matter. Rewriting a hyphenated name would replace one
    /// entity's subject with another's. *Reporting* it is cheaper and still
    /// wrong: an unresolvable subject is the ordinary state of a pending
    /// candidate, so a loose pattern buries the actual damage in a list of
    /// ordinary ones — which is what the first version of this did, calling
    /// 243 candidates stranded out of 121 affected.
    #[test]
    fn test_repair_leaves_unprovable_strings_alone() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("topic-1f0a", "topic", "Hyperalignment")).unwrap();
        let stage = |subject: &str| {
            fact::propose_fact(
                &conn,
                &fact::ProposedFact {
                    subject: subject.into(),
                    predicate: "related_to".into(),
                    object: Some("Hyperalignment".into()),
                    object_value: None,
                    statement: "x".into(),
                    valid_from: None,
                    confidence: Some(0.7),
                    tags: None,
                    ..Default::default()
                },
                "llm",
                None,
            )
            .unwrap()
        };
        // An ordinary unresolvable subject that happens to carry hyphens.
        let name = stage("some-thing-nobody-has");
        // A real id whose node is gone — merged or redacted since.
        let stray = stage("topic-2b4d7a1e-0000-4000-8000-000000000000");

        let r = repair_node_id_payloads(&conn, false).unwrap();
        assert_eq!(r.payloads_repaired, 0);
        assert_eq!(
            r.unresolvable,
            vec![stray],
            "only the id-shaped one is reported"
        );
        let payload = |id: i64| {
            fact::pending_candidates(&conn, 10)
                .unwrap()
                .into_iter()
                .find(|c| c.id == id)
                .unwrap()
                .payload
        };
        assert_eq!(payload(name)["subject"], "some-thing-nobody-has");
        assert_eq!(
            payload(stray)["subject"],
            "topic-2b4d7a1e-0000-4000-8000-000000000000",
            "never rewritten to a guess"
        );
    }

    #[test]
    fn test_looks_like_node_id_needs_a_real_uuid() {
        assert!(looks_like_node_id(
            "topic-99995377-2ebc-47e9-8065-b24079880def"
        ));
        assert!(looks_like_node_id(
            "event_series-2b4d7a1e-0000-4000-8000-000000000000"
        ));
        // Names, all of them.
        assert!(!looks_like_node_id("gaze-kit"));
        assert!(!looks_like_node_id("some-thing-nobody-has"));
        assert!(!looks_like_node_id("Jean-Luc Picard"));
        assert!(!looks_like_node_id("topic-1f0a"));
        assert!(!looks_like_node_id("Hyperalignment"));
        // A bare uuid with no kind is not one either.
        assert!(!looks_like_node_id("-2b4d7a1e-0000-4000-8000-000000000000"));
    }
}
