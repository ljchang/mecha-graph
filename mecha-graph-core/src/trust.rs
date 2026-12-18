//! Shared sighting rules and evidence tiers for reports and serving.

use crate::{episode, fact, Result};
use chrono::{DateTime, NaiveDate};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Repeated,
    Confirmed,
    #[default]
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

#[cfg(test)]
thread_local! {
    pub(crate) static MEASURED_FACTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn measure(sightings: &[Sighting], extractor: &str) -> Measures {
    #[cfg(test)]
    MEASURED_FACTS.set(MEASURED_FACTS.get() + 1);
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

/// Episode-backed observations used by measurement and the expiry clock.
pub(crate) const SIGHTING_OBSERVATION: &str =
    "o.kind IN ('asserted','corroborated') AND o.episode_id IS NOT NULL";

/// Shared input for measurement and excerpts. Preserve citation-only facts
/// and distinct methods on the same episode. Verification needs no episode.
fn citations(scope: &str) -> String {
    format!(
        "WITH facts AS (
            SELECT id, uid, episode_id, COALESCE(extractor,'') AS extractor FROM {scope}
         ), citations AS (
            SELECT id AS fact_id, episode_id, 'asserted' AS kind, extractor AS method
            FROM facts WHERE episode_id IS NOT NULL
            UNION
            SELECT o.fact_id, o.episode_id, o.kind, o.method
            FROM fact_observation o JOIN facts f ON f.id=o.fact_id
            WHERE ({SIGHTING_OBSERVATION})
               OR (o.kind='verified' AND o.method='user')
         )"
    )
}

const SELECTED: &str = "fact WHERE id IN (SELECT value FROM json_each(?1))";

/// One query for either the report's live positives or an explicit set
/// (which can include denials and history). Keep even facts with no
/// eligible sightings so structured extractors still get their override.
pub(crate) fn measure_facts(
    conn: &Connection,
    ids: Option<&[i64]>,
) -> Result<HashMap<i64, Measures>> {
    let scope = if ids.is_some() {
        SELECTED
    } else {
        "fact_current"
    };
    let mut stmt = conn.prepare_cached(&format!(
        "{}, eligible AS (
           SELECT c.fact_id, c.kind, c.method, e.source, e.source_id, e.occurred_at
           FROM citations c LEFT JOIN episode e ON e.id=c.episode_id
           WHERE c.kind='verified' OR ({})
         )
         SELECT f.id, f.extractor, c.kind, c.method, c.source, c.source_id, c.occurred_at
         FROM facts f LEFT JOIN eligible c ON c.fact_id=f.id ORDER BY f.id",
        citations(scope),
        sighting_sql("c.method")
    ))?;
    let mut rows = stmt.query(rusqlite::params_from_iter(
        ids.map(serde_json::to_string).transpose()?,
    ))?;
    let mut result = HashMap::new();
    let mut current: Option<(i64, String)> = None;
    let mut trail = Vec::new();
    while let Some(row) = rows.next()? {
        let id = row.get(0)?;
        if current.as_ref().is_none_or(|(prev, _)| *prev != id) {
            if let Some((prev, extractor)) = current.replace((id, row.get(1)?)) {
                result.insert(prev, measure(&trail, &extractor));
                trail.clear();
            }
        }
        if let Some(kind) = row.get(2)? {
            trail.push(Sighting {
                kind,
                method: row.get(3)?,
                source: row.get::<_, Option<_>>(4)?.unwrap_or_default(),
                source_id: row.get::<_, Option<_>>(5)?.unwrap_or_default(),
                occurred_at: row.get::<_, Option<_>>(6)?.unwrap_or_default(),
            });
        }
    }
    if let Some((id, extractor)) = current {
        result.insert(id, measure(&trail, &extractor));
    }
    Ok(result)
}

pub fn support_for(conn: &Connection, fact_id: i64) -> Result<Support> {
    Ok(measure_facts(conn, Some(&[fact_id]))?
        .remove(&fact_id)
        .ok_or(rusqlite::Error::QueryReturnedNoRows)?
        .support)
}

/// Additive fields on a served fact. The acceptance label stays separate.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FactEvidence {
    #[serde(default)]
    pub evidence_tier: Tier,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
}

/// Evidence served separately from its fact must carry acceptance too.
#[derive(Debug, Clone, Default, Serialize)]
pub struct LabeledEvidence {
    pub tier: String,
    #[serde(flatten)]
    pub evidence: FactEvidence,
}

impl FactEvidence {
    pub fn annotate(&self, mut item: serde_json::Value) -> serde_json::Value {
        item["evidence_tier"] = self.evidence_tier.label().into();
        if let Some(quote) = &self.quote {
            item["quote"] = quote.as_str().into();
        }
        item
    }

    pub fn label(&self) -> String {
        let tier = self.evidence_tier.label();
        match &self.quote {
            Some(q) => format!("[{tier}] {q:?}"),
            None => format!("[{tier}]"),
        }
    }
}

impl Tier {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unverified => "unverified",
            Self::Repeated => "repeated",
            Self::Confirmed => "confirmed",
        }
    }
}

/// Never quote a denial. A cited episode can affirm the very object
/// that the correction rejects. The denial still gets its evidence tier.
///
/// Use a linked candidate's exact excerpt when available. Otherwise
/// prefer the founding episode, then the earliest eligible citation.
/// Check the episode's sensitivity directly even for a visible fact.
/// A long episode that holds neither the stored excerpt, the statement
/// nor the object gives no quote: its opening lines are not the support.
/// A short body is shown whole. When speech exists, only a matching
/// utterance qualifies, even for a short conversation.
fn quotes(conn: &Connection, ids: &[i64], include_private: bool) -> Result<HashMap<i64, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare_cached(&format!(
        "{}, passages AS (
          SELECT f.id, e.id AS ep, e.id IS f.episode_id AS founding,
                 COALESCE(u.text, e.body) AS body, u.seq, u.speaker,
                 NULLIF(trim(claim.statement),'') AS statement,
                 NULLIF(trim(COALESCE(obj.name,claim.object_value)),'') AS object,
                 CASE WHEN json_valid(p.payload) THEN
                    COALESCE(json_extract(p.payload,'$.evidence'),json_extract(p.payload,'$.quote'))
                 END AS excerpt
          FROM facts f JOIN citations c ON c.fact_id=f.id
          JOIN episode e ON e.id=c.episode_id
          LEFT JOIN episode_utterance u ON u.episode_id=e.id
          JOIN fact claim ON claim.id=f.id
          LEFT JOIN nodes obj ON obj.id=claim.object_id
          LEFT JOIN fact_candidate p ON p.fact_uid=f.uid AND p.episode_id=e.id
             AND p.status IN ('accepted','shadow') AND COALESCE(p.proposed_by,'candidate')=c.method
          WHERE claim.polarity='positive' AND c.kind IN ('asserted','corroborated') AND ({})
            AND (?2 OR e.sensitivity IN ('public','personal')) AND trim(COALESCE(u.text,e.body))<>''
        ), excerpts AS (
          SELECT *, COALESCE(NULLIF(instr(lower(body), lower(statement)),0),
                             NULLIF(instr(lower(body), lower(object)),0)) AS pos
          FROM passages
        ), choices AS (
          SELECT id, ep, founding, seq,
                 CASE WHEN seq IS NULL THEN '' ELSE COALESCE(NULLIF(trim(speaker),''),'Unknown') || ': ' END AS prefix,
                 CASE WHEN pos IS NOT NULL THEN trim(substr(body,MAX(1,pos-80),240))
                      WHEN seq IS NULL AND length(trim(body))<=240 THEN trim(body) END AS snippet,
                 CASE WHEN typeof(excerpt)='text' AND trim(excerpt)<>'' AND instr(body,excerpt)>0
                      THEN substr(trim(excerpt),1,240) END AS exact
          FROM excerpts
        )
        SELECT id, prefix || COALESCE(exact,snippet) FROM choices WHERE COALESCE(exact,snippet) IS NOT NULL
        ORDER BY id, exact IS NULL, founding DESC, ep, seq, exact",
        citations(SELECTED),
        sighting_sql("c.method")
    ))?;
    let mut rows = stmt.query(rusqlite::params![
        serde_json::to_string(ids)?,
        include_private
    ])?;
    let mut out = HashMap::new();
    while let Some(r) = rows.next()? {
        let quote: String = r.get(1)?;
        if !quote.trim().is_empty() {
            out.entry(r.get(0)?).or_insert(quote);
        }
    }
    Ok(out)
}

/// Surfaces outside the quote budget request tiers only.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Quotes {
    Omit,
    PublicAndPersonal,
    IncludePrivate,
}

impl Quotes {
    pub(crate) fn for_read(include_private: bool) -> Self {
        if include_private {
            Self::IncludePrivate
        } else {
            Self::PublicAndPersonal
        }
    }
}

/// A fallback tier is indistinguishable from a measured Unverified tier.
/// Keep the status of this read alongside the data, including for UID lookups.
#[derive(Default)]
pub(crate) struct EvidenceBatch<K, V = FactEvidence> {
    pub by_id: HashMap<K, V>,
    pub evidence_off: bool,
}

impl EvidenceBatch<i64> {
    pub fn labeled(&self, id: i64, tier: String) -> LabeledEvidence {
        LabeledEvidence {
            tier,
            evidence: self.by_id.get(&id).cloned().unwrap_or_default(),
        }
    }
}

/// Object envelopes built with json! follow the same omission rule as ContextPack.
pub fn with_evidence_status(mut out: serde_json::Value, evidence_off: bool) -> serde_json::Value {
    if evidence_off {
        out["evidence_off"] = true.into();
    }
    out
}

/// Serving fails closed on missing evidence while the report propagates errors.
pub(crate) fn evidence_for(conn: &Connection, ids: &[i64], policy: Quotes) -> EvidenceBatch<i64> {
    if ids.is_empty() {
        return EvidenceBatch::default();
    }
    let mut evidence_off = false;
    let measures = measure_facts(conn, Some(ids)).unwrap_or_else(|err| {
        evidence_off = true;
        read_warning!("mecha-graph: measure_facts failed ({err}), treating facts as unverified");
        HashMap::new()
    });
    let needs_quote: Vec<_> = ids
        .iter()
        .copied()
        .filter(|id| {
            policy != Quotes::Omit
                && measures
                    .get(id)
                    .is_none_or(|m| m.support.tier != Tier::Confirmed)
        })
        .collect();
    let quotes =
        quotes(conn, &needs_quote, policy == Quotes::IncludePrivate).unwrap_or_else(|err| {
            evidence_off = true;
            read_warning!("mecha-graph: quotes failed ({err}), omitting excerpts");
            HashMap::new()
        });
    let by_id = ids
        .iter()
        .map(|&id| {
            (
                id,
                FactEvidence {
                    evidence_tier: measures
                        .get(&id)
                        .map(|m| m.support.tier)
                        .unwrap_or_default(),
                    quote: quotes.get(&id).cloned(),
                },
            )
        })
        .collect();
    EvidenceBatch {
        by_id,
        evidence_off,
    }
}

pub(crate) fn evidence_by_uid(
    conn: &Connection,
    uids: &[&str],
    policy: Quotes,
) -> Result<EvidenceBatch<String, LabeledEvidence>> {
    if uids.is_empty() {
        return Ok(EvidenceBatch::default());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT id,uid,tier FROM fact WHERE uid IN (SELECT value FROM json_each(?1))",
    )?;
    let (ids, keys): (Vec<i64>, Vec<(String, String)>) = stmt
        .query_map([serde_json::to_string(uids)?], |r| {
            Ok((r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?)))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .unzip();
    let evidence = evidence_for(conn, &ids, policy);
    let by_id = keys
        .into_iter()
        .zip(ids)
        .map(|((uid, tier), id)| (uid, evidence.labeled(id, tier)))
        .collect();
    Ok(EvidenceBatch {
        by_id,
        evidence_off: evidence.evidence_off,
    })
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
