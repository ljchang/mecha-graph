//! Expiry ends valid time when support has gone quiet. It neither supplies
//! a verdict nor changes acceptance, confidence or the evidence trail.
//!
//! Only shadow facts can lapse. We preserve acceptance history, and for
//! older reviewed facts the graph cannot distinguish the owner's manual
//! acceptance from a machine's. Time alone must never close them. Serving
//! already discounts weaker evidence by tier.

use crate::{
    evidence::{self, Route, TierCounts, Tiers},
    fact, gtd, ids, ledger, precheck,
    trust::{self, Tier},
    Error, Result,
};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde_json::json;
use std::collections::BTreeMap;

/// Provisional window for Unverified facts in elapsed UTC days.
pub const UNVERIFIED_DAYS: i64 = 90;
/// Provisional window for Repeated facts.
pub const REPEATED_DAYS: i64 = 365;
pub const DEFAULT_LIMIT: usize = 500;
const SECONDS_PER_DAY: i64 = 86_400;
pub const AGE_BANDS: [&str; 3] = ["90-180", "180-365", "365+"];

/// Count each fact once, under the first applicable protection in field order.
#[derive(Default, Serialize)]
pub struct Protected {
    pub denial: usize,
    pub aggregate: usize,
    pub correction: usize,
    pub task_association: usize,
    pub dispute: usize,
    pub confirmed: usize,
    pub accepted: usize,
}

impl Protected {
    /// Denials are counted separately before scanning positive facts.
    fn window_days(
        &mut self,
        extractor: &str,
        predicate: &str,
        disputed: bool,
        tier: Tier,
        shadow: bool,
    ) -> Option<i64> {
        if fact::is_aggregate_method(extractor) {
            self.aggregate += 1;
        } else if extractor == "correction" {
            self.correction += 1;
        } else if gtd::TASK_ENTITY_PREDICATES.contains(&predicate) {
            self.task_association += 1;
        } else if disputed {
            self.dispute += 1;
        } else {
            match tier {
                Tier::Confirmed => self.confirmed += 1,
                _ if !shadow => self.accepted += 1,
                Tier::Unverified => return Some(UNVERIFIED_DAYS),
                Tier::Repeated => return Some(REPEATED_DAYS),
            }
        }
        None
    }
}

#[derive(Default, Serialize)]
pub struct Report {
    pub scanned: usize,
    pub eligible: usize,
    pub limit: usize,
    pub closed: usize,
    pub remaining: usize,
    /// What an apply at this limit would close. On an applied run it
    /// equals `closed`.
    pub within_limit: usize,
    pub kept_by_retrieval: usize,
    pub protected: Protected,
    pub by_tier: TierCounts,
    pub by_acceptance: Tiers,
    pub by_age_days: BTreeMap<&'static str, usize>,
    pub by_route: BTreeMap<&'static str, usize>,
    pub by_predicate: BTreeMap<String, usize>,
}

// flag_shown is a history of displays, with no resolution bit. Reconstruct
// the open pairs from live rows as flags.rs does. Precheck stores only the
// other statement, so protect every exact match while the proposal is open.
// A disputed observation has no separate resolution on a still-live row.
fn scan_sql() -> String {
    evidence::live_routes_sql(&format!(
        "f.uid, unixepoch(?1) - unixepoch(f.ingested_at) AS ingested_age,
         unixepoch(?1) - unixepoch(COALESCE(t.last_at,f.ingested_at)) AS retrieval_age,
         -- MAX ignores malformed dates. A missing sighting falls back to
         -- ingestion, but an unreadable timestamp must fail the scan.
         unixepoch(?1) - (SELECT CASE
            WHEN COUNT(*)=0 THEN unixepoch(f.ingested_at)
            WHEN COUNT(*)=COUNT(unixepoch(o.observed_at)) THEN MAX(unixepoch(o.observed_at))
          END
          FROM fact_observation o JOIN episode e ON e.id=o.episode_id
          WHERE o.fact_id=f.id AND {observation} AND {sighting}) AS sighting_age,
         (EXISTS (SELECT 1 FROM fact_observation o WHERE o.fact_id=f.id AND o.kind='disputed')
          OR f.statement IN (
             SELECT json_extract(payload,'$.precheck_contradicts') FROM fact_candidate
             WHERE status='proposed' AND json_extract(payload,'$.precheck_contradicts') IS NOT NULL)
          OR (f.subject_id,f.predicate) IN (
             SELECT subject_id,predicate FROM fact WHERE polarity='negative'
               AND valid_to IS NULL AND invalidated_at IS NULL)
          OR (f.object_id IS NOT NULL AND (f.subject_id,f.predicate) IN (
             SELECT subject_id,predicate FROM fact_current
             WHERE object_id IS NOT NULL AND predicate IN (SELECT value FROM json_each(?2))
             GROUP BY subject_id,predicate HAVING COUNT(DISTINCT object_id)>1))) AS disputed",
        observation = trust::SIGHTING_OBSERVATION,
        sighting = trust::sighting_sql("o.method"),
    ))
}

struct Due {
    age: i64,
    id: i64,
    uid: String,
    tier: Tier,
}

/// The clock uses system time throughout. Retrieval is a conservative
/// stand-in for useful use until we can measure that directly. A logged
/// retrieval buys time but never raises a fact's evidence tier.
fn plan(conn: &Connection, now: &str, limit: usize) -> Result<(Report, Vec<Due>)> {
    let mut measures = trust::measure_facts(conn, None)
        .map_err(|err| Error::Other(format!("evidence_off: cannot measure facts ({err})")))?;
    let mut report = Report {
        limit,
        by_age_days: BTreeMap::from(AGE_BANDS.map(|band| (band, 0))),
        ..Default::default()
    };
    // fact_current, and therefore the shared measurement, omits denials.
    report.protected.denial = conn.query_row(
        "SELECT COUNT(*) FROM fact WHERE polarity='negative'
         AND valid_to IS NULL AND invalidated_at IS NULL",
        [],
        |r| r.get(0),
    )?;
    report.scanned = report.protected.denial;
    let mut due = Vec::new();
    let mut stmt = conn.prepare(&scan_sql())?;
    let predicates = serde_json::to_string(precheck::SINGLE_VALUED)?;
    let mut rows = stmt.query([now, &predicates])?;
    while let Some(row) = rows.next()? {
        report.scanned += 1;
        let predicate: String = row.get(0)?;
        let extractor: String = row.get(1)?;
        // live_routes_sql uses the same test as Fact::is_shadow, including unknowns.
        let shadow: bool = row.get(2)?;
        let id = row.get("id")?;
        let tier = measures
            .remove(&id)
            .ok_or_else(|| Error::Other("evidence_off: missing fact measurement".into()))?
            .support
            .tier;

        let Some(days) = report.protected.window_days(
            &extractor,
            &predicate,
            row.get("disputed")?,
            tier,
            shadow,
        ) else {
            continue;
        };

        // The youngest age corresponds to the latest clock start.
        let elapsed = |column: &str| -> Result<i64> {
            row.get::<_, Option<i64>>(column)?
                .ok_or_else(|| Error::Other(format!("unreadable expiry clock ({column})")))
        };
        let support_age = elapsed("ingested_age")?.min(elapsed("sighting_age")?);
        let age = support_age.min(elapsed("retrieval_age")?);
        let window = days * SECONDS_PER_DAY;
        if support_age < window {
            continue;
        }
        if age < window {
            report.kept_by_retrieval += 1;
            continue;
        }
        let route = match evidence::route(row, &extractor, &predicate, shadow)? {
            Route::Known(name) => name,
            Route::Undetermined(_) => "undetermined",
        };
        let band = match age / SECONDS_PER_DAY {
            ..180 => AGE_BANDS[0],
            180..365 => AGE_BANDS[1],
            _ => AGE_BANDS[2],
        };
        *report.by_age_days.entry(band).or_default() += 1;
        *report.by_route.entry(route).or_default() += 1;
        *report.by_predicate.entry(predicate).or_default() += 1;
        report.by_acceptance.add(shadow);
        report.by_tier.add(tier);
        due.push(Due {
            age,
            id,
            uid: row.get("uid")?,
            tier,
        });
    }

    let mut predicates: Vec<_> = report.by_predicate.into_iter().collect();
    predicates.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    report.by_predicate = predicates.into_iter().take(15).collect();
    report.eligible = due.len();
    due.sort_unstable_by_key(|d| (std::cmp::Reverse(d.age), d.id));
    due.truncate(limit);
    Ok((report, due))
}

/// Read and, on apply, close in one snapshot. A concurrent change that
/// prevents upgrading the read transaction aborts the whole run.
pub fn sweep(conn: &Connection, apply: bool, limit: usize) -> Result<(Report, Option<String>)> {
    let tx = conn.unchecked_transaction()?;
    let now = ids::now();
    let (mut report, due) = plan(&tx, &now, limit)?;
    report.remaining = report.eligible;
    report.within_limit = due.len();
    if !apply {
        return Ok((report, None));
    }
    let run = ids::new_uid();
    for d in due {
        fact::close_valid_time(&tx, &d.uid, Some(&now))?;
        let payload = json!({"run_id":run,"tier":d.tier,"valid_to":now});
        ledger::log_event(
            &tx,
            "belief_expired",
            Some(&d.uid),
            Some(&payload.to_string()),
        )?;
        report.closed += 1;
    }
    report.remaining -= report.closed;
    ledger::log_event(
        &tx,
        "expiry_run",
        Some(&run),
        Some(&serde_json::to_string(&report)?),
    )?;
    tx.commit()?;
    Ok((report, Some(run)))
}

// An undo and a later expiry can share a timestamp. Use ledger order
// for ownership and also require the original close to still be in force.
pub(crate) const ACTIVE: &str = "
    SELECT f.uid, json_extract(e.payload,'$.tier') AS tier,
           json_extract(e.payload,'$.run_id') AS run_id
    FROM (SELECT MAX(id) AS id FROM event_log
          WHERE kind IN ('belief_expired','expiry_undone') GROUP BY ref) latest
    JOIN event_log e ON e.id=latest.id JOIN fact f ON f.uid=e.ref
    WHERE e.kind='belief_expired' AND f.invalidated_at IS NULL
      AND f.valid_to=json_extract(e.payload,'$.valid_to')";

#[derive(Debug, Serialize)]
pub struct ExpiredCounts {
    pub total: i64,
    pub unverified: i64,
    pub repeated: i64,
}

pub(crate) fn counts(conn: &Connection) -> Result<ExpiredCounts> {
    Ok(conn.query_row(
        &format!(
            "SELECT COUNT(*), COUNT(*) FILTER (WHERE tier='unverified'),
         COUNT(*) FILTER (WHERE tier='repeated') FROM ({ACTIVE})"
        ),
        [],
        |r| {
            Ok(ExpiredCounts {
                total: r.get(0)?,
                unverified: r.get(1)?,
                repeated: r.get(2)?,
            })
        },
    )?)
}

pub(crate) fn is_expired(conn: &Connection, uid: &str) -> Result<bool> {
    Ok(conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM ({ACTIVE}) WHERE uid=?1)"),
        [uid],
        |r| r.get(0),
    )?)
}

#[derive(Default, Serialize)]
pub struct UndoReport {
    pub reopened: usize,
    pub conflicts: usize,
    pub unchanged: usize,
}

pub fn undo(conn: &Connection, run: &str) -> Result<UndoReport> {
    let tx = conn.unchecked_transaction()?;
    let closed: usize = tx
        .query_row(
            "SELECT json_extract(payload,'$.closed') FROM event_log
             WHERE kind='expiry_run' AND ref=?1",
            [run],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| Error::Other("unknown expiry run".into()))?;
    let uids = tx
        .prepare(&format!("SELECT uid FROM ({ACTIVE}) WHERE run_id=?1"))?
        .query_map([run], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut report = UndoReport {
        unchanged: closed.saturating_sub(uids.len()),
        ..Default::default()
    };
    for uid in uids {
        let f = fact::get_fact_by_uid(&tx, &uid)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        // idx_fact_live also forbids two node edges even if they carry
        // different incidental literal values.
        let value = if f.object_id.is_some() {
            None
        } else {
            f.object_value.as_deref()
        };
        if fact::live_claim(
            &tx,
            &f.subject_id,
            &f.predicate,
            f.object_id.as_deref(),
            value,
            &f.polarity,
        )?
        .is_some()
        {
            report.conflicts += 1;
            continue;
        }
        tx.execute("UPDATE fact SET valid_to=NULL WHERE uid=?1", [&uid])?;
        ledger::log_event(
            &tx,
            "expiry_undone",
            Some(&uid),
            Some(&json!({"run_id":run}).to_string()),
        )?;
        report.reopened += 1;
    }
    ledger::log_event(
        &tx,
        "expiry_undo_run",
        Some(run),
        Some(&serde_json::to_string(&report)?),
    )?;
    tx.commit()?;
    Ok(report)
}
