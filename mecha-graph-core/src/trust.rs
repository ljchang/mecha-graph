//! Shared sighting rules and report-only evidence tiers.

use crate::{episode, fact, Result};
use chrono::{DateTime, NaiveDate};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Repeated,
    Confirmed,
    #[serde(other)]
    Unverified,
}

#[derive(Debug, Clone)]
pub struct Sighting {
    pub source: String,
    pub source_id: String,
    /// Episode valid time, never the time the observation was recorded.
    pub occurred_at: String,
    pub method: String,
    pub kind: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Support {
    pub origins: usize,
    pub kinds: usize,
    pub occasions: usize,
    pub structured: bool,
    pub owner: bool,
    pub tier: Tier,
}

const DAILY_FAMILIES: &[&str] = &["bee", "reflect"];
const STRUCTURED_EXTRACTORS: &[&str] = &["attendee", "cv", "manual", "maildomain"];

/// The proposer a caller's own label becomes at a door a model writes
/// through. Whatever the caller calls itself, the claim is an agent's:
/// an unmarked label would count as an independent method.
pub fn agent_label(source: &str) -> String {
    if crate::episode::own_source(source) {
        source.to_string()
    } else {
        format!("agent:{source}")
    }
}

/// Whether a structured importer writes `name` as a fact's extractor.
/// A door that takes its proposer from a caller must not let one through:
/// the name alone confirms a fact.
pub fn is_structured_extractor(name: &str) -> bool {
    structured_extractor(name).is_some()
}

/// Return the recognized label for both the direct route and the tier report.
pub(crate) fn structured_extractor(extractor: &str) -> Option<&'static str> {
    STRUCTURED_EXTRACTORS
        .iter()
        .copied()
        .find(|&name| name == extractor)
}

fn utc_day(at: &str) -> Option<NaiveDate> {
    // The store normally uses naive UTC or date-only strings. An explicit
    // offset can move the episode across midnight.
    DateTime::parse_from_rfc3339(at)
        .map(|dt| dt.naive_utc().date())
        .or_else(|_| NaiveDate::parse_from_str(at.get(..10).unwrap_or(""), "%Y-%m-%d"))
        .ok()
}

/// Mail and Slack quotes and forwards cannot yet be traced to their originals.
pub fn origin_key(s: &Sighting) -> Option<String> {
    origin(s, utc_day(&s.occurred_at))
}

fn origin(s: &Sighting, day: Option<NaiveDate>) -> Option<String> {
    if !matches!(s.kind.as_str(), "asserted" | "corroborated")
        || episode::own_source(&s.source)
        || episode::own_source(&s.method)
        || fact::is_aggregate_method(&s.method)
    {
        return None;
    }
    if let Some((family, _)) = s.source.split_once('.') {
        if let Some(date) = day.filter(|_| DAILY_FAMILIES.contains(&family)) {
            return Some(format!("{family}:{date}"));
        }
        // Different session importers can carry the very same transcript.
        if family == "session" {
            return Some(format!("session:{}", s.source_id));
        }
    }
    Some(format!("{}:{}", s.source, s.source_id))
}

pub fn classify(sightings: &[Sighting], extractor: &str) -> Support {
    measure(sightings, extractor).support
}

/// The older corroboration report also wants raw episode and date counts.
/// Count them in the very same pass, before collapsing origins.
pub(crate) struct Measures {
    pub support: Support,
    /// Tier from the sightings alone, before owner and structured overrides.
    pub corroboration: Tier,
    pub episodes: usize,
    pub days: usize,
}

pub(crate) fn measure(sightings: &[Sighting], extractor: &str) -> Measures {
    let mut episodes = HashSet::new();
    let mut days = HashSet::new();
    let mut origins = HashSet::new();
    let mut kinds = HashSet::new();
    let mut occasions = HashSet::new();
    let mut structured = structured_extractor(extractor).is_some();
    let mut owner = false;
    for s in sightings {
        // corrections::apply records "corrected" on the superseded fact.
        owner |= s.kind == "verified" && s.method == "user";
        let day = utc_day(&s.occurred_at);
        let Some(key) = origin(s, day) else { continue };
        let kind = s.source.split('.').next().unwrap_or_default();
        structured |= kind == "calendar" && s.method == "attendee";
        episodes.insert((&s.source, &s.source_id));
        origins.insert(key);
        kinds.insert(kind);
        if let Some(date) = day {
            days.insert(date);
            occasions.insert((kind, date));
        }
    }
    let corroboration = if kinds.len() >= 2 {
        Tier::Confirmed
    } else if occasions.len() >= 2 && origins.len() >= 2 {
        Tier::Repeated
    } else {
        Tier::Unverified
    };
    Measures {
        corroboration,
        episodes: episodes.len(),
        days: days.len(),
        support: Support {
            origins: origins.len(),
            kinds: kinds.len(),
            occasions: occasions.len(),
            structured,
            owner,
            tier: if owner || structured {
                Tier::Confirmed
            } else {
                corroboration
            },
        },
    }
}

/// A proposal can carry its provenance only in the method, with no episode.
pub(crate) fn sighting_method_sql(method: &str) -> String {
    format!(
        "{} AND {}",
        episode::not_own_sql(method),
        fact::not_aggregate_expr(method)
    )
}

/// The episode and method must both be independent evidence. The caller
/// supplies a SQL method expression and aliases the episode as `e`.
pub(crate) fn sighting_sql(method: &str) -> String {
    format!(
        "{} AND {}",
        episode::can_corroborate_sql(),
        sighting_method_sql(method)
    )
}

/// Load the founding citation (including legacy citation-only facts) and
/// the observation trail together. Keep methods distinct so a later attendee
/// observation can confirm an existing fact even on the same episode.
/// A user verification needs no episode and contributes no origin.
pub(crate) fn sightings(
    conn: &Connection,
    fact_id: Option<i64>,
) -> Result<HashMap<i64, Vec<Sighting>>> {
    let scope = if fact_id.is_some() {
        "fact WHERE id=?1"
    } else {
        "fact_current"
    };
    let mut stmt = conn.prepare(&format!(
        "WITH facts AS (
            SELECT id, episode_id, COALESCE(extractor,'') AS extractor FROM {scope}
         ), citations AS (
            SELECT id AS fact_id, episode_id, 'asserted' AS kind, extractor AS method
            FROM facts WHERE episode_id IS NOT NULL
            UNION
            SELECT o.fact_id, o.episode_id, o.kind, o.method
            FROM fact_observation o JOIN facts f ON f.id=o.fact_id
            WHERE (o.kind IN ('asserted','corroborated') AND o.episode_id IS NOT NULL)
               OR (o.kind='verified' AND o.method='user')
         )
         SELECT c.fact_id, c.kind, c.method, e.source, e.source_id, e.occurred_at
         FROM citations c LEFT JOIN episode e ON e.id=c.episode_id
         WHERE c.kind='verified'
            OR ({sighting})",
        sighting = sighting_sql("c.method"),
    ))?;
    let mut rows = stmt.query(rusqlite::params_from_iter(fact_id))?;
    let mut by_fact = HashMap::<i64, Vec<Sighting>>::new();
    while let Some(row) = rows.next()? {
        by_fact.entry(row.get(0)?).or_default().push(Sighting {
            kind: row.get(1)?,
            method: row.get(2)?,
            source: row.get::<_, Option<_>>(3)?.unwrap_or_default(),
            source_id: row.get::<_, Option<_>>(4)?.unwrap_or_default(),
            occurred_at: row.get::<_, Option<_>>(5)?.unwrap_or_default(),
        });
    }
    Ok(by_fact)
}

pub fn support_for(conn: &Connection, fact_id: i64) -> Result<Support> {
    let extractor: String = conn.query_row(
        "SELECT COALESCE(extractor,'') FROM fact WHERE id=?1",
        [fact_id],
        |r| r.get(0),
    )?;
    let rows = sightings(conn, Some(fact_id))?;
    Ok(classify(
        rows.get(&fact_id).map_or(&[], Vec::as_slice),
        &extractor,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Tier::*;

    fn seen(source: &str, id: &str, at: &str) -> Sighting {
        Sighting {
            source: source.into(),
            source_id: id.into(),
            occurred_at: at.into(),
            method: "llm".into(),
            kind: "asserted".into(),
        }
    }

    #[test]
    fn tiers_serialize_lowercase_and_unknowns_degrade() {
        for (tier, label) in [
            (Unverified, "unverified"),
            (Repeated, "repeated"),
            (Confirmed, "confirmed"),
        ] {
            assert_eq!(serde_json::to_value(tier).unwrap(), label);
            assert_eq!(serde_json::from_value::<Tier>(label.into()).unwrap(), tier);
        }
        assert_eq!(
            serde_json::from_str::<Tier>(r#""future""#).unwrap(),
            Unverified
        );
    }

    #[test]
    fn daily_origins_use_episode_time_in_utc() {
        for (source, daily, key) in [
            ("bee.conversation", "bee.daily", "bee:2026-01-02"),
            ("reflect.note", "reflect.daily", "reflect:2026-01-02"),
        ] {
            let a = seen(source, "a", "2026-01-01T23:30:00-02:00");
            let b = seen(source, "b", "2026-01-02 12:00:00");
            let summary = seen(daily, "c", "2026-01-02");
            assert_eq!(origin_key(&a).as_deref(), Some(key));
            assert_eq!(origin_key(&a), origin_key(&summary));
            let support = classify(&[a.clone(), b, summary], "llm");
            assert_eq!(
                (
                    support.origins,
                    support.kinds,
                    support.occasions,
                    support.tier
                ),
                (1, 1, 1, Unverified)
            );
            let next = seen(source, "d", "2026-01-03");
            let support = classify(&[a, next], "llm");
            assert_eq!(
                (
                    support.origins,
                    support.kinds,
                    support.occasions,
                    support.tier
                ),
                (2, 1, 2, Repeated)
            );
        }
    }

    #[test]
    fn episode_identity_is_source_scoped_except_across_session_importers() {
        let a = seen("slack.thread", "shared", "2026-02-01");
        assert_eq!(origin_key(&a).as_deref(), Some("slack.thread:shared"));
        let duplicate = Sighting {
            kind: "corroborated".into(),
            method: "precheck:fold".into(),
            ..a.clone()
        };
        assert_eq!(classify(&[a.clone(), duplicate], "llm").origins, 1);
        let b = seen("slack.channel", "shared", "2026-02-01");
        let s = classify(&[a.clone(), b], "llm");
        assert_eq!(
            (s.origins, s.kinds, s.occasions, s.tier),
            (2, 1, 1, Unverified)
        );
        for source in ["bee.conversation", "email.thread"] {
            let b = seen(source, "shared", "2026-02-01");
            let s = classify(&[a.clone(), b], "llm");
            assert_eq!(
                (s.origins, s.kinds, s.occasions, s.tier),
                (2, 2, 2, Confirmed)
            );
        }
        let first = seen("session.claude", "shared", "2026-02-01");
        let copy = seen("session.hermes", "shared", "2026-02-02");
        assert_eq!(origin_key(&first), origin_key(&copy));
        let s = classify(&[first, copy], "llm");
        assert_eq!((s.origins, s.occasions, s.tier), (1, 2, Unverified));
    }

    #[test]
    fn echoes_derivations_and_adverse_observations_supply_no_support() {
        let mut ignored = vec![];
        for (source, method, kind) in [
            ("agent:fixture", "llm", "asserted"),
            ("probe.web", "llm", "corroborated"),
            ("probe", "attendee", "asserted"),
            ("note", "Agent:fixture", "asserted"),
            ("note", "probe.web", "corroborated"),
            ("slack.thread", "npmi", "asserted"),
            ("calendar.event", "linker:knn", "corroborated"),
            ("bee.daily", "rule:fixture", "corroborated"),
            ("calendar.event", "attendee", "disputed"),
            ("note", "user", "corrected"),
            ("note", "verifier-deref", "verified"),
        ] {
            let s = Sighting {
                method: method.into(),
                kind: kind.into(),
                ..seen(source, "one", "2026-02-02")
            };
            assert!(origin_key(&s).is_none());
            ignored.push(s);
        }
        for extractor in fact::AGGREGATE_METHODS {
            assert_eq!(
                classify(&ignored, extractor),
                Support {
                    origins: 0,
                    kinds: 0,
                    occasions: 0,
                    owner: false,
                    structured: false,
                    tier: Unverified,
                }
            );
        }
    }

    #[test]
    fn owner_and_structured_evidence_confirm_without_repetition() {
        let verified = Sighting {
            kind: "verified".into(),
            method: "user".into(),
            ..seen("agent:fixture", "one", "2026-02-01")
        };
        assert!(origin_key(&verified).is_none());
        let s = classify(&[verified], "llm");
        assert!(s.owner);
        assert_eq!((s.origins, s.tier), (0, Confirmed));
        for extractor in ["attendee", "cv", "manual", "maildomain"] {
            let s = classify(&[], extractor);
            assert!(s.structured);
            assert_eq!(s.tier, Confirmed);
        }
        let mut calendar = seen("calendar.event", "meeting", "2026-02-01");
        assert_eq!(classify(&[calendar.clone()], "llm").tier, Unverified);
        calendar.method = "attendee".into();
        let s = classify(&[calendar.clone()], "llm");
        assert!(s.structured);
        assert_eq!(s.tier, Confirmed);
        calendar.source = "email.thread".into();
        assert_eq!(classify(&[calendar], "llm").tier, Unverified);
    }
}
