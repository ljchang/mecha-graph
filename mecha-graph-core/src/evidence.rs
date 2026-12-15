//! Count the evidence on file without recomputing trust, resolving names or
//! comparing statements. Only predicate and episode source labels leave the store.

use crate::{
    ladder::{HUMAN_VERDICT_SQL, KEY_SQL},
    precheck::DURABLE_CLASSES,
    Result,
};
use rusqlite::{Connection, Row};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Serialize)]
pub struct Evidence {
    pub routes: BTreeMap<&'static str, Tiers>,
    /// Subtotals of the undetermined route, keyed by the reason.
    pub undetermined: BTreeMap<&'static str, Tiers>,
    pub all: Corroboration,
    pub llm: Corroboration,
    pub shadow_age: Vec<ShadowAge>,
    pub pending: Vec<PendingAge>,
    pub human: Calibration,
    pub notes: &'static [&'static str],
}

#[derive(Debug, Default, Serialize)]
pub struct Tiers {
    pub total: usize,
    pub reviewed: usize,
    pub shadow: usize,
}

impl Tiers {
    fn add(&mut self, shadow: bool) {
        self.total += 1;
        if shadow {
            self.shadow += 1;
        } else {
            self.reviewed += 1;
        }
    }
}

// An auto decision has no record of which branch fired. Give counts for
// the observable signals, keeping overlapping explanations out of the
// definitive routes. In particular, today's class_ledger is not history.
enum Route {
    Known(&'static str),
    Undetermined(&'static str),
}

fn route(row: &Row<'_>, extractor: &str, predicate: &str, shadow: bool) -> rusqlite::Result<Route> {
    use Route::{Known, Undetermined};
    if shadow {
        return Ok(Known("shadow_minted"));
    }
    let decision = match row.get::<_, i64>("matches")? {
        0 => match extractor {
            "attendee" => Known("calendar_attendee"),
            "cv" => Known("cv"),
            "reflect" => Known("reflect"),
            "npmi" => Known("npmi"),
            "manual" => Known("manual"),
            _ if row.get::<_, bool>("verified")? => Known("human_accepted"),
            _ => Undetermined(
                "No matching candidate, user verification or recognized direct extractor.",
            ),
        },
        1 if row.get::<_, bool>("minted")? => Known("shadow_minted"),
        1 => match row.get::<_, Option<String>>("reviewer")?.as_deref() {
            Some("user") => Known("human_accepted"),
            Some(label) if label.starts_with("cascade:") => Known("cascade"),
            Some("auto") => auto_route(row, extractor, predicate)?,
            _ => Undetermined("The linked acceptance has no recognized reviewer."),
        },
        _ => Undetermined("Several candidates match the founding episode and extractor."),
    };
    Ok(decision)
}

// Both precheck and kg_upsert call accept_candidate_opts with the same
// reviewer. Promotions set promoted_at and demotions never clear it. A
// class with no promotion cannot have used the ladder. A promotion alone
// cannot tell us which branch a specific acceptance took.
fn auto_route(row: &Row<'_>, extractor: &str, predicate: &str) -> rusqlite::Result<Route> {
    use Route::{Known, Undetermined};
    let ladder: bool = row.get("ever_promoted")?;
    let durable = DURABLE_CLASSES.contains(&(extractor, predicate)) && row.get("supported")?;
    let upsert: bool = row.get("high_confidence_no_episode")?;
    Ok(match (ladder, durable, upsert) {
        (_, true, true) => Undetermined("Both supported verification and kg_upsert criteria match."),
        (true, true, _) => Undetermined("Supported durable class also has ladder history. Both write auto."),
        (true, _, true) => Undetermined("High-confidence proposal without an episode. Both kg_upsert and the ladder write auto."),
        (false, true, _) => Known("durable_supported"),
        (false, _, true) if extractor.starts_with("agent:") => Known("agent_kg_upsert"),
        (false, _, true) => Undetermined("Possible kg_upsert without an agent source label."),
        (_, false, false) => Known("precheck_auto"),
    })
}

#[derive(Debug, Default, Serialize)]
pub struct Distribution {
    pub zero: usize,
    pub one: usize,
    pub two: usize,
    pub three: usize,
    #[serde(rename = "4+")]
    pub four_plus: usize,
}

impl Distribution {
    fn add(&mut self, n: usize) {
        let bucket = match n {
            0 => &mut self.zero,
            1 => &mut self.one,
            2 => &mut self.two,
            3 => &mut self.three,
            _ => &mut self.four_plus,
        };
        *bucket += 1;
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Headlines {
    pub total: usize,
    pub independent_kinds: usize,
    pub repeated: usize,
    pub single_sighting: usize,
    pub other: usize,
}

#[derive(Debug, Default, Serialize)]
pub struct Corroboration {
    pub episodes: Distribution,
    pub kinds: Distribution,
    pub days: Distribution,
    pub total: Headlines,
    pub reviewed: Headlines,
    pub shadow: Headlines,
    pub top_predicates: Vec<(String, Headlines)>,
}

#[derive(Default)]
struct Cohort {
    counts: Corroboration,
    predicates: BTreeMap<String, Headlines>,
}

impl Cohort {
    fn add(&mut self, predicate: &str, shadow: bool, episodes: usize, kinds: usize, days: usize) {
        let c = &mut self.counts;
        c.episodes.add(episodes);
        c.kinds.add(kinds);
        c.days.add(days);
        let tier = if shadow {
            &mut c.shadow
        } else {
            &mut c.reviewed
        };
        let pred = self.predicates.entry(predicate.to_owned()).or_default();
        for counts in [&mut c.total, tier, pred] {
            counts.total += 1;
            if kinds >= 2 {
                counts.independent_kinds += 1;
            } else if kinds == 1 && episodes >= 2 && days >= 2 {
                counts.repeated += 1;
            } else if episodes == 1 {
                counts.single_sighting += 1;
            } else {
                counts.other += 1;
            }
        }
    }

    fn finish(mut self) -> Corroboration {
        let mut top: Vec<_> = self.predicates.into_iter().collect();
        // Stable sort leaves ties in predicate order.
        top.sort_by_key(|(_, counts)| std::cmp::Reverse(counts.total));
        top.truncate(15);
        self.counts.top_predicates = top;
        self.counts
    }
}

const DAYS: [i64; 4] = [30, 90, 180, 365];

#[derive(Debug, Default, Serialize)]
pub struct ShadowAge {
    /// None is the whole population. The other rows are cumulative.
    pub older_than_days: Option<i64>,
    pub retrieved: usize,
    pub never_retrieved: usize,
}

#[derive(Debug, Default, Serialize)]
pub struct PendingAge {
    /// Disjoint buckets. None is the open-ended last bucket.
    pub through_days: Option<i64>,
    pub similar_flagged: usize,
    pub contradiction: usize,
    pub none: usize,
}

fn pending(conn: &Connection, now: &str) -> Result<Vec<PendingAge>> {
    let mut buckets: Vec<_> = DAYS
        .map(Some)
        .into_iter()
        .chain([None])
        .map(|through_days| PendingAge {
            through_days,
            ..Default::default()
        })
        .collect();
    // Both flags can be present. Use precheck's precedence so every row
    // contributes once, and never select either flag's text.
    let mut stmt = conn.prepare(
        "SELECT julianday(?1) - julianday(created_at),
                json_extract(payload, '$.precheck_contradicts') IS NOT NULL,
                json_extract(payload, '$.precheck_similar_to') IS NOT NULL
         FROM fact_candidate WHERE status = 'proposed'",
    )?;
    let mut rows = stmt.query([now])?;
    while let Some(row) = rows.next()? {
        let age: f64 = row.get(0)?;
        let bucket = &mut buckets[DAYS.partition_point(|&days| age > days as f64)];
        if row.get(1)? {
            bucket.contradiction += 1;
        } else if row.get(2)? {
            bucket.similar_flagged += 1;
        } else {
            bucket.none += 1;
        }
    }
    Ok(buckets)
}

#[derive(Debug, Serialize)]
pub struct Verdicts {
    pub label: String,
    pub accepted: usize,
    pub rejected: usize,
    pub accept_pct: f64,
}

#[derive(Debug, Serialize)]
pub struct Calibration {
    pub top_predicates: Vec<Verdicts>,
    pub by_source_kind: Vec<Verdicts>,
}

fn calibration(conn: &Connection) -> Result<Calibration> {
    let grouped = |label: &str, limit: i64| -> Result<Vec<Verdicts>> {
        let mut stmt = conn.prepare(&format!(
            "SELECT {label}, SUM(status='accepted'), SUM(status='rejected')
             FROM fact_candidate c LEFT JOIN episode e ON e.id = c.episode_id
             WHERE status IN ('accepted', 'rejected') AND {HUMAN_VERDICT_SQL}
             GROUP BY 1 ORDER BY COUNT(*) DESC, 1 LIMIT ?1"
        ))?;
        let counts = stmt
            .query_map([limit], |row| {
                let accepted = row.get(1)?;
                let rejected = row.get(2)?;
                Ok(Verdicts {
                    label: row.get(0)?,
                    accepted,
                    rejected,
                    accept_pct: 100.0 * accepted as f64 / (accepted + rejected) as f64,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(counts)
    };
    Ok(Calibration {
        top_predicates: grouped(KEY_SQL, 20)?,
        by_source_kind: grouped("COALESCE(e.source, '(unknown)')", -1)?,
    })
}

/// One row per live fact. A candidate can merely corroborate an existing
/// belief, so match the founding extractor and episode as well as the uid.
/// Aggregate observations separately to keep multiple candidates from
/// multiplying sightings. UNION also covers older facts with only a citation.
///
/// Support is counted the way `fact::recompute_confidence` counts it: an
/// episode the agent or a probe wrote is the graph's own words coming back,
/// and an aggregate method is one derivation, so neither is a sighting.
fn live_sql() -> String {
    format!(
        "
WITH sightings AS (
    SELECT id AS fact_id, episode_id FROM fact_current
    WHERE episode_id IS NOT NULL AND {founding}
    UNION
    SELECT o.fact_id, o.episode_id FROM fact_observation o JOIN fact_current f ON f.id=o.fact_id
    WHERE o.kind IN ('asserted','corroborated') AND o.episode_id IS NOT NULL AND {observed}
), support AS (
    SELECT s.fact_id, COUNT(*) AS episodes, COUNT(DISTINCT e.source) AS kinds,
           COUNT(DISTINCT date(e.occurred_at)) AS days
    FROM sightings s JOIN episode e ON e.id=s.episode_id
    WHERE e.source NOT LIKE 'probe%' AND e.source NOT LIKE 'agent:%'
    GROUP BY s.fact_id
){LIVE_ROWS}",
        founding = crate::fact::not_aggregate_expr("COALESCE(extractor,'')"),
        observed = crate::fact::not_aggregate_expr("o.method"),
    )
}

const LIVE_ROWS: &str = "
SELECT f.predicate, COALESCE(f.extractor,''), f.tier <> 'reviewed',
       COALESCE(s.episodes,0), COALESCE(s.kinds,0), COALESCE(s.days,0),
       julianday(?1) - julianday(f.ingested_at), t.ref_id IS NOT NULL,
       COUNT(c.id) AS matches, c.status='shadow' AS minted, c.reviewed_by AS reviewer,
       c.episode_id IS NULL AND COALESCE(c.confidence,0) >= 0.9 AS high_confidence_no_episode,
       EXISTS (SELECT 1 FROM class_ledger l
               WHERE l.proposer=c.proposed_by AND l.predicate=json_extract(c.payload,'$.predicate')
                 AND (l.promoted_at IS NOT NULL OR l.rung <> 'staged')) AS ever_promoted,
       EXISTS (SELECT 1 FROM agent_verdict v WHERE v.candidate_id=c.id
               AND v.mechanism='verification' AND v.verdict='supported') AS supported,
       EXISTS (SELECT 1 FROM fact_observation o WHERE o.fact_id=f.id
               AND o.kind='verified' AND o.method='user' AND o.episode_id IS f.episode_id) AS verified
FROM fact_current f
LEFT JOIN support s ON s.fact_id=f.id
LEFT JOIN retrieval_touch t ON t.kind='fact' AND t.ref_id=f.uid
LEFT JOIN fact_candidate c ON c.fact_uid=f.uid AND c.status IN ('accepted','shadow')
    AND c.episode_id IS f.episode_id AND COALESCE(c.proposed_by,'candidate')=f.extractor
GROUP BY f.id";

/// Pin one read snapshot and one clock across all three populations.
pub fn report(conn: &Connection) -> Result<Evidence> {
    let tx = conn.unchecked_transaction()?;
    let now: String = tx.query_row("SELECT datetime('now')", [], |r| r.get(0))?;
    report_at(&tx, &now)
}

fn report_at(conn: &Connection, now: &str) -> Result<Evidence> {
    let mut routes = BTreeMap::<_, Tiers>::new();
    let mut undetermined = BTreeMap::<_, Tiers>::new();
    let mut all = Cohort::default();
    let mut llm = Cohort::default();
    let mut shadow_age: Vec<_> = [None]
        .into_iter()
        .chain(DAYS.map(Some))
        .map(|older_than_days| ShadowAge {
            older_than_days,
            ..Default::default()
        })
        .collect();
    let mut stmt = conn.prepare(&live_sql())?;
    let mut rows = stmt.query([now])?;
    while let Some(row) = rows.next()? {
        let predicate: String = row.get(0)?;
        let extractor: String = row.get(1)?;
        let shadow: bool = row.get(2)?;
        let (episodes, kinds, days) = (row.get(3)?, row.get(4)?, row.get(5)?);
        let name = match route(row, &extractor, &predicate, shadow)? {
            Route::Known(name) => name,
            Route::Undetermined(why) => {
                undetermined.entry(why).or_default().add(shadow);
                "undetermined"
            }
        };
        routes.entry(name).or_default().add(shadow);
        all.add(&predicate, shadow, episodes, kinds, days);
        if extractor == "llm" {
            llm.add(&predicate, shadow, episodes, kinds, days);
        }
        if shadow {
            let age: f64 = row.get(6)?;
            let retrieved: bool = row.get(7)?;
            for bucket in &mut shadow_age {
                if bucket
                    .older_than_days
                    .is_some_and(|days| age <= days as f64)
                {
                    break;
                }
                if retrieved {
                    bucket.retrieved += 1;
                } else {
                    bucket.never_retrieved += 1;
                }
            }
        }
    }
    Ok(Evidence {
        routes, undetermined, all: all.finish(), llm: llm.finish(), shadow_age,
        pending: pending(conn, now)?,
        human: calibration(conn)?,
        notes: &[
            "Trusted vs sampled is undetermined. Auto decisions do not record the rung.",
            "Durable and agent routes require no recorded ladder promotion for the class.",
            "Human acceptance includes confirmed shadows. Confirmation replaces the original status.",
            "Historical verdicts follow review --proposers, including legacy accepts without a reviewer.",
            "Days use UTC episode dates. Other covers missing episodes and same-kind sightings without two dates.",
            "Pending contradictions take precedence over similarity. Retrieval is read for facts only; a pending candidate has none.",
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db, fact, graph};
    use rusqlite::params;

    fn fixture() -> Connection {
        let conn = db::open_memory().unwrap();
        graph::upsert_node(&conn, &graph::Node::new("widget", "topic", "Widgetxyz")).unwrap();
        conn
    }

    fn episode(conn: &Connection, source: &str, at: &str) -> i64 {
        conn.execute(
            "INSERT INTO episode (uid, source, source_id, body, occurred_at, content_hash)
             VALUES (?1 || ?2, ?1, ?2, 'hidden-body', ?2, 'hash')",
            params![source, at],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn propose(conn: &Connection, proposer: &str, value: &str, ep: Option<i64>) -> i64 {
        let proposal = fact::ProposedFact {
            subject: "Widgetxyz".into(),
            predicate: "uses".into(),
            object_value: Some(value.into()),
            statement: format!("hidden-statement {value}"),
            confidence: Some(0.9),
            ..Default::default()
        };
        fact::propose_fact(conn, &proposal, proposer, ep).unwrap()
    }

    fn sighting(conn: &Connection, extractor: &str, value: &str, ep: Option<i64>) -> String {
        fact::assert_fact(
            conn,
            "widget",
            "uses",
            None,
            Some(value),
            "hidden-statement",
            ep,
            None,
            0.8,
            extractor,
        )
        .unwrap()
    }

    #[test]
    fn routes_follow_founders_and_keep_ambiguous_auto_signals_separate() {
        let conn = fixture();
        let ep = episode(&conn, "reflect.note", "2026-01-01");
        for extractor in ["manual", "attendee", "cv", "npmi", "reflect", "unknown"] {
            sighting(&conn, extractor, extractor, None);
        }
        let stage = |value| propose(&conn, "llm", value, Some(ep));
        // A later candidate agreeing with the manual fact is not its founder.
        fact::accept_candidate(&conn, stage("manual")).unwrap();
        let seed = stage("human");
        fact::accept_candidate(&conn, seed).unwrap();
        fact::accept_candidate_cascade(&conn, stage("cascade"), seed).unwrap();
        fact::accept_candidate_opts(&conn, stage("ladder"), false, false).unwrap();
        let vetted = stage("vetted");
        fact::record_verdict(
            &conn,
            vetted,
            "verification",
            "supported",
            "hidden-basis",
            None,
        )
        .unwrap();
        fact::accept_candidate_opts(&conn, vetted, false, false).unwrap();
        let agent = propose(&conn, "agent:fixture", "agent", None);
        fact::accept_candidate_opts(&conn, agent, false, false).unwrap();
        fact::mint_shadow_candidate(&conn, stage("shadow")).unwrap();
        fact::mint_shadow_candidate(&conn, stage("upgraded")).unwrap();
        sighting(&conn, "manual", "upgraded", None);

        let r = report(&conn).unwrap();
        for route in [
            "manual",
            "calendar_attendee",
            "cv",
            "npmi",
            "reflect",
            "human_accepted",
            "cascade",
            "precheck_auto",
            "agent_kg_upsert",
            "durable_supported",
        ] {
            assert_eq!(r.routes[route].reviewed, 1, "{route}");
        }
        assert_eq!(r.routes["shadow_minted"].shadow, 1);
        assert_eq!(r.routes["shadow_minted"].reviewed, 1);
        assert_eq!(r.routes["undetermined"].total, 1);
        assert_eq!(r.all.total.total, 13);
        // These include a demoted class. Neither today's rung nor a
        // supported opinion proves which branch decided the candidate.
        conn.execute_batch(
            "INSERT OR REPLACE INTO class_ledger(proposer, predicate, rung, promoted_at)
             VALUES ('llm','uses','staged',datetime('now')),
                    ('agent:fixture','uses','sampled',datetime('now'))",
        )
        .unwrap();
        let r = report(&conn).unwrap();
        assert_eq!(r.routes["undetermined"].total, 3);
        assert_eq!(r.undetermined.len(), 3);
        assert!(r.undetermined.keys().any(|why| why.contains("kg_upsert")));
        assert!(r.undetermined.keys().any(|why| why.contains("Supported")));
        assert_eq!(r.all.total.total, 13);
        let json = serde_json::to_string(&r).unwrap();
        for private in ["Widgetxyz", "hidden-", "agent:fixture"] {
            assert!(!json.contains(private));
        }
    }

    #[test]
    fn distinct_support_is_per_live_fact_and_same_day_is_not_repeated() {
        let conn = fixture();
        let a = episode(&conn, "bee.conversation", "2026-01-01 10:00:00");
        let b = episode(&conn, "bee.conversation", "2026-01-01 15:00:00");
        let c = episode(&conn, "bee.conversation", "2026-01-02");
        let d = episode(&conn, "slack.thread", "2026-01-01");
        let e = episode(&conn, "reflect.note", "2026-01-03");
        let single = sighting(&conn, "llm", "once", Some(a));
        sighting(&conn, "llm", "once", Some(a));
        let id = fact::get_fact_by_uid(&conn, &single).unwrap().unwrap().id;
        fact::record_observation(&conn, id, Some(d), "disputed", "user", None).unwrap();
        for (value, episodes) in [
            ("same-day", vec![a, b]),
            ("repeat", vec![a, b, c]),
            ("independent", vec![a, d]),
            ("many", vec![a, b, c, d, e]),
        ] {
            for ep in episodes {
                fact::mint_shadow_candidate(&conn, propose(&conn, "llm", value, Some(ep))).unwrap();
            }
        }
        sighting(&conn, "manual", "no-episode", None);
        for (value, close) in [
            ("expired", "valid_to='2026-02-01'"),
            ("closed", "invalidated_at='2026-02-01'"),
            ("denied", "polarity='negative'"),
        ] {
            let uid = sighting(&conn, "llm", value, Some(a));
            conn.execute(&format!("UPDATE fact SET {close} WHERE uid=?1"), [uid])
                .unwrap();
        }
        let r = report(&conn).unwrap();
        assert_eq!(r.all.total.total, 6);
        assert_eq!(r.all.episodes.zero, 1);
        let llm = r.llm;
        assert_eq!(llm.total.total, 5);
        assert_eq!(llm.reviewed.single_sighting, 1);
        assert_eq!(llm.shadow.independent_kinds, 2);
        assert_eq!(llm.shadow.repeated, 1);
        assert_eq!(llm.shadow.other, 1);
        assert_eq!(llm.episodes.two, 2);
        assert_eq!(llm.episodes.three, 1);
        assert_eq!(llm.episodes.four_plus, 1);
        assert_eq!(llm.kinds.one, 3);
        assert_eq!(llm.days.one, 3);
        assert_eq!(llm.top_predicates[0].1.independent_kinds, 2);
    }

    #[test]
    fn the_graphs_own_words_and_derivations_are_not_sightings() {
        let conn = fixture();
        let heard = episode(&conn, "bee.conversation", "2026-01-01");
        let echoed = episode(&conn, "agent:fixture", "2026-01-05");
        let probed = episode(&conn, "probe.web", "2026-01-06");
        let derived = episode(&conn, "slack.thread", "2026-01-07");
        let uid = sighting(&conn, "llm", "echo", Some(heard));
        let id = fact::get_fact_by_uid(&conn, &uid).unwrap().unwrap().id;
        for (ep, method) in [(echoed, "llm"), (probed, "llm"), (derived, "npmi")] {
            fact::record_observation(&conn, id, Some(ep), "corroborated", method, None).unwrap();
        }
        let r = report(&conn).unwrap();
        assert_eq!(r.llm.total.single_sighting, 1);
        assert_eq!(r.llm.total.independent_kinds, 0);
        assert_eq!(r.llm.kinds.one, 1);
    }

    #[test]
    fn shadow_thresholds_are_strict_and_pending_flags_do_not_double_count() {
        let conn = fixture();
        let now = "2026-12-01 00:00:00";
        for age in [30, 90, 180, 365, 366] {
            let candidate = || propose(&conn, "llm", &age.to_string(), None);
            let uid = fact::mint_shadow_candidate(&conn, candidate()).unwrap();
            conn.execute(
                "UPDATE fact SET ingested_at=datetime(?1, ?2) WHERE uid=?3",
                params![now, format!("-{age} days"), uid],
            )
            .unwrap();
            if age == 90 || age == 366 {
                conn.execute(
                    "INSERT INTO retrieval_touch (kind,ref_id,touches,first_at,last_at)
                              VALUES ('fact',?1,7,?2,?2)",
                    params![uid, now],
                )
                .unwrap();
            }
            let payload = match age {
                30 => r#"{"precheck_similar_to":"hidden"}"#,
                180 => r#"{"precheck_contradicts":"hidden","precheck_similar_to":"hidden"}"#,
                _ => "{}",
            };
            conn.execute(
                "UPDATE fact_candidate SET created_at=datetime(?1,?2), payload=?3 WHERE id=?4",
                params![now, format!("-{age} days"), payload, candidate()],
            )
            .unwrap();
        }
        let r = report_at(&conn, now).unwrap();
        let usage: Vec<_> = r
            .shadow_age
            .iter()
            .map(|a| (a.retrieved, a.never_retrieved))
            .collect();
        assert_eq!(usage, [(2, 3), (2, 2), (1, 2), (1, 1), (1, 0)]);
        let flags: Vec<_> = r
            .pending
            .iter()
            .map(|p| (p.similar_flagged, p.contradiction, p.none))
            .collect();
        assert_eq!(
            flags,
            [(1, 0, 0), (0, 0, 1), (0, 1, 0), (0, 0, 1), (0, 0, 1)]
        );
    }

    #[test]
    fn calibration_matches_review_including_legacy_precheck_rejects() {
        let conn = fixture();
        let ep = episode(&conn, "calendar.event", "2026-02-03");
        for (status, reviewer, reason, source) in [
            ("accepted", Some("user"), "", Some(ep)),
            ("rejected", Some("user"), "", Some(ep)),
            ("accepted", None, "", None),
            ("rejected", None, "precheck: duplicate", Some(ep)),
            ("rejected", Some("auto"), "", Some(ep)),
            ("accepted", Some("auto"), "", Some(ep)),
            ("accepted", Some("cascade:1"), "", None),
        ] {
            let id = propose(&conn, "llm", "hidden", source);
            conn.execute(
                "UPDATE fact_candidate SET status=?1, reviewed_by=?2, reject_reason=?3 WHERE id=?4",
                params![status, reviewer, reason, id],
            )
            .unwrap();
        }
        let human = report(&conn).unwrap().human;
        let pred = &human.top_predicates[0];
        assert_eq!(pred.label, "uses");
        assert_eq!((pred.accepted, pred.rejected), (2, 1));
        let by_source = &human.by_source_kind;
        assert_eq!(by_source.len(), 2);
        assert_eq!(by_source[0].label, "calendar.event");
        assert_eq!(by_source[0].accept_pct, 50.0);
        assert_eq!(by_source[1].label, "(unknown)");
    }

    #[test]
    fn predicate_limits_rank_by_volume_with_stable_ties() {
        let conn = fixture();
        // The last predicate by name has the most facts and verdicts.
        for (i, key) in (0..22).chain([21]).enumerate() {
            let proposal = fact::ProposedFact {
                subject: "Widgetxyz".into(),
                predicate: format!("relation_{key:02}"),
                object_value: Some(format!("value-{i}")),
                statement: "hidden-statement".into(),
                ..Default::default()
            };
            let id = fact::propose_fact(&conn, &proposal, "llm", None).unwrap();
            fact::accept_candidate(&conn, id).unwrap();
        }
        let r = report(&conn).unwrap();
        assert_eq!(r.llm.top_predicates.len(), 15);
        assert_eq!(r.llm.top_predicates[0].0, "relation_21");
        assert_eq!(r.llm.top_predicates[1].0, "relation_00");
        assert_eq!(r.human.top_predicates.len(), 20);
        assert_eq!(r.human.top_predicates[0].accepted, 2);
        assert_eq!(r.human.top_predicates[1].label, "relation_00");
    }

    #[test]
    fn read_only_open_neither_creates_nor_migrates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.db");
        assert!(db::open_read_only(&path).is_err());
        assert!(!path.exists());
        drop(db::open(&path).unwrap());
        let conn = db::open_read_only(&path).unwrap();
        assert!(conn.is_readonly(rusqlite::DatabaseName::Main).unwrap());
        assert_eq!(report(&conn).unwrap().all.total.total, 0);
        assert_eq!(conn.total_changes(), 0);
    }
}
