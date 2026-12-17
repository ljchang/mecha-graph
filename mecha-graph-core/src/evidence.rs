//! Count the evidence on file without changing trust, resolving names or
//! comparing statements. Only predicate and episode source labels leave the store.

use crate::{
    ladder::{HUMAN_VERDICT_SQL, KEY_SQL},
    precheck::{DURABLE_CLASSES, SINGLE_VALUED},
    trust::{self, Measures, Tier},
    Result,
};
use rusqlite::{Connection, Row, Statement};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Serialize)]
pub struct Evidence {
    pub expired: crate::expiry::ExpiredCounts,
    pub routes: BTreeMap<&'static str, Tiers>,
    /// Subtotals of the undetermined route, keyed by the reason.
    pub undetermined: BTreeMap<&'static str, Tiers>,
    pub tiers: ComputedTiers,
    pub works_at: WorksAt,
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
    pub(crate) fn add(&mut self, shadow: bool) {
        self.total += 1;
        if shadow {
            self.shadow += 1;
        } else {
            self.reviewed += 1;
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct TierCounts {
    pub unverified: usize,
    pub repeated: usize,
    pub confirmed: usize,
}

impl TierCounts {
    pub(crate) fn add(&mut self, tier: Tier) {
        match tier {
            Tier::Unverified => self.unverified += 1,
            Tier::Repeated => self.repeated += 1,
            Tier::Confirmed => self.confirmed += 1,
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Conflicts {
    pub same_tier: usize,
    pub different_tiers: usize,
}

#[derive(Debug, Default, Serialize)]
pub struct ComputedTiers {
    pub total: TierCounts,
    pub reviewed: TierCounts,
    pub shadow: TierCounts,
    pub by_route: BTreeMap<&'static str, TierCounts>,
    pub by_extractor: BTreeMap<&'static str, TierCounts>,
    pub top_predicates: Vec<(String, TierCounts)>,
    pub conflicts: Conflicts,
}

fn extractor_family(extractor: &str) -> &'static str {
    if extractor == "llm" || extractor.starts_with("llm:") {
        "llm"
    } else if trust::structured_extractor(extractor).is_some() {
        "structured"
    } else if crate::fact::is_aggregate_method(extractor) {
        "aggregate"
    } else {
        "other"
    }
}

// One entry per single-valued (subject, predicate). Compare against the
// first value and tier so a three-way conflict still counts exactly once.
struct Values {
    first: (bool, String),
    tier: Tier,
    multiple: bool,
    mixed: bool,
}

#[derive(Default)]
struct TierReport {
    counts: ComputedTiers,
    predicates: BTreeMap<String, TierCounts>,
    pairs: HashMap<(String, String), Values>,
}

impl TierReport {
    fn add(
        &mut self,
        row: &Row<'_>,
        predicate: &str,
        extractor: &str,
        shadow: bool,
        tier: Tier,
    ) -> Result<()> {
        let c = &mut self.counts;
        c.total.add(tier);
        if shadow {
            c.shadow.add(tier);
        } else {
            c.reviewed.add(tier);
        }
        c.by_extractor
            .entry(extractor_family(extractor))
            .or_default()
            .add(tier);
        self.predicates
            .entry(predicate.to_owned())
            .or_default()
            .add(tier);
        if SINGLE_VALUED.contains(&predicate) {
            // Keep node ids distinct from literals. An absent object supplies no value.
            if let Some(value) = row.get::<_, Option<String>>("value")? {
                let value = (row.get("is_node")?, value);
                self.pairs
                    .entry((row.get("subject_id")?, predicate.to_owned()))
                    .and_modify(|v| {
                        v.multiple |= v.first != value;
                        v.mixed |= v.tier != tier;
                    })
                    .or_insert(Values {
                        first: value,
                        tier,
                        multiple: false,
                        mixed: false,
                    });
            }
        }
        Ok(())
    }

    fn finish(mut self, all: &Corroboration) -> ComputedTiers {
        for (predicate, _) in &all.top_predicates {
            self.counts.top_predicates.push((
                predicate.clone(),
                self.predicates.remove(predicate).unwrap_or_default(),
            ));
        }
        for values in self.pairs.into_values().filter(|v| v.multiple) {
            if values.mixed {
                self.counts.conflicts.different_tiers += 1;
            } else {
                self.counts.conflicts.same_tier += 1;
            }
        }
        self.counts
    }
}

const PUBLIC_MAIL_PROVIDERS: &[&str] = &[
    "gmail.com",
    "googlemail.com",
    "yahoo.com",
    "hotmail.com",
    "outlook.com",
    "live.com",
    "icloud.com",
    "me.com",
    "mac.com",
    "aol.com",
    "proton.me",
    "protonmail.com",
    "msn.com",
    "qq.com",
    "163.com",
];

fn email_domain(email: &str) -> Option<&str> {
    let (_, domain) = email.rsplit_once('@')?;
    (!domain.is_empty()).then_some(domain)
}

fn is_org_email(email: &str) -> bool {
    org_email_domain(email).is_some()
}

pub(crate) fn org_email_domain(email: &str) -> Option<&str> {
    email_domain(email).filter(|domain| {
        !PUBLIC_MAIL_PROVIDERS
            .iter()
            .any(|p| domain.eq_ignore_ascii_case(p))
    })
}

pub(crate) fn url_host(url: &str) -> String {
    let url = match url.split_once("://") {
        Some((scheme, rest)) if !scheme.contains(['/', '?', '#']) => rest,
        _ => url.strip_prefix("//").unwrap_or(url),
    };
    let authority = url.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    host.strip_prefix("www.").map(str::to_owned).unwrap_or(host)
}

/// The host itself and all parents at whole-label boundaries. Also used
/// to index both directions of domain_agrees in the registry dry run.
pub(crate) fn host_suffixes(host: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(host), |s| s.split_once('.').map(|(_, parent)| parent))
}

// Compare whole labels in either direction. Sibling subdomains don't agree.
fn domain_agrees(email: &str, url: &str) -> bool {
    let Some(domain) = email_domain(email) else {
        return false;
    };
    let domain = domain.to_ascii_lowercase();
    let host = url_host(url);
    !host.is_empty()
        && (host_suffixes(&domain).any(|s| s == host) || host_suffixes(&host).any(|s| s == domain))
}

#[derive(Debug, Default, Serialize)]
pub struct WorksAt {
    /// Live facts where the subject is no person node, or the object is
    /// text or a node that is not an organisation.
    pub outside_population: usize,
    /// Of those, the object is text.
    pub outside_literal_object: usize,
    pub facts: usize,
    pub people: usize,
    pub orgs: usize,
    pub by_tier: TierCounts,
    pub person_has_orcid: usize,
    pub person_has_email: usize,
    pub person_has_org_email: usize,
    pub person_has_no_key: usize,
    pub org_has_url: usize,
    pub org_has_no_key: usize,
    pub org_email_and_org_url: usize,
    pub domain_agrees: usize,
    pub domain_agrees_by_tier: TierCounts,
    pub domain_disagrees: usize,
    pub affiliation_agrees: usize,
    pub affiliation_differs: usize,
    pub affiliation_none: usize,
}

#[derive(Default)]
struct WorksAtReport {
    counts: WorksAt,
    people: HashSet<String>,
    orgs: HashSet<String>,
}

impl WorksAtReport {
    fn add(&mut self, row: &Row<'_>, keys: &mut Statement<'_>, tier: Tier) -> Result<()> {
        let c = &mut self.counts;
        if !row.get::<_, bool>("is_node")? || !row.get::<_, bool>("person_subject")? {
            c.outside_population += 1;
            c.outside_literal_object += usize::from(!row.get::<_, bool>("is_node")?);
            return Ok(());
        }
        let person: String = row.get("subject_id")?;
        let org: String = row.get("value")?;
        let mut rows = keys.query([&person, &org])?;
        let mut has_orcid = false;
        let mut has_email = false;
        let mut org_emails = Vec::new();
        let mut urls = Vec::new();
        while let Some(key) = rows.next()? {
            match key.get::<_, String>(0)?.as_str() {
                "orcid" => has_orcid = true,
                "email" => {
                    has_email = true;
                    let email: String = key.get(1)?;
                    if is_org_email(&email) {
                        org_emails.push(email);
                    }
                }
                "url" => urls.push(key.get::<_, String>(1)?),
                _ => {}
            }
        }

        // MAX over live org links: any match wins, and no rows yield NULL.
        match row.get::<_, Option<bool>>("affiliation_matches")? {
            Some(true) => c.affiliation_agrees += 1,
            Some(false) => c.affiliation_differs += 1,
            None => c.affiliation_none += 1,
        }
        c.facts += 1;
        c.people += usize::from(self.people.insert(person));
        c.orgs += usize::from(self.orgs.insert(org));
        c.by_tier.add(tier);
        c.person_has_orcid += usize::from(has_orcid);
        c.person_has_email += usize::from(has_email);
        c.person_has_org_email += usize::from(!org_emails.is_empty());
        c.person_has_no_key += usize::from(!has_orcid && org_emails.is_empty());
        c.org_has_url += usize::from(!urls.is_empty());
        c.org_has_no_key += usize::from(urls.is_empty());
        if !org_emails.is_empty() && !urls.is_empty() {
            c.org_email_and_org_url += 1;
            if org_emails
                .iter()
                .any(|email| urls.iter().any(|url| domain_agrees(email, url)))
            {
                c.domain_agrees += 1;
                c.domain_agrees_by_tier.add(tier);
            } else {
                c.domain_disagrees += 1;
            }
        }
        Ok(())
    }
}

// An auto decision has no record of which branch fired. Give counts for
// the observable signals, keeping overlapping explanations out of the
// definitive routes. In particular, today's class_ledger is not history.
pub(crate) enum Route {
    Known(&'static str),
    Undetermined(&'static str),
}

pub(crate) fn route(
    row: &Row<'_>,
    extractor: &str,
    predicate: &str,
    shadow: bool,
) -> rusqlite::Result<Route> {
    use Route::{Known, Undetermined};
    if shadow {
        return Ok(Known("shadow_minted"));
    }
    let decision = match row.get::<_, i64>("matches")? {
        0 => match trust::structured_extractor(extractor) {
            Some("attendee") => Known("calendar_attendee"),
            Some(name) => Known(name),
            None if extractor == "reflect" => Known("reflect"),
            None if extractor == "npmi" => Known("npmi"),
            _ if row.get::<_, bool>("verified")? => Known("human_accepted"),
            None if extractor == crate::gtd::TASK_AGENT
                && matches!(predicate, "about" | "waiting_on") =>
            {
                Known("agent_task")
            }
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

// Historically precheck, the supported-verdict lane and kg_upsert all wrote
// the same auto reviewer. Promotions set promoted_at and demotions never clear it. A
// class with no promotion cannot have used the ladder. A promotion alone
// cannot tell us which branch a specific acceptance took.
fn auto_route(row: &Row<'_>, extractor: &str, predicate: &str) -> rusqlite::Result<Route> {
    use Route::{Known, Undetermined};
    // The ladder marks its own acceptances on the row since it became the
    // only writer of `auto`. An unmarked row is historical and may be any of three.
    if row.get::<_, bool>("accepted_by_ladder")? {
        return Ok(Known("precheck_auto"));
    }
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
    fn add(&mut self, predicate: &str, shadow: bool, m: &Measures) {
        let (episodes, kinds, days) = (m.episodes, m.support.kinds, m.days);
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
            match m.corroboration {
                Tier::Confirmed => counts.independent_kinds += 1,
                Tier::Repeated => counts.repeated += 1,
                Tier::Unverified if episodes == 1 => counts.single_sighting += 1,
                Tier::Unverified => counts.other += 1,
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
/// Sightings are read separately, so a candidate join cannot multiply them.
pub(crate) fn live_routes_sql(columns: &str) -> String {
    format!("
SELECT f.predicate, COALESCE(f.extractor,''), f.tier <> 'reviewed',
       f.id, {columns},
       COUNT(c.id) AS matches, c.status='shadow' AS minted, c.reviewed_by AS reviewer,
       c.episode_id IS NULL AND COALESCE(c.confidence,0) >= 0.9 AS high_confidence_no_episode,
       COALESCE(c.accepted_by_ladder, 0) AS accepted_by_ladder,
       EXISTS (SELECT 1 FROM class_ledger l
               WHERE l.proposer=COALESCE(c.proposed_by,'?') AND l.predicate={KEY_SQL}
                 AND (l.promoted_at IS NOT NULL OR l.rung <> 'staged')) AS ever_promoted,
       EXISTS (SELECT 1 FROM agent_verdict v WHERE v.candidate_id=c.id
               AND v.mechanism='verification' AND v.verdict='supported') AS supported,
       EXISTS (SELECT 1 FROM fact_observation o WHERE o.fact_id=f.id
               AND o.kind='verified' AND o.method='user' AND o.episode_id IS f.episode_id) AS verified
FROM fact_current f
LEFT JOIN retrieval_touch t ON t.kind='fact' AND t.ref_id=f.uid
LEFT JOIN fact_candidate c ON c.fact_uid=f.uid AND c.status IN ('accepted','shadow')
    AND c.episode_id IS f.episode_id AND COALESCE(c.proposed_by,'candidate')=f.extractor
GROUP BY f.id")
}

fn live_sql() -> String {
    live_routes_sql(
        "f.subject_id, f.object_id IS NOT NULL AS is_node,
       COALESCE(f.object_id, f.object_value) AS value,
       CASE WHEN f.predicate='works_at' THEN EXISTS (
           SELECT 1 FROM nodes WHERE id=f.subject_id AND node_type='person'
       ) AND (f.object_id IS NULL OR EXISTS (
           SELECT 1 FROM nodes WHERE id=f.object_id AND node_type='org'
       )) END AS person_subject,
       CASE WHEN f.predicate='works_at' THEN (
           SELECT MAX(a.object_id=f.object_id)
           FROM fact_current a JOIN nodes org ON org.id=a.object_id AND org.node_type='org'
           WHERE a.subject_id=f.subject_id AND a.predicate='affiliated_with'
       ) END AS affiliation_matches,
       julianday(?1) - julianday(f.ingested_at) AS age, t.ref_id IS NOT NULL AS retrieved",
    )
}

/// Pin one read snapshot and one clock across all three populations.
pub fn report(conn: &Connection) -> Result<Evidence> {
    let tx = conn.unchecked_transaction()?;
    let now: String = tx.query_row("SELECT datetime('now')", [], |r| r.get(0))?;
    report_at(&tx, &now)
}

fn report_at(conn: &Connection, now: &str) -> Result<Evidence> {
    let mut routes = BTreeMap::<_, Tiers>::new();
    let mut undetermined = BTreeMap::<_, Tiers>::new();
    let mut tiers = TierReport::default();
    let mut works_at = WorksAtReport::default();
    // Keep the two indexed lookups out of live_sql: multiple keys on either
    // endpoint must never multiply candidate matches or fact counts.
    let mut keys = conn.prepare(
        "SELECT kind, value FROM node_identifier WHERE node_id=?1 AND kind IN ('orcid','email')
         UNION ALL
         SELECT kind, value FROM node_identifier WHERE node_id=?2 AND kind='url'",
    )?;
    let mut measured = trust::measure_facts(conn, None)?;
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
        let id: i64 = row.get("id")?;
        let measures = measured
            .remove(&id)
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        tiers.add(row, &predicate, &extractor, shadow, measures.support.tier)?;
        if predicate == "works_at" {
            works_at.add(row, &mut keys, measures.support.tier)?;
        }
        let name = match route(row, &extractor, &predicate, shadow)? {
            Route::Known(name) => name,
            Route::Undetermined(why) => {
                undetermined.entry(why).or_default().add(shadow);
                "undetermined"
            }
        };
        routes.entry(name).or_default().add(shadow);
        tiers
            .counts
            .by_route
            .entry(name)
            .or_default()
            .add(measures.support.tier);
        all.add(&predicate, shadow, &measures);
        if extractor == "llm" {
            llm.add(&predicate, shadow, &measures);
        }
        if shadow {
            let age: f64 = row.get("age")?;
            let retrieved: bool = row.get("retrieved")?;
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
    let all = all.finish();
    Ok(Evidence {
        expired: crate::expiry::counts(conn)?,
        routes, undetermined, tiers: tiers.finish(&all), all, llm: llm.finish(), shadow_age,
        works_at: works_at.counts,
        pending: pending(conn, now)?,
        human: calibration(conn)?,
        notes: &[
            "Trusted vs sampled is undetermined. Auto decisions do not record the rung.",
            "Durable and agent routes require no recorded ladder promotion for the class.",
            "Human acceptance includes confirmed shadows. Confirmation replaces the original status.",
            "Historical verdicts follow review --proposers, including legacy accepts without a reviewer.",
            "Days use UTC episode dates. Kinds group sources by prefix. Repetition requires two dates and two origins.",
            "Owner verification or structured evidence can confirm even a single sighting.",
            "An affiliation is an address, not employment.",
            "The public mail provider list is fixed and small, so person_has_org_email is an upper bound.",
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
    fn public_mail_excludes_only_the_exact_provider_domain() {
        assert!(!is_org_email("a@GMAIL.COM"));
        assert!(is_org_email("a@unit.gmail.com"));
        assert!(!is_org_email("missing-domain"));
        assert!(!is_org_email("a@"));
    }

    #[test]
    fn domain_agreement_requires_a_host_and_whole_labels() {
        assert!(domain_agrees("a@lab.test", "lab.test"));
        assert!(domain_agrees("a@unit.lab.test", "https://lab.test"));
        assert!(domain_agrees("a@lab.test", "http://unit.lab.test"));
        assert!(domain_agrees(
            "a@LaB.Test",
            "HTTPS://WWW.LAB.test:8443/people"
        ));
        assert!(!domain_agrees("a@lab.test", "https://other.test/lab.test"));
        assert!(!domain_agrees("a@lab.test", "https://otherlab.test"));
        assert!(!domain_agrees("a@one.lab.test", "two.lab.test"));
        assert!(!domain_agrees("lab.test", "https://lab.test"));
        assert!(!domain_agrees("a@lab.test", "https:///lab.test"));
        assert!(!domain_agrees("a@lab.test", "/?next=https://lab.test"));
        assert!(!domain_agrees(
            "a@lab.test",
            "https://lab.test:pw@other.test"
        ));
        assert!(!domain_agrees("a@", ""));
    }

    #[test]
    fn works_at_counts_live_facts_once_across_all_identifier_pairs() {
        let conn = fixture();
        for (id, kind, name) in [
            ("p1", "person", "Rowan Ellery"),
            ("p2", "person", "Nadia"),
            ("p3", "person", "Wren"),
            ("p4", "person", "Ada"),
            ("o1", "org", "Westfield"),
            ("o2", "org", "Hidden Lab"),
            ("o3", "org", "Hidden Studio"),
        ] {
            graph::upsert_node(&conn, &graph::Node::new(id, kind, name)).unwrap();
        }
        for (id, kind, value) in [
            ("p1", "email", "first@unrelated.test"),
            ("p1", "email", "second@westfield.test"),
            ("p1", "orcid", "hidden-orcid-one"),
            ("p2", "email", "one@unit.westfield.test"),
            ("p2", "email", "two@hidden-lab.test"),
            ("p3", "email", "public-only@GmAiL.CoM"),
            ("p4", "orcid", "hidden-orcid-two"),
            ("o1", "url", "https://alternate.test"),
            ("o1", "url", "https://www.westfield.test/staff"),
            ("o2", "url", "hidden-lab.test"),
        ] {
            graph::upsert_identifier(&conn, kind, value, id, "fixture").unwrap();
        }
        let work = |person, org: Option<&str>, ep, extractor| {
            fact::assert_fact(
                &conn,
                person,
                "works_at",
                org,
                org.is_none().then_some("hidden-literal"),
                "hidden-statement",
                ep,
                None,
                0.8,
                extractor,
            )
            .unwrap()
        };
        for org in ["o1", "o2", "o3"] {
            work("p1", Some(org), None, "llm");
        }
        for day in ["2026-01-01", "2026-01-02"] {
            work(
                "p2",
                Some("o1"),
                Some(episode(&conn, "bee.daily", day)),
                "llm",
            );
        }
        work("p2", Some("o2"), None, "manual");
        work("p3", Some("o1"), None, "llm");
        work("p4", Some("o1"), None, "llm");
        work("p1", None, None, "manual");
        work("widget", Some("o1"), None, "manual");
        // An employer that is a node, but no organisation, is outside too.
        work("p3", Some("widget"), None, "manual");
        let closed = work("p2", Some("o3"), None, "llm");
        fact::close_valid_time(&conn, &closed, None).unwrap();
        let denied = work("p4", Some("o2"), None, "llm");
        conn.execute("UPDATE fact SET polarity='negative' WHERE uid=?1", [denied])
            .unwrap();

        let before = conn.total_changes();
        let w = report(&conn).unwrap().works_at;
        assert_eq!(conn.total_changes(), before);
        assert_eq!(w.outside_population, 3);
        assert_eq!(w.outside_literal_object, 1);
        assert_eq!((w.facts, w.people, w.orgs), (7, 4, 3));
        let t = w.by_tier;
        assert_eq!((t.unverified, t.repeated, t.confirmed), (5, 1, 1));
        assert_eq!(w.person_has_orcid, 4);
        assert_eq!(w.person_has_email, 6);
        assert_eq!(w.person_has_org_email, 5);
        assert_eq!(w.person_has_no_key, 1);
        assert_eq!(w.org_has_url, 6);
        assert_eq!(w.org_has_no_key, 1);
        assert_eq!(w.org_email_and_org_url, 4);
        assert_eq!(w.domain_agrees, 3);
        assert_eq!(w.domain_disagrees, 1);
        let t = w.domain_agrees_by_tier;
        assert_eq!((t.unverified, t.repeated, t.confirmed), (1, 1, 1));
    }

    #[test]
    fn works_at_compares_each_live_pair_with_live_org_affiliations_once() {
        let conn = fixture();
        for (id, kind) in [
            ("hidden-p1", "person"),
            ("hidden-p2", "person"),
            ("hidden-p3", "person"),
            ("hidden-a", "org"),
            ("hidden-b", "org"),
            ("hidden-c", "org"),
        ] {
            graph::upsert_node(&conn, &graph::Node::new(id, kind, id)).unwrap();
        }
        let link = |person, predicate, org: Option<&str>, extractor| {
            fact::assert_fact(
                &conn,
                person,
                predicate,
                org,
                org.is_none().then_some("hidden-text"),
                "hidden-statement",
                None,
                None,
                0.8,
                extractor,
            )
            .unwrap()
        };
        for org in ["hidden-a", "hidden-b", "hidden-c"] {
            link("hidden-p1", "works_at", Some(org), "llm");
        }
        link("hidden-p2", "works_at", Some("hidden-a"), "llm");
        link("hidden-p3", "works_at", Some("hidden-a"), "llm");
        link("hidden-p1", "works_at", None, "llm");
        link("widget", "works_at", Some("hidden-a"), "llm");
        link(
            "hidden-p1",
            "affiliated_with",
            Some("hidden-a"),
            "maildomain",
        );
        link("hidden-p1", "affiliated_with", Some("hidden-b"), "llm");
        link("hidden-p2", "affiliated_with", Some("widget"), "maildomain");
        link("hidden-p2", "affiliated_with", None, "llm");
        for (org, change) in [
            ("hidden-a", "polarity='negative'"),
            ("hidden-b", "invalidated_at='2026-02-01'"),
            ("hidden-c", "valid_to='2026-02-01'"),
        ] {
            let uid = link("hidden-p2", "affiliated_with", Some(org), "maildomain");
            conn.execute(&format!("UPDATE fact SET {change} WHERE uid=?1"), [uid])
                .unwrap();
        }
        conn.execute_batch("PRAGMA query_only=ON").unwrap();
        let report = serde_json::to_value(report(&conn).unwrap()).unwrap();
        let w = &report["works_at"];
        assert_eq!(w["facts"], 5);
        assert_eq!(w["affiliation_agrees"], 2);
        assert_eq!(w["affiliation_differs"], 1);
        assert_eq!(w["affiliation_none"], 2);
        assert!(!report.to_string().contains("hidden-"));
    }

    #[test]
    fn owner_verified_task_link_routes_to_human_accepted() {
        use crate::gtd;
        let conn = fixture();
        let task = gtd::create_task(&conn, "Inspect widget", None, None, None).unwrap();
        gtd::add_task_about(&conn, &task, "Widgetxyz", gtd::TASK_AGENT).unwrap();
        assert_eq!(report(&conn).unwrap().routes["agent_task"].reviewed, 1);
        let id = conn
            .query_row("SELECT id FROM fact WHERE predicate='about'", [], |r| {
                r.get(0)
            })
            .unwrap();
        fact::record_observation(&conn, id, None, "verified", "user", None).unwrap();
        let r = report(&conn).unwrap();
        assert!(!r.routes.contains_key("agent_task"));
        assert_eq!(r.routes["human_accepted"].reviewed, 1);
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
        // The same rows marked by the ladder have one possible writer.
        let before = r.routes["precheck_auto"].total;
        conn.execute(
            "UPDATE fact_candidate SET accepted_by_ladder=1 WHERE reviewed_by='auto'",
            [],
        )
        .unwrap();
        let marked = report(&conn).unwrap();
        assert!(marked.routes["precheck_auto"].total > before);
        assert!(!marked
            .undetermined
            .keys()
            .any(|why| why.contains("kg_upsert") || why.contains("Supported")));
        conn.execute("UPDATE fact_candidate SET accepted_by_ladder=0", [])
            .unwrap();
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
        let t = &r.tiers;
        let live: usize = conn
            .query_row("SELECT COUNT(*) FROM fact_current", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            t.total.unverified + t.total.repeated + t.total.confirmed,
            live
        );
        assert_eq!(
            (t.total.unverified, t.total.repeated, t.total.confirmed),
            (2, 1, 3)
        );
        assert_eq!((t.reviewed.unverified, t.reviewed.confirmed), (1, 1));
        assert_eq!(
            (t.shadow.unverified, t.shadow.repeated, t.shadow.confirmed),
            (1, 1, 2)
        );
        assert_eq!(
            t.by_extractor["llm"].confirmed,
            r.llm.total.independent_kinds
        );
        assert_eq!(t.by_extractor["llm"].repeated, r.llm.total.repeated);
        assert_eq!(t.by_extractor["structured"].confirmed, 1);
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
    fn shared_trail_includes_citation_only_facts_attendees_and_episodeless_verification() {
        let conn = fixture();
        let cal = episode(&conn, "calendar.event", "2026-01-01");
        let id = |extractor, value| {
            let uid = sighting(&conn, extractor, value, Some(cal));
            fact::get_fact_by_uid(&conn, &uid).unwrap().unwrap().id
        };
        let legacy = id("llm", "legacy");
        conn.execute("DELETE FROM fact_observation WHERE fact_id=?1", [legacy])
            .unwrap();
        let verified = id("llm", "owner");
        fact::record_observation(&conn, verified, None, "verified", "user", None).unwrap();
        let attended = id("llm", "meeting");
        fact::record_observation(&conn, attended, Some(cal), "corroborated", "attendee", None)
            .unwrap();
        let derived = id("npmi", "derived");
        let other = id("unknown", "other");
        fact::record_observation(&conn, other, Some(cal), "corrected", "user", None).unwrap();
        for (id, origins, tier) in [
            (legacy, 1, Tier::Unverified),
            (verified, 1, Tier::Confirmed),
            (attended, 1, Tier::Confirmed),
            (derived, 0, Tier::Unverified),
            (other, 1, Tier::Unverified),
        ] {
            let support = trust::support_for(&conn, id).unwrap();
            assert_eq!((support.origins, support.tier), (origins, tier));
        }
        let r = report(&conn).unwrap();
        assert_eq!(r.all.episodes.one, 4);
        assert_eq!(r.all.episodes.zero, 1);
        assert_eq!(r.tiers.by_extractor["llm"].confirmed, 2);
        assert_eq!(r.tiers.by_extractor["aggregate"].unverified, 1);
        assert_eq!(r.tiers.by_extractor["other"].unverified, 1);
    }

    #[test]
    fn report_collapses_daily_sources_and_session_copies_in_both_sections() {
        let conn = fixture();
        for (source, at, value) in [
            ("bee.conversation", "2026-02-01", "daily"),
            ("bee.daily", "2026-02-01", "daily"),
            ("session.claude", "2026-02-01", "session"),
            ("session.hermes", "2026-02-02", "session"),
        ] {
            let ep = episode(&conn, source, at);
            conn.execute("UPDATE episode SET source_id='same' WHERE id=?1", [ep])
                .unwrap();
            sighting(&conn, "llm", value, Some(ep));
        }
        let r = report(&conn).unwrap();
        assert_eq!(r.all.episodes.two, 2);
        assert_eq!(r.all.kinds.one, 2);
        assert_eq!(r.all.total.other, 2);
        assert_eq!(r.tiers.total.unverified, 2);
    }

    #[test]
    fn conflicts_count_pairs_once_for_distinct_live_literals_and_nodes() {
        let conn = fixture();
        for node in ["hidden-a", "hidden-b"] {
            graph::upsert_node(&conn, &graph::Node::new(node, "org", node)).unwrap();
            fact::assert_fact(
                &conn,
                "widget",
                "works_at",
                Some(node),
                None,
                "hidden-statement",
                None,
                None,
                0.8,
                "llm",
            )
            .unwrap();
        }
        for (value, extractor) in [
            ("hidden-x", "llm"),
            ("hidden-y", "llm"),
            ("hidden-z", "manual"),
        ] {
            fact::assert_fact(
                &conn,
                "widget",
                "has_role",
                None,
                Some(value),
                "hidden-statement",
                None,
                None,
                0.8,
                extractor,
            )
            .unwrap();
            sighting(&conn, extractor, value, None); // uses is multi-valued
        }
        let tiers = report(&conn).unwrap().tiers;
        assert_eq!(
            (tiers.conflicts.same_tier, tiers.conflicts.different_tiers),
            (1, 1)
        );
        let json = serde_json::to_string(&tiers).unwrap();
        assert!(!json.contains("hidden-") && !json.contains("widget"));
        conn.execute(
            "UPDATE fact SET valid_to='2026-02-02' WHERE object_value='hidden-z'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE fact SET object_value='hidden-x' WHERE object_value='hidden-y'",
            [],
        )
        .unwrap();
        let conflicts = report(&conn).unwrap().tiers.conflicts;
        assert_eq!((conflicts.same_tier, conflicts.different_tiers), (1, 0));
    }

    #[test]
    fn promotion_history_uses_the_ladder_fallback_key() {
        let conn = fixture();
        let id = propose(&conn, "agent:fixture", "widget", None);
        fact::accept_candidate_opts(&conn, id, false, false).unwrap();
        conn.execute(
            "UPDATE fact_candidate SET payload=json_object('kind','fixture') WHERE id=?1",
            [id],
        )
        .unwrap();
        conn.execute("INSERT INTO class_ledger(proposer,predicate,rung) VALUES ('agent:fixture','(fixture)','sampled')", []).unwrap();
        let r = report(&conn).unwrap();
        assert_eq!(r.routes["undetermined"].total, 1);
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
        assert_eq!(r.tiers.top_predicates.len(), 15);
        assert_eq!(r.tiers.top_predicates[0].0, "relation_21");
        assert_eq!(r.tiers.top_predicates[0].1.confirmed, 2);
        assert_eq!(r.tiers.top_predicates[1].0, "relation_00");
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
