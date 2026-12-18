//! Hybrid search (§8.2): BM25 (FTS5) and vector (sqlite-vec) run independently,
//! fused by rank via Reciprocal Rank Fusion (scores aren't comparable across
//! engines). The entity filter is applied FIRST — never let the vector index
//! see a candidate the entity filter already excluded (§8.1).
//!
//! Note on the FTS5-vs-tantivy open decision (§13): this is the FTS5 arm.
//! RRF fusion is engine-agnostic, so a tantivy arm can be swapped in behind
//! the same interface later.

use crate::embed::Embedder;
use crate::error::Result;
use crate::{
    evidence::TierCounts,
    fact::{self, Fact},
    trust::{Quotes, Tier},
};
use rusqlite::{params, Connection};

pub const RRF_K: f64 = 60.0;

#[derive(Debug, Clone)]
pub struct Hit {
    pub id: i64,
    pub score: f64,
    pub via: &'static str, // "bm25" | "vec" | "bm25+vec"
}

/// Sanitize a user query for FTS5 MATCH: quote each term, drop operators.
/// Terms under 3 chars are dropped — the length check runs BEFORE quoting
/// (it used to run after, which let every 1–2 letter word through as an OR
/// term and drowned rare terms in noise).
fn fts_query(q: &str) -> String {
    q.split_whitespace()
        .filter_map(|t| {
            let clean: String = t.chars().filter(|c| c.is_alphanumeric()).collect();
            (clean.len() > 2).then(|| format!("\"{clean}\""))
        })
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn bm25_ranked(
    conn: &Connection,
    fts_table: &str,
    q: &str,
    candidates: Option<&[i64]>,
    limit: usize,
) -> Result<Vec<i64>> {
    let match_expr = fts_query(q);
    if match_expr.is_empty() {
        return Ok(vec![]);
    }
    let sql = format!(
        "SELECT rowid FROM {fts_table} WHERE {fts_table} MATCH ?1 ORDER BY bm25({fts_table}) LIMIT ?2"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let ids: Vec<i64> = stmt
        .query_map(params![match_expr, limit as i64], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(filter_candidates(ids, candidates))
}

fn vec_ranked(
    conn: &Connection,
    vec_table: &str,
    key_col: &str,
    qvec: &[f32],
    candidates: Option<&[i64]>,
    limit: usize,
) -> Result<Vec<i64>> {
    let qjson = serde_json::to_string(qvec)?;
    let sql = format!(
        "SELECT {key_col} FROM {vec_table} WHERE embedding MATCH ?1 AND k = ?2 ORDER BY distance"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let ids: Vec<i64> = stmt
        .query_map(params![qjson, limit as i64], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(filter_candidates(ids, candidates))
}

/// Filter-first semantics: when a candidate set exists (from `mention`), both
/// arms are constrained to it before fusion.
fn filter_candidates(ids: Vec<i64>, candidates: Option<&[i64]>) -> Vec<i64> {
    match candidates {
        None => ids,
        Some(set) => {
            let allowed: std::collections::HashSet<i64> = set.iter().copied().collect();
            ids.into_iter().filter(|i| allowed.contains(i)).collect()
        }
    }
}

/// Reciprocal Rank Fusion, k=60 (§8.2).
pub fn rrf_fuse(bm25: &[i64], vec: &[i64], limit: usize) -> Vec<Hit> {
    let mut scores: std::collections::HashMap<i64, (f64, bool, bool)> =
        std::collections::HashMap::new();
    for (rank, id) in bm25.iter().enumerate() {
        let e = scores.entry(*id).or_insert((0.0, false, false));
        e.0 += 1.0 / (RRF_K + rank as f64 + 1.0);
        e.1 = true;
    }
    for (rank, id) in vec.iter().enumerate() {
        let e = scores.entry(*id).or_insert((0.0, false, false));
        e.0 += 1.0 / (RRF_K + rank as f64 + 1.0);
        e.2 = true;
    }
    let mut hits: Vec<Hit> = scores
        .into_iter()
        .map(|(id, (score, b, v))| Hit {
            id,
            score,
            via: match (b, v) {
                (true, true) => "bm25+vec",
                (true, false) => "bm25",
                _ => "vec",
            },
        })
        .collect();
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(limit);
    hits
}

/// Candidate episode ids for an entity, via `mention` (the §8.1 collapse).
pub fn mention_candidates(conn: &Connection, node_id: &str) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare_cached("SELECT episode_id FROM mention WHERE node_id = ?1")?;
    let ids = stmt
        .query_map(params![node_id], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(ids)
}

/// Every episode belonging to one of `sources` — the candidate collapse for
/// a source-scoped read.
///
/// Filter-FIRST, like tags and unlike sensitivity, and the difference
/// matters: post-filtering a fused result set would ask "what are the best
/// hits overall, of which show me the Bee ones", which returns nothing when
/// the top of the ranking is calendar. Two agents reading different sources
/// need each source ranked on its own terms.
pub fn source_candidates(conn: &Connection, sources: &[String]) -> Result<Vec<i64>> {
    if sources.is_empty() {
        return Ok(vec![]);
    }
    let ph = sources.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let mut stmt = conn.prepare(&format!("SELECT id FROM episode WHERE source IN ({ph})"))?;
    let ids = stmt
        .query_map(rusqlite::params_from_iter(sources), |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(ids)
}

/// The distinct episode sources present in the graph, for validating a
/// source filter against reality instead of letting a typo return silence.
pub fn known_sources(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT DISTINCT source FROM episode ORDER BY source")?;
    let rows = stmt
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(rows)
}

/// Hybrid episode search. `entity_filter`, `tag_filter` and `source_filter`
/// each collapse the candidate set first and intersect when combined (§8.1
/// filter-first); `include_private` gates the §10 sensitivity tiers (default
/// retrieval excludes private+).
///
/// `Some(embedder)` means the caller already probed it with
/// [`Embedder::available`]; a failure to embed is an error, not an empty
/// vector arm.
#[allow(clippy::too_many_arguments)]
pub fn hybrid_episodes(
    conn: &Connection,
    embedder: Option<&Embedder>,
    query: &str,
    entity_filter: Option<&str>,
    tag_filter: Option<&[i64]>,
    source_filter: Option<&[i64]>,
    include_private: bool,
    k: usize,
) -> Result<Vec<Hit>> {
    let entity_cands: Option<Vec<i64>> = match entity_filter {
        Some(node_id) => Some(mention_candidates(conn, node_id)?),
        None => None,
    };
    // Intersect whichever filters are present. Folded rather than matched
    // pairwise: three filters is where the 2×2 match stopped scaling, and a
    // fourth would not need touching this again.
    let mut candidates: Option<Vec<i64>> = None;
    for present in [
        entity_cands,
        tag_filter.map(<[i64]>::to_vec),
        source_filter.map(<[i64]>::to_vec),
    ] {
        candidates = match (candidates, present) {
            (None, next) => next,
            (Some(acc), None) => Some(acc),
            (Some(acc), Some(next)) => {
                let set: std::collections::HashSet<i64> = next.into_iter().collect();
                Some(acc.into_iter().filter(|i| set.contains(i)).collect())
            }
        };
    }
    let cand_slice = candidates.as_deref();

    let pool = k * 3; // over-fetch each arm before fusion
    let bm25 = bm25_ranked(conn, "fts_episode", query, cand_slice, pool)?;
    // No probe here: the caller's `available()` gate made `embedder` what it
    // is, and probing again per arm doubled the wait on a server that never
    // came up (found on review). A server that dies mid-run is an error out
    // of `embed_query`, not a silently empty vector arm.
    // Stored vectors of another identity are never ranked against this
    // model's query: the arm drops out, said once on stderr.
    let vec = match crate::embed::for_stored_vectors(conn, embedder) {
        Some(e) => {
            let qvec = e.embed_query(query)?;
            vec_ranked(conn, "vec_episode", "episode_id", &qvec, cand_slice, pool)?
        }
        None => vec![],
    };

    let mut hits = rrf_fuse(&bm25, &vec, k * 2);

    if !include_private {
        let mut allowed: std::collections::HashSet<i64> = std::collections::HashSet::new();
        let mut stmt = conn
            .prepare_cached("SELECT id FROM episode WHERE sensitivity IN ('public','personal')")?;
        for id in stmt.query_map([], |r| r.get::<_, i64>(0))? {
            allowed.insert(id?);
        }
        hits.retain(|h| allowed.contains(&h.id));
    }
    hits.truncate(k);
    Ok(hits)
}

// Provisional until measured against retrieval quality.
const CONFIRMED_WEIGHT: f64 = 1.0;
const REPEATED_WEIGHT: f64 = 0.95;
const UNVERIFIED_WEIGHT: f64 = 0.8;

/// Keep enough relevance for a strong shadow match to make the pack and
/// earn review through retrieval. At equal relevance and evidence tier,
/// the discount keeps it behind an accepted fact.
const SHADOW_WEIGHT: f64 = 0.8;

#[derive(Debug, Clone)]
pub struct FactHit {
    pub id: i64,
    pub score: f64,
    pub via: &'static str,
    pub fact: Fact,
}

impl FactHit {
    pub(crate) fn new(fact: Fact, score: f64, via: &'static str) -> Self {
        Self {
            id: fact.id,
            score,
            via,
            fact,
        }
    }
}

/// Discount relevance by evidence, never excluding an unverified claim.
pub(crate) fn rank_facts(hits: &mut [FactHit]) {
    for h in hits.iter_mut() {
        h.score *= match h.fact.evidence.evidence_tier {
            Tier::Confirmed => CONFIRMED_WEIGHT,
            Tier::Repeated => REPEATED_WEIGHT,
            Tier::Unverified => UNVERIFIED_WEIGHT,
        };
        if h.fact.is_shadow() {
            h.score *= SHADOW_WEIGHT;
        }
    }
    order_facts(hits);
}

/// Sort again after the router adds demand, without discounting twice.
/// Accepted facts win ties.
pub(crate) fn order_facts(hits: &mut [FactHit]) {
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.fact.is_shadow().cmp(&b.fact.is_shadow()))
    });
}

/// Rank live facts of either polarity, with the same sensitivity gate
/// as hybrid_episodes. The caller has already probed any embedder.
pub fn hybrid_facts(
    conn: &Connection,
    embedder: Option<&Embedder>,
    query: &str,
    include_private: bool,
    k: usize,
) -> Result<Vec<FactHit>> {
    let mut hits = fact_pool(
        conn,
        embedder,
        query,
        include_private,
        k,
        Quotes::for_read(include_private),
    )?;
    rank_facts(&mut hits);
    hits.truncate(k);
    Ok(hits)
}

fn fact_pool(
    conn: &Connection,
    embedder: Option<&Embedder>,
    query: &str,
    include_private: bool,
    k: usize,
    quotes: Quotes,
) -> Result<Vec<FactHit>> {
    let pool = k * 3;
    let bm25 = bm25_ranked(conn, "fts_fact", query, None, pool)?;
    // The caller already probed availability. Probing again per arm
    // doubled the wait when the server never came up. If it dies mid-run,
    // propagate the embed_query error instead of dropping the vector arm.
    let vec = match crate::embed::for_stored_vectors(conn, embedder) {
        Some(e) => {
            let qvec = e.embed_query(query)?;
            vec_ranked(conn, "vec_fact", "fact_id", &qvec, None, pool)?
        }
        None => vec![],
    };
    let hits = rrf_fuse(&bm25, &vec, k * 2);
    // fts_fact and vec_fact index every fact ever written. Always check
    // liveness, even for private reads. On 2026-08-13, while retracting
    // 536 phantom co-occurrence facts, we saw them resurface in search.
    // Deliberately keep both polarities. A live denial is knowledge,
    // and the pack's denial flag surfaces contested beliefs.
    let ids: Vec<_> = hits.iter().map(|h| h.id).collect();
    let mut stmt = conn.prepare_cached(
        "SELECT * FROM fact WHERE id IN (SELECT value FROM json_each(?1))
         AND valid_to IS NULL AND invalidated_at IS NULL
         AND (?2 OR sensitivity IN ('public','personal'))",
    )?;
    let mut facts = stmt
        .query_map(
            params![serde_json::to_string(&ids)?, include_private],
            |r| {
                let f = fact::row_to_fact(r)?;
                Ok((f.id, f))
            },
        )?
        .collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()?;
    fact::attach_evidence(conn, facts.values_mut(), quotes);
    Ok(hits
        .into_iter()
        .filter_map(|h| facts.remove(&h.id).map(|f| FactHit::new(f, h.score, h.via)))
        .collect())
}

#[derive(serde::Serialize)]
pub struct Comparison {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub evidence_off: bool,
    pub old: TierCounts,
    pub new: TierCounts,
    pub positions_changed: usize,
    pub entered: usize,
    pub left: usize,
}

/// Compare two rankings of one keyword pool without logging the query,
/// touching the demand ledger, or exposing identifiers to the caller.
pub fn compare_facts(conn: &Connection, query: &str, k: usize) -> Result<Comparison> {
    const OLD_SHADOW_WEIGHT: f64 = 0.8;
    let mut hits = fact_pool(conn, None, query, false, k, Quotes::Omit)?;
    let evidence_off = hits.iter().any(|hit| hit.fact.evidence_off);
    let mut old: Vec<_> = hits
        .iter()
        .map(|h| {
            let score = if h.fact.is_shadow() {
                h.score * OLD_SHADOW_WEIGHT
            } else {
                h.score
            };
            (h.id, score, h.fact.evidence.evidence_tier)
        })
        .collect();
    old.sort_by(|a, b| b.1.total_cmp(&a.1));
    old.truncate(k);
    rank_facts(&mut hits);
    hits.truncate(k);
    let mut before = TierCounts::default();
    let mut after = TierCounts::default();
    for &(_, _, tier) in &old {
        before.add(tier);
    }
    for h in &hits {
        after.add(h.fact.evidence.evidence_tier);
    }
    let previous: std::collections::HashSet<_> = old.iter().map(|h| h.0).collect();
    let current: std::collections::HashSet<_> = hits.iter().map(|h| h.id).collect();
    Ok(Comparison {
        evidence_off,
        old: before,
        new: after,
        positions_changed: old.iter().zip(&hits).filter(|(a, b)| a.0 != b.id).count(),
        entered: current.difference(&previous).count(),
        left: previous.difference(&current).count(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_memory;
    use crate::episode::{add_mention, upsert_episode, Episode};
    use crate::graph::{upsert_node, Node};

    fn ep(source_id: &str, body: &str) -> Episode {
        Episode {
            id: 0,
            uid: String::new(),
            source: "note".into(),
            source_id: source_id.into(),
            source_ref: None,
            body: body.into(),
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
        }
    }

    #[test]
    fn test_private_derived_fact_excluded_by_default() {
        // The V008 leak regression: a fact extracted from a private episode
        // must not surface through default fact retrieval even though the
        // episode itself is already excluded.
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("bayview", "org", "Bayview Institute")).unwrap();

        let mut private_ep = ep("bee-1", "confidential chat about the offer");
        private_ep.sensitivity = "private".into();
        let (eid, _) = upsert_episode(&conn, &private_ep).unwrap();

        crate::fact::assert_fact(
            &conn,
            "nadia",
            "works_at",
            Some("bayview"),
            None,
            "Nadia works at Bayview Institute",
            Some(eid),
            None,
            0.9,
            "llm",
        )
        .unwrap();

        let default = hybrid_facts(&conn, None, "Nadia Bayview Institute", false, 10).unwrap();
        assert!(
            default.is_empty(),
            "private-derived fact must not leak into default retrieval"
        );

        let opted_in = hybrid_facts(&conn, None, "Nadia Bayview Institute", true, 10).unwrap();
        assert_eq!(opted_in.len(), 1, "include_private must still surface it");
    }

    #[test]
    fn test_retracted_beliefs_are_not_served() {
        // Regression for a live bug (2026-08-13): fts_fact/vec_fact index
        // every fact ever written, so retracted beliefs kept being served
        // — every supersede since the correction loop shipped was
        // cosmetic as far as retrieval was concerned.
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("ada", "person", "Ada")).unwrap();
        upsert_node(&conn, &Node::new("westfield", "org", "Westfield")).unwrap();
        let keep = crate::fact::assert_fact(
            &conn,
            "ada",
            "works_at",
            Some("westfield"),
            None,
            "Ada works at Westfield Neuroscience",
            None,
            None,
            0.9,
            "llm",
        )
        .unwrap();
        let superseded = crate::fact::assert_fact(
            &conn,
            "ada",
            "member_of",
            Some("westfield"),
            None,
            "Ada belongs to Westfield Neuroscience lab",
            None,
            None,
            0.9,
            "llm",
        )
        .unwrap();
        let decayed = crate::fact::assert_fact(
            &conn,
            "ada",
            "related_to",
            Some("westfield"),
            None,
            "Ada and Westfield Neuroscience frequently co-occur",
            None,
            None,
            0.5,
            "npmi",
        )
        .unwrap();
        let phantom = crate::fact::assert_fact(
            &conn,
            "ada",
            "about",
            Some("westfield"),
            None,
            "Ada mentioned Westfield Neuroscience once",
            None,
            None,
            0.5,
            "npmi",
        )
        .unwrap();

        assert_eq!(
            hybrid_facts(&conn, None, "Westfield Neuroscience", true, 10)
                .unwrap()
                .len(),
            4
        );

        crate::fact::supersede_fact(&conn, &superseded, None).unwrap();
        crate::fact::close_valid_time(&conn, &decayed, None).unwrap();
        crate::fact::invalidate_never_true(&conn, &phantom).unwrap();

        let hits = hybrid_facts(&conn, None, "Westfield Neuroscience", true, 10).unwrap();
        let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
        let id_of = |uid: &str| {
            crate::fact::get_fact_by_uid(&conn, uid)
                .unwrap()
                .unwrap()
                .id
        };
        assert_eq!(
            ids,
            vec![id_of(&keep)],
            "all three retraction semantics must remove a fact from retrieval"
        );
    }

    #[test]
    fn a_close_keyword_match_prefers_the_reviewed_fact() {
        // Review-on-use: an unserved fact can never earn review, so shadow
        // facts must appear. The shadow fact is inserted first so it
        // would win without the shadow discount.
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("ada", "person", "Ada")).unwrap();
        upsert_node(&conn, &Node::new("iris", "person", "Iris")).unwrap();
        let shadow = crate::fact::assert_fact(
            &conn,
            "ada",
            "works_on",
            None,
            Some("the reef survey"),
            "Ada charts the reef survey transects",
            None,
            None,
            0.9,
            "llm",
        )
        .unwrap();
        conn.execute(
            "UPDATE fact SET tier = 'shadow' WHERE uid = ?1",
            params![shadow],
        )
        .unwrap();
        let reviewed = crate::fact::assert_fact(
            &conn,
            "iris",
            "works_on",
            None,
            Some("the reef survey"),
            "Iris charts the reef survey transects",
            None,
            None,
            0.9,
            "llm",
        )
        .unwrap();

        let hits = hybrid_facts(&conn, None, "reef survey transects", true, 10).unwrap();
        let uid_of = |id: i64| -> String {
            conn.query_row("SELECT uid FROM fact WHERE id = ?1", params![id], |r| {
                r.get(0)
            })
            .unwrap()
        };
        let uids: Vec<String> = hits.iter().map(|h| uid_of(h.id)).collect();
        assert!(uids.contains(&shadow), "shadow facts must still be served");
        assert_eq!(
            uids.first(),
            Some(&reviewed),
            "at equal relevance the reviewed fact must rank first"
        );
    }

    #[test]
    fn test_live_negation_is_still_served() {
        // Liveness is filtered; polarity is not. A live negation is real
        // knowledge and the pack's `denial` flag surfaces the conflict.
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("ada", "person", "Ada")).unwrap();
        upsert_node(&conn, &Node::new("westfield", "org", "Westfield")).unwrap();
        crate::fact::assert_negative_fact(
            &conn,
            "ada",
            "works_at",
            Some("westfield"),
            None,
            "Ada does NOT work at Westfield Neuroscience",
            None,
            0.9,
            "user",
        )
        .unwrap();
        assert_eq!(
            hybrid_facts(&conn, None, "Westfield Neuroscience", true, 10)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn test_rrf_fusion_prefers_agreement() {
        // Doc 5 appears mid-rank in both arms; doc 1 tops one arm only.
        let bm25 = vec![1, 5, 2];
        let vecr = vec![9, 5, 7];
        let hits = rrf_fuse(&bm25, &vecr, 10);
        assert_eq!(hits[0].id, 5, "doc in both arms should win");
        assert_eq!(hits[0].via, "bm25+vec");
    }

    #[test]
    fn test_entity_filter_first() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("iris", "person", "Iris")).unwrap();

        // Two episodes about "pilot", only one mentions Iris.
        let (id1, _) = upsert_episode(&conn, &ep("a", "pilot data discussion with Iris")).unwrap();
        let (_id2, _) = upsert_episode(&conn, &ep("b", "pilot program for undergrads")).unwrap();
        add_mention(&conn, id1, "iris", "manual", 1.0).unwrap();

        let unfiltered = hybrid_episodes(&conn, None, "pilot", None, None, None, true, 10).unwrap();
        assert_eq!(unfiltered.len(), 2);

        let filtered =
            hybrid_episodes(&conn, None, "pilot", Some("iris"), None, None, true, 10).unwrap();
        assert_eq!(
            filtered.len(),
            1,
            "entity filter must collapse the candidate set"
        );
        assert_eq!(filtered[0].id, id1);
    }

    #[test]
    fn test_private_excluded_by_default() {
        let conn = open_memory().unwrap();
        let mut e = ep("p1", "private conversation about health");
        e.sensitivity = "private".into();
        upsert_episode(&conn, &e).unwrap();

        let default = hybrid_episodes(
            &conn,
            None,
            "health conversation",
            None,
            None,
            None,
            false,
            10,
        )
        .unwrap();
        assert!(
            default.is_empty(),
            "private must be excluded from default retrieval"
        );

        let opted_in = hybrid_episodes(
            &conn,
            None,
            "health conversation",
            None,
            None,
            None,
            true,
            10,
        )
        .unwrap();
        assert_eq!(opted_in.len(), 1);
    }

    #[test]
    fn test_vec_roundtrip() {
        // Verifies vec0 virtual tables work end-to-end with JSON-text vectors.
        let conn = open_memory().unwrap();
        let (id, _) = upsert_episode(&conn, &ep("v1", "vector test episode")).unwrap();
        let fake: Vec<f32> = (0..768).map(|i| (i as f32) / 768.0).collect();
        conn.execute(
            "INSERT INTO vec_episode (episode_id, embedding) VALUES (?1, ?2)",
            params![id, serde_json::to_string(&fake).unwrap()],
        )
        .unwrap();

        let got = vec_ranked(&conn, "vec_episode", "episode_id", &fake, None, 5).unwrap();
        assert_eq!(got, vec![id]);
    }
}

#[cfg(test)]
mod serving_tests {
    use crate::{
        db::open_memory,
        fact,
        graph::{upsert_node, Node},
        router,
    };
    use rusqlite::Connection;
    use serde_json::{to_value, Value};

    fn fixture() -> Connection {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("fixture", "topic", "Kilnfixture")).unwrap();
        conn.execute_batch(
            "INSERT INTO episode (id,uid,source,source_id,body,occurred_at,content_hash)
            VALUES (1,'a','note','a','Clay test one','2026-01-01','a'),
                   (2,'b','note','b','Clay test two','2026-01-02','b'),
                   (3,'c','agent:fixture','c','Echo','2026-01-03','c'),
                   (4,'d','mail','d','Restricted','2026-01-04','d');
            UPDATE episode SET sensitivity='private' WHERE id=4;",
        )
        .unwrap();
        conn
    }

    fn add(conn: &Connection, value: &str, ep: Option<i64>, method: &str) -> String {
        fact::assert_fact(
            conn,
            "fixture",
            "uses",
            None,
            Some(value),
            value,
            ep,
            None,
            0.99,
            method,
        )
        .unwrap()
    }

    #[test]
    fn duplicated_fact_ids_keep_the_quote() {
        use crate::trust::{evidence_by_uid, evidence_for, Quotes::PublicAndPersonal};
        let conn = fixture();
        let uid = add(&conn, "glaze", Some(1), "llm");
        let mut f = fact::get_fact_by_uid(&conn, &uid).unwrap().unwrap();
        let id = f.id;
        let ids = evidence_for(&conn, &[id, id], PublicAndPersonal);
        let uids = evidence_by_uid(&conn, &[&uid, &uid], PublicAndPersonal).unwrap();
        let mut copy = f.clone();
        fact::attach_evidence(&conn, [&mut f, &mut copy], PublicAndPersonal);
        for ev in [
            &ids.by_id[&id],
            &uids.by_id[&uid].evidence,
            &f.evidence,
            &copy.evidence,
        ] {
            assert_eq!(ev.quote.as_deref(), Some("Clay test one"));
        }
    }

    #[test]
    fn boot_rejects_unmeasurable_facts() {
        let conn = fixture();
        add(&conn, "glaze", Some(1), "llm");
        conn.execute_batch("DROP TABLE fact_observation").unwrap();
        assert!(matches!(
            crate::gtd::generate_memory_md(&conn, 500),
            Err(crate::Error::EvidenceUnavailable)
        ));
    }

    fn pack(conn: &Connection) -> Vec<Value> {
        let result = router::query(conn, None, "glaze", 10, 4000, false, None).unwrap();
        result
            .items
            .into_iter()
            .filter(|i| i.kind == "fact")
            .map(|i| to_value(i).unwrap())
            .collect()
    }

    #[test]
    fn evidence_orders_accepted_facts_and_follows_them_into_context() {
        let conn = fixture();
        let single = add(&conn, "glaze", Some(1), "llm");
        let repeated = add(&conn, "glaze samples", Some(1), "llm");
        add(&conn, "glaze samples", Some(2), "llm");
        let confirmed = add(&conn, "glaze samples stored", Some(1), "manual");
        let rows = pack(&conn);
        assert_eq!(rows.len(), 3);
        for (row, uid, tier) in [
            (&rows[0], confirmed, "confirmed"),
            (&rows[1], repeated, "repeated"),
            (&rows[2], single, "unverified"),
        ] {
            assert_eq!(row["id"], uid);
            assert_eq!(row["evidence_tier"], tier);
        }
        assert!(rows[0].get("quote").is_none());
        assert_eq!(rows[1]["quote"], "Clay test one");
        assert_eq!(rows[2]["quote"], "Clay test one");
        let ctx =
            to_value(crate::context::assemble_context(&conn, "fixture", 2000).unwrap()).unwrap();
        assert_eq!(ctx["fact_evidence"][0]["evidence_tier"], "confirmed");
        assert_eq!(ctx["fact_evidence"][1]["quote"], "Clay test one");
        assert_eq!(ctx["facts"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn ladder_acceptance_and_candidate_quote_do_not_raise_trust() {
        let conn = fixture();
        let uid = add(&conn, "glaze", Some(1), "llm");
        conn.execute("INSERT INTO fact_candidate (payload,episode_id,status,proposed_by,fact_uid,reviewed_by,accepted_by_ladder)
         VALUES ('{\"evidence\":\"Clay test\"}',1,'accepted','llm',?1,'auto',1)",[&uid]).unwrap();
        let report = to_value(crate::evidence::report(&conn).unwrap()).unwrap();
        assert_eq!(
            report["tiers"]["by_route"]["precheck_auto"]["unverified"],
            1
        );
        let row = &pack(&conn)[0];
        assert_eq!(row["evidence_tier"], "unverified");
        assert_eq!(row["quote"], "Clay test");
        assert_eq!(
            fact::get_fact_by_uid(&conn, &uid).unwrap().unwrap().tier,
            "reviewed"
        );
    }

    #[test]
    fn quotes_respect_provenance_privacy_and_omission() {
        let conn = fixture();
        let uid = add(&conn, "glaze", None, "llm");
        let id = fact::get_fact_by_uid(&conn, &uid).unwrap().unwrap().id;
        for ep in [3, 4] {
            fact::record_observation(&conn, id, Some(ep), "corroborated", "llm", None).unwrap();
        }
        let rows = pack(&conn);
        assert_eq!(rows[0]["evidence_tier"], "unverified");
        assert!(rows[0].get("quote").is_none());
        let included =
            to_value(router::query(&conn, None, "glaze", 10, 4000, true, None).unwrap()).unwrap();
        assert_eq!(included["items"][0]["quote"], "Restricted");
        fact::record_observation(&conn, id, None, "verified", "user", None).unwrap();
        let row = &pack(&conn)[0];
        assert_eq!(row["evidence_tier"], "confirmed");
        assert!(row.get("quote").is_none());
    }

    #[test]
    fn denial_keeps_its_tier_without_quoting_the_affirmation() {
        let conn = fixture();
        upsert_node(&conn, &Node::new("glaze", "topic", "Amber glaze")).unwrap();
        conn.execute(
            "UPDATE episode SET body='Kilnfixture uses Amber glaze.' WHERE id=1",
            [],
        )
        .unwrap();
        let uid = fact::assert_negative_fact(
            &conn,
            "fixture",
            "uses",
            Some("glaze"),
            None,
            "Kilnfixture does not use Amber glaze.",
            Some(1),
            0.99,
            "correction",
        )
        .unwrap();
        let rows = pack(&conn);
        assert_eq!(rows[0]["id"], uid);
        assert_eq!(rows[0]["evidence_tier"], "unverified");
        assert!(rows[0].get("quote").is_none());
    }

    fn add_shadow(conn: &Connection) -> String {
        let shadow = add(conn, "glaze", None, "llm");
        conn.execute("UPDATE fact SET tier='shadow' WHERE uid=?1", [&shadow])
            .unwrap();
        shadow
    }

    #[test]
    fn accepted_wins_at_equal_relevance_and_evidence() {
        let conn = fixture();
        let shadow = add_shadow(&conn);
        let accepted = add(&conn, "glaze samples", None, "llm");
        let mut hits =
            super::fact_pool(&conn, None, "glaze", false, 2, crate::trust::Quotes::Omit).unwrap();
        for hit in &mut hits {
            hit.score = 1.0;
        }
        super::rank_facts(&mut hits);
        assert_eq!(hits[0].fact.uid, accepted);
        assert_eq!(hits[1].fact.uid, shadow);
        assert_eq!(hits[1].score, hits[0].score * 0.8);

        // Even if final scores tie after demand, the accepted fact wins.
        hits.reverse();
        hits[0].score = hits[1].score;
        super::order_facts(&mut hits);
        assert_eq!(hits[0].fact.uid, accepted);
    }

    #[test]
    fn strongly_relevant_shadow_makes_the_top_k_among_accepted_facts() {
        let conn = fixture();
        let shadow = add_shadow(&conn);
        for i in 0..35 {
            add(&conn, &format!("glaze samples {i}"), None, "llm");
        }
        // With just the keyword arm, 0.8 / (60 + 1) beats 1 / (60 + 20).
        let hits = super::hybrid_facts(&conn, None, "glaze", false, 20).unwrap();
        assert_eq!(hits.len(), 20);
        assert!(hits.iter().any(|h| h.fact.uid == shadow));
    }

    #[test]
    fn router_discounts_a_shadow_once_and_records_its_use() {
        let conn = fixture();
        let shadow = add_shadow(&conn);
        let result =
            router::query(&conn, None, "glaze", 10, 4000, false, Some("kg_query")).unwrap();
        assert_eq!(result.items[0].id, shadow);
        let expected = 1.0 / (super::RRF_K + 1.0) * super::UNVERIFIED_WEIGHT * 0.8;
        assert!((result.items[0].score - expected).abs() < 1e-12);
        let touches: i64 = conn
            .query_row(
                "SELECT touches FROM retrieval_touch WHERE kind='fact' AND ref_id=?1",
                [&shadow],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(touches, 1);
    }

    #[test]
    fn surfaced_counted_measures_only_the_returned_page() {
        use crate::trust::{Tier, MEASURED_FACTS};
        let conn = fixture();
        for value in ["clay", "glaze", "slip"] {
            add(&conn, value, Some(1), "llm");
            add(&conn, value, Some(2), "llm");
        }
        conn.execute_batch(
            "UPDATE fact SET tier='shadow';
             INSERT INTO retrieval_touch (kind, ref_id, touches, first_at, last_at)
             SELECT 'fact', uid, 1, datetime('now'), datetime('now') FROM fact",
        )
        .unwrap();
        MEASURED_FACTS.set(0);
        let (page, total) = crate::shadow::surfaced_counted(&conn, 2).unwrap();
        assert_eq!((page.len(), total), (2, 3));
        assert_eq!(MEASURED_FACTS.get(), page.len());
        for row in page {
            assert_eq!(row.fact.evidence.evidence_tier, Tier::Repeated);
            assert_eq!(row.fact.evidence.quote.as_deref(), Some("Clay test one"));
        }
    }

    #[test]
    fn context_charges_the_tier_once_and_includes_the_quote() {
        let conn = fixture();
        add(&conn, "glaze", Some(1), "llm");
        // Four tokens for the labeled line and three for the quote.
        let ctx = crate::context::assemble_context(&conn, "fixture", 25).unwrap();
        assert_eq!(ctx.facts, ["glaze [unverified]"]);
        assert_eq!(
            ctx.fact_evidence[0].evidence.quote.as_deref(),
            Some("Clay test one")
        );
        let small = crate::context::assemble_context(&conn, "fixture", 20).unwrap();
        assert!(small.truncated && small.facts.is_empty());
    }

    #[test]
    fn node_reranking_measures_at_most_three_times_the_limit() {
        let conn = fixture();
        for i in 0..3 {
            add(&conn, &format!("glaze samples {i}"), None, "llm");
        }
        let fourth = add(&conn, "glaze", None, "manual");
        conn.execute("UPDATE fact SET weight=0.95 WHERE uid=?1", [&fourth])
            .unwrap();
        assert_ne!(
            fact::facts_for_node(&conn, "fixture", 1, crate::trust::Quotes::Omit).unwrap()[0].uid,
            fourth
        );
        assert_eq!(
            fact::facts_for_node(&conn, "fixture", 2, crate::trust::Quotes::Omit).unwrap()[0].uid,
            fourth
        );
        assert_eq!(
            fact::facts_for_node(&conn, "fixture", -1, crate::trust::Quotes::Omit)
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn boot_and_summary_context_label_the_claim_and_its_source() {
        let conn = fixture();
        add(&conn, "glaze", Some(1), "llm");
        add(&conn, "clay", None, "manual");
        let boot = crate::gtd::generate_memory_md(&conn, 500).unwrap();
        let summary = crate::summarize::summary_evidence(&conn, "fixture")
            .unwrap()
            .unwrap();
        for text in [&boot, &summary] {
            assert!(text.find("confirmed").unwrap() < text.find("unverified").unwrap());
        }
        assert!(!boot.contains("Clay test one"));
        assert!(summary.contains("Clay test one"));
    }

    #[test]
    fn boot_budget_keeps_twenty_facts_people_and_projects() {
        let conn = fixture();
        upsert_node(&conn, &Node::new("potter", "person", "Kit")).unwrap();
        upsert_node(&conn, &Node::new("project", "project", "Kiln trials")).unwrap();
        conn.execute(
            "INSERT INTO person_interaction (node_id, interaction_count) VALUES ('potter', 7)",
            [],
        )
        .unwrap();
        let mut body = String::new();
        for i in 0..25 {
            let claim = format!("Glaze sample {i}");
            body.push_str(&format!("{claim}. {}", "Padding. ".repeat(30)));
            add(&conn, &claim, Some(1), "llm");
        }
        conn.execute("UPDATE episode SET body=?1 WHERE id=1", [&body])
            .unwrap();
        let boot = crate::gtd::generate_memory_md(&conn, 500).unwrap();
        assert_eq!(boot.matches("[unverified]").count(), 20);
        assert!(!boot.contains("Padding"));
        assert!(boot.contains("Kit: 7 interactions"));
        assert!(boot.contains("Kiln trials (last activity"));
    }

    #[test]
    fn long_citations_show_the_passage_mentioning_the_fact() {
        let conn = fixture();
        let body = format!(
            "{}The glaze passed the firing test.",
            "Other material. ".repeat(40)
        );
        conn.execute("UPDATE episode SET body=?1 WHERE id=1", [&body])
            .unwrap();
        add(&conn, "glaze", Some(1), "llm");
        let rows = pack(&conn);
        let quote = rows[0]["quote"].as_str().unwrap();
        assert!(body.contains(quote) && quote.contains("glaze") && quote.chars().count() <= 240);
    }

    #[test]
    fn transcript_quotes_match_private_speech_only_and_reject_empty_needles() {
        use crate::trust::{evidence_for, Quotes};
        let conn = fixture();
        conn.execute_batch("UPDATE episode SET source='bee.conversation',body='Summary mentions glaze.' WHERE id=4;
            INSERT INTO episode_utterance (episode_id,seq,speaker,text)
            VALUES (4,0,'Unknown','Opening words.'),(4,1,'Owner','I use blue GLAZE.');").unwrap();
        let uid = add(&conn, "glaze", Some(4), "llm");
        let id = fact::get_fact_by_uid(&conn, &uid).unwrap().unwrap().id;
        let quote = |policy| {
            let batch = evidence_for(&conn, &[id], policy);
            assert!(!batch.evidence_off);
            batch.by_id[&id].quote.clone()
        };
        assert_eq!(quote(Quotes::PublicAndPersonal), None);
        assert_eq!(quote(Quotes::Omit), None);
        assert_eq!(
            quote(Quotes::IncludePrivate).as_deref(),
            Some("Owner: I use blue GLAZE.")
        );
        conn.execute(
            "INSERT INTO fact_candidate (payload,episode_id,status,proposed_by,fact_uid)
            VALUES (json_object('evidence','Summary mentions'),4,'accepted','llm',?1)",
            [uid],
        )
        .unwrap();
        conn.execute("DELETE FROM episode_utterance WHERE seq=1", [])
            .unwrap();
        assert_eq!(quote(Quotes::IncludePrivate), None);
        for (statement, object) in [("glaze", ""), ("  ", "glaze"), ("", "   ")] {
            conn.execute(
                "UPDATE fact SET statement=?1, object_value=?2 WHERE id=?3",
                rusqlite::params![statement, object, id],
            )
            .unwrap();
            assert_eq!(quote(Quotes::IncludePrivate), None);
        }
        conn.execute("UPDATE fact SET object_value='words' WHERE id=?1", [id])
            .unwrap();
        assert_eq!(
            quote(Quotes::IncludePrivate).as_deref(),
            Some("Unknown: Opening words.")
        );
    }

    #[test]
    fn an_empty_object_is_not_found_at_the_start_of_every_episode() {
        // instr(body, '') is 1 in SQLite, not 0: an empty needle would
        // quote the opening lines of an episode that never mentions the claim.
        let conn = fixture();
        let body = "Other material. ".repeat(40);
        conn.execute("UPDATE episode SET body=?1 WHERE id=1", [&body])
            .unwrap();
        fact::assert_fact(
            &conn,
            "fixture",
            "uses",
            None,
            Some(""),
            "glaze",
            Some(1),
            None,
            0.99,
            "llm",
        )
        .unwrap();
        let rows = pack(&conn);
        assert_eq!(rows[0]["evidence_tier"], "unverified");
        assert!(rows[0].get("quote").is_none());
    }

    #[test]
    fn a_long_episode_that_never_mentions_the_fact_gives_no_quote() {
        let conn = fixture();
        let body = "Other material. ".repeat(40);
        conn.execute("UPDATE episode SET body=?1 WHERE id=1", [&body])
            .unwrap();
        add(&conn, "glaze", Some(1), "llm");
        let rows = pack(&conn);
        assert_eq!(rows[0]["evidence_tier"], "unverified");
        assert!(rows[0].get("quote").is_none());
    }

    #[test]
    fn shadow_cannot_outscore_an_equally_relevant_accepted_fact() {
        use super::{CONFIRMED_WEIGHT, SHADOW_WEIGHT, UNVERIFIED_WEIGHT};
        const { assert!(SHADOW_WEIGHT <= UNVERIFIED_WEIGHT / CONFIRMED_WEIGHT) }
    }

    #[test]
    fn bare_uid_lookup_leaves_evidence_to_the_reader() {
        let conn = fixture();
        let uid = add(&conn, "glaze", Some(1), "llm");
        let raw = fact::get_fact_by_uid(&conn, &uid).unwrap().unwrap();
        assert!(raw.evidence.quote.is_none());
        let check = crate::verify::verify_fact(&conn, &uid).unwrap();
        assert_eq!(
            check.evidence.unwrap().evidence.quote.as_deref(),
            Some("Clay test one")
        );
    }

    fn envelope(conn: &Connection) -> Value {
        to_value(router::query(conn, None, "glaze", 10, 4000, false, None).unwrap()).unwrap()
    }

    #[test]
    fn uncomputable_support_leaves_the_hit_visible() {
        let conn = fixture();
        add(&conn, "glaze", None, "manual");
        add(&conn, "glaze samples", None, "manual");
        assert!(envelope(&conn).get("evidence_off").is_none());
        conn.execute_batch("DROP TABLE fact_observation").unwrap();
        for _ in 0..2 {
            let result = envelope(&conn);
            assert_eq!(result["evidence_off"], true);
            let rows = result["items"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            assert!(rows.iter().all(|r| r["evidence_tier"] == "unverified"));
        }
    }

    #[test]
    fn unavailable_quotes_preserve_measured_tiers() {
        let conn = fixture();
        add(&conn, "glaze", Some(1), "llm");
        add(&conn, "glaze", Some(2), "llm");
        conn.execute_batch("DROP TABLE fact_candidate").unwrap();
        for _ in 0..2 {
            let result = envelope(&conn);
            assert_eq!(result["evidence_off"], true);
            let rows = result["items"].as_array().unwrap();
            assert_eq!(rows[0]["evidence_tier"], "repeated");
            assert!(rows[0].get("quote").is_none());
        }
    }
}
