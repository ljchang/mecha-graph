//! ROR identity and mail-domain affiliation. Only counters and fixed notes cross the report boundary.

use crate::{evidence, fact, graph, Error, Result};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

fn normalize(name: &str) -> String {
    let words = name
        .to_lowercase()
        .replace('&', " and ")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    words
        .strip_prefix("the ")
        .map(str::to_owned)
        .unwrap_or(words)
}

#[derive(Deserialize)]
struct Record {
    id: String,
    status: String,
    names: Vec<Name>,
    #[serde(default)]
    domains: Vec<String>,
    #[serde(default)]
    links: Vec<Link>,
    #[serde(default)]
    relationships: Vec<Relationship>,
}

#[derive(Deserialize)]
struct Name {
    value: String,
    types: Vec<String>,
}

#[derive(Deserialize)]
struct Link {
    r#type: String,
    value: String,
}

#[derive(Deserialize)]
struct Relationship {
    r#type: String,
    id: String,
}

type RecordId = usize;
type Candidates = HashSet<RecordId>;
const MAX_PARENT_DEPTH: usize = 32;

struct Identity {
    ror: String,
    display: Option<String>,
    /// Normalised. Never a match, but a node may be named by one.
    acronyms: Vec<String>,
}

#[derive(Default)]
struct Registry {
    records: Vec<Identity>,
    /// Records the dump gives any host. Without one, a mail domain can
    /// neither agree nor disagree with the record.
    with_host: HashSet<RecordId>,
    names: HashMap<String, Candidates>,
    // Only presence matters. Acronyms never contribute candidate ids.
    acronyms: HashSet<String>,
    hosts: HashMap<String, Vec<RecordId>>,
    descendants: HashMap<String, Vec<RecordId>>,
    parents: HashMap<RecordId, Vec<RecordId>>,
}

struct RegistryVisitor;

impl<'de> Visitor<'de> for RegistryVisitor {
    type Value = Registry;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an array of ROR records")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Registry, A::Error> {
        let mut registry = Registry::default();
        // Intern ids while streaming. Repeated records must still count once.
        let mut ids = HashMap::new();
        let mut parents = Vec::new();
        while let Some(record) = seq.next_element::<Record>()? {
            if record.status != "active" {
                continue;
            }
            let id = *ids.entry(record.id.clone()).or_insert_with(|| {
                registry.records.push(Identity {
                    ror: record.id,
                    display: None,
                    acronyms: Vec::new(),
                });
                registry.records.len() - 1
            });
            let display = &mut registry.records[id].display;
            for name in &record.names {
                if name.value.trim().is_empty() {
                    continue;
                }
                if name.types.iter().any(|t| t == "ror_display") {
                    *display = Some(name.value.clone());
                    break;
                }
                if display.is_none() && name.types.iter().any(|t| t == "label") {
                    *display = Some(name.value.clone());
                }
            }
            for relationship in record.relationships {
                if relationship.r#type == "parent" {
                    parents.push((id, relationship.id));
                }
            }
            // A string the record types as an acronym anywhere is never a
            // name for it, even where the same string is also its display name.
            let names: Vec<(String, bool)> = record
                .names
                .iter()
                .map(|n| (normalize(&n.value), n.types.iter().any(|t| t == "acronym")))
                .filter(|(key, _)| !key.is_empty())
                .collect();
            let acronyms: HashSet<&str> = names
                .iter()
                .filter(|(_, acronym)| *acronym)
                .map(|(key, _)| key.as_str())
                .collect();
            for name in &record.names {
                let key = normalize(&name.value);
                if key.is_empty() {
                    continue;
                }
                if acronyms.contains(key.as_str()) {
                    registry.records[id].acronyms.push(key.clone());
                    registry.acronyms.insert(key);
                } else if name
                    .types
                    .iter()
                    .any(|t| matches!(t.as_str(), "ror_display" | "label" | "alias"))
                {
                    registry.names.entry(key).or_default().insert(id);
                }
            }
            let websites = record
                .links
                .into_iter()
                .filter(|l| l.r#type == "website")
                .map(|l| l.value);
            for url in record.domains.into_iter().chain(websites) {
                let host = evidence::url_host(&url);
                if !host.is_empty() {
                    for parent in evidence::host_suffixes(&host).skip(1) {
                        registry
                            .descendants
                            .entry(parent.to_owned())
                            .or_default()
                            .push(id);
                    }
                    registry.hosts.entry(host).or_default().push(id);
                    registry.with_host.insert(id);
                }
            }
        }
        // A parent may appear later in the dump. Only active ids were interned.
        for (child, parent) in parents {
            if let Some(&id) = ids.get(&parent) {
                registry.parents.entry(child).or_default().push(id);
            }
        }
        Ok(registry)
    }
}

#[derive(Default)]
struct NameMatch {
    ids: Candidates,
    acronym: bool,
}

impl Registry {
    fn load(path: &Path) -> Result<Self> {
        let file = File::open(path)
            .map_err(|e| Error::Other(format!("cannot open ROR dump {}: {e}", path.display())))?;
        let mut de = serde_json::Deserializer::from_reader(BufReader::new(file));
        // A serde type error can quote the input. Retain the location only.
        let invalid = |e: serde_json::Error| {
            Error::Parse(format!(
                "invalid ROR dump {} at line {}, column {}",
                path.display(),
                e.line(),
                e.column()
            ))
        };
        let registry = de.deserialize_seq(RegistryVisitor).map_err(invalid)?;
        de.end().map_err(invalid)?;
        Ok(registry)
    }

    fn lookup<'a>(&self, normalized: impl IntoIterator<Item = &'a str>) -> NameMatch {
        let mut hits = NameMatch::default();
        for name in normalized {
            hits.acronym |= self.acronyms.contains(name);
            if let Some(ids) = self.names.get(name) {
                hits.ids.extend(ids);
            }
        }
        hits
    }

    fn add_domain(&self, domain: &str, records: &mut DomainMatches) {
        let domain = domain.to_ascii_lowercase();
        for host in evidence::host_suffixes(&domain) {
            if let Some(matches) = self.hosts.get(host) {
                records.ids.extend(matches);
                if host == domain {
                    records.exact.extend(matches);
                }
            }
        }
        // Look up descendants of the full mail domain only. Consulting a
        // parent's descendants here would incorrectly include sibling hosts.
        if let Some(matches) = self.descendants.get(&domain) {
            records.ids.extend(matches);
        }
    }

    fn ancestors_including_self(&self, id: RecordId) -> Candidates {
        // Breadth first so the first visit uses the shortest path to each parent.
        let mut seen = Candidates::from([id]);
        let mut queue = VecDeque::from([(id, 0)]);
        while let Some((child, depth)) = queue.pop_front() {
            if depth == MAX_PARENT_DEPTH {
                break;
            }
            if let Some(parents) = self.parents.get(&child) {
                for &parent in parents {
                    if seen.insert(parent) {
                        queue.push_back((parent, depth + 1));
                    }
                }
            }
        }
        seen
    }

    fn one_root(&self, ids: &Candidates) -> Option<RecordId> {
        let mut candidates = ids.iter();
        let mut common = self.ancestors_including_self(*candidates.next()?);
        common.retain(|id| ids.contains(id));
        for &id in candidates {
            let ancestors = self.ancestors_including_self(id);
            common.retain(|root| ancestors.contains(root));
            if common.is_empty() {
                return None;
            }
        }
        only(&common)
    }
}

fn only(ids: &Candidates) -> Option<RecordId> {
    if ids.len() == 1 {
        ids.iter().next().copied()
    } else {
        None
    }
}

#[derive(Default)]
struct DomainMatches {
    ids: Candidates,
    exact: Candidates,
}

enum Unsettled {
    NoMatch,
    Ambiguous,
    Conflict,
}

impl DomainMatches {
    fn add_agreeing(&mut self, names: &Candidates, mail: &Self) {
        self.ids.extend(names.intersection(&mail.ids));
        self.exact.extend(names.intersection(&mail.exact));
    }

    fn tie_breaks(&self, registry: &Registry) -> TieBreaks {
        TieBreaks {
            exact: only(&self.exact),
            root: registry.one_root(&self.ids),
        }
    }

    fn resolve(&self, registry: &Registry) -> std::result::Result<RecordId, Unsettled> {
        if self.ids.is_empty() {
            return Err(Unsettled::NoMatch);
        }
        if let Some(id) = only(&self.ids) {
            return Ok(id);
        }
        self.tie_breaks(registry).settled()
    }
}

struct TieBreaks {
    exact: Option<RecordId>,
    root: Option<RecordId>,
}

impl TieBreaks {
    fn conflict(&self) -> bool {
        matches!((self.exact, self.root), (Some(a), Some(b)) if a != b)
    }

    fn settled(&self) -> std::result::Result<RecordId, Unsettled> {
        if self.conflict() {
            Err(Unsettled::Conflict)
        } else {
            self.exact.or(self.root).ok_or(Unsettled::Ambiguous)
        }
    }
}

#[derive(Serialize)]
pub struct Report {
    pub org_nodes: OrgNodes,
    pub text_employers: TextEmployers,
    pub mail_domains: MailDomains,
    pub registry_records: usize,
    #[serde(flatten)]
    pub writes: Writes,
    pub notes: &'static [&'static str],
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Writes {
    WouldWrite(WriteCounts),
    Written(WriteCounts),
}

#[derive(Default, Serialize)]
pub struct WriteCounts {
    pub identifiers_added: usize,
    pub org_nodes_created: usize,
    pub affiliation_facts_written: usize,
    pub org_already_has_ror: usize,
    pub org_no_match: usize,
    pub org_acronym_only: usize,
    pub org_unresolved: usize,
    pub org_domain_disagrees: usize,
    pub ror_held_by_another_node: usize,
    pub affiliation_already_present: usize,
    pub affiliation_decided_before: usize,
    pub domain_no_match: usize,
    pub domain_unresolved: usize,
    pub domain_conflict: usize,
    pub ror_holder_not_org: usize,
    pub org_node_may_exist: usize,
    pub missing_display_name: usize,
}

#[derive(Default, Serialize)]
pub struct OrgNodes {
    pub total: usize,
    pub already_keyed: usize,
    pub unique: usize,
    pub ambiguous: usize,
    pub acronym_only: usize,
    pub none: usize,
    pub unique_with_people_domains: usize,
    pub unique_and_domain_agrees: usize,
    pub unique_and_domain_disagrees: usize,
    /// The matched record has no host in the dump, so nothing to compare.
    pub unique_and_record_has_no_host: usize,
    pub ambiguous_resolved_by_domain: usize,
    pub ambiguous_unresolved: usize,
}

#[derive(Default, Serialize)]
pub struct TextCount {
    pub facts: usize,
    pub distinct_strings: usize,
}

#[derive(Default, Serialize)]
pub struct TextEmployers {
    pub resolves_to_one_org_node: TextCount,
    pub resolves_to_several_org_nodes: TextCount,
    pub unique: TextCount,
    pub ambiguous: TextCount,
    pub acronym_only: TextCount,
    pub none: TextCount,
    pub subject_domain_agrees: usize,
}

#[derive(Default, Serialize)]
pub struct MailDomains {
    pub people: usize,
    pub names_one_record: usize,
    pub names_several_records: usize,
    pub several_one_exact_host: usize,
    pub several_one_root: usize,
    pub several_settled: usize,
    pub several_rules_conflict: usize,
    pub settled_has_works_at: usize,
    pub settled_no_works_at: usize,
    pub names_no_record: usize,
    pub has_works_at: usize,
    pub works_at_org_node_matches: usize,
    pub no_works_at: usize,
}

#[derive(Default)]
struct Person {
    // Keep the union for the original person-level report and works_at joins.
    records: DomainMatches,
    domains: HashSet<String>,
    settled: Candidates,
    has_works_at: bool,
    org_matches: bool,
}

fn people_with_mail(
    conn: &Connection,
    registry: &Registry,
    counts: &mut WriteCounts,
) -> Result<HashMap<String, Person>> {
    let mut people = HashMap::<String, Person>::new();
    let mut stmt = conn.prepare(
        "SELECT i.node_id, i.value FROM node_identifier i
         JOIN nodes n ON n.id=i.node_id
         WHERE i.kind='email' AND n.node_type='person'",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let email: String = row.get(1)?;
        if let Some(domain) = evidence::org_email_domain(&email) {
            let person = people.entry(row.get(0)?).or_default();
            if !person.domains.insert(domain.to_ascii_lowercase()) {
                continue;
            }
            let mut matches = DomainMatches::default();
            registry.add_domain(domain, &mut matches);
            match matches.resolve(registry) {
                Ok(id) => {
                    person.settled.insert(id);
                }
                Err(Unsettled::NoMatch) => counts.domain_no_match += 1,
                Err(Unsettled::Ambiguous) => counts.domain_unresolved += 1,
                Err(Unsettled::Conflict) => counts.domain_conflict += 1,
            }
            person.records.ids.extend(matches.ids);
            person.records.exact.extend(matches.exact);
        }
    }
    Ok(people)
}

impl MailDomains {
    fn count(&mut self, person: &Person, registry: &Registry) {
        self.people += 1;
        match person.records.ids.len() {
            0 => self.names_no_record += 1,
            1 => {
                self.names_one_record += 1;
                self.has_works_at += usize::from(person.has_works_at);
                self.no_works_at += usize::from(!person.has_works_at);
                self.works_at_org_node_matches += usize::from(person.org_matches);
            }
            _ => {
                self.names_several_records += 1;
                let rules = person.records.tie_breaks(registry);
                self.several_one_exact_host += usize::from(rules.exact.is_some());
                self.several_one_root += usize::from(rules.root.is_some());
                self.several_rules_conflict += usize::from(rules.conflict());
                if rules.settled().is_ok() {
                    self.several_settled += 1;
                    self.settled_has_works_at += usize::from(person.has_works_at);
                    self.settled_no_works_at += usize::from(!person.has_works_at);
                }
            }
        }
    }
}

#[derive(Default)]
struct Org {
    names: NameMatch,
    has_ror: bool,
    has_domains: bool,
    agreeing: DomainMatches,
}

impl Org {
    fn matched(&self, registry: &Registry) -> Option<RecordId> {
        only(&self.names.ids).or_else(|| self.agreeing.resolve(registry).ok())
    }
}

#[derive(Default)]
struct Orgs {
    // Stable order when several unkeyed nodes would claim the same ROR id.
    nodes: BTreeMap<String, Org>,
    // Each node contributes at most once per normalized name.
    name_counts: HashMap<String, usize>,
    keyed: usize,
}

impl Orgs {
    fn load(conn: &Connection, registry: &Registry) -> Result<Self> {
        let mut orgs = Self::default();
        let mut stmt = conn.prepare(
            "SELECT id, name, EXISTS (
                 SELECT 1 FROM node_identifier WHERE node_id=n.id AND kind IN ('url','ror')
             ) FROM nodes n WHERE node_type='org'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let name: String = row.get(1)?;
            orgs.keyed += usize::from(row.get::<_, bool>(2)?);
            let aliases = graph::load_aliases(conn, &id)?;
            let keys: HashSet<_> = aliases
                .iter()
                .chain([&name])
                .map(|n| normalize(n))
                .filter(|n| !n.is_empty())
                .collect();
            let names = registry.lookup(keys.iter().map(String::as_str));
            orgs.nodes.insert(
                id,
                Org {
                    names,
                    ..Default::default()
                },
            );
            for key in keys {
                *orgs.name_counts.entry(key).or_default() += 1;
            }
        }
        Ok(orgs)
    }

    fn counts(&self, registry: &Registry) -> OrgNodes {
        let mut c = OrgNodes {
            total: self.nodes.len(),
            already_keyed: self.keyed,
            ..Default::default()
        };
        for org in self.nodes.values() {
            match org.names.ids.len() {
                0 if org.names.acronym => c.acronym_only += 1,
                0 => c.none += 1,
                1 => {
                    c.unique += 1;
                    if org.has_domains {
                        c.unique_with_people_domains += 1;
                        if !org.agreeing.ids.is_empty() {
                            c.unique_and_domain_agrees += 1;
                        } else if org
                            .names
                            .ids
                            .iter()
                            .all(|id| registry.with_host.contains(id))
                        {
                            c.unique_and_domain_disagrees += 1;
                        } else {
                            c.unique_and_record_has_no_host += 1;
                        }
                    }
                }
                _ => {
                    c.ambiguous += 1;
                    if org.matched(registry).is_some() {
                        c.ambiguous_resolved_by_domain += 1;
                    } else {
                        c.ambiguous_unresolved += 1;
                    }
                }
            }
        }
        c
    }
}

fn text_counts(
    employers: HashMap<String, Vec<String>>,
    node_counts: &HashMap<String, usize>,
    registry: &Registry,
    people: &HashMap<String, Person>,
) -> TextEmployers {
    let mut c = TextEmployers::default();
    for (name, subjects) in employers {
        let count = match node_counts.get(&name) {
            Some(1) => &mut c.resolves_to_one_org_node,
            Some(_) => &mut c.resolves_to_several_org_nodes,
            None => {
                let hits = registry.lookup([name.as_str()]);
                if !hits.ids.is_empty() {
                    c.subject_domain_agrees += subjects
                        .iter()
                        .filter_map(|id| people.get(id))
                        .filter(|p| {
                            let mut agreeing = DomainMatches::default();
                            agreeing.add_agreeing(&hits.ids, &p.records);
                            agreeing.resolve(registry).is_ok()
                        })
                        .count();
                }
                match hits.ids.len() {
                    0 if hits.acronym => &mut c.acronym_only,
                    0 => &mut c.none,
                    1 => &mut c.unique,
                    _ => &mut c.ambiguous,
                }
            }
        };
        count.facts += subjects.len();
        count.distinct_strings += 1;
    }
    c
}

/// Private graph ids stay here. Only the counts can be serialized.
#[derive(Default)]
struct Plan {
    new_orgs: Vec<graph::Node>,
    identifiers: Vec<(RecordId, String)>,
    affiliations: Vec<(String, String)>,
}

impl Plan {
    fn build(
        conn: &Connection,
        registry: &Registry,
        orgs: &mut Orgs,
        people: &HashMap<String, Person>,
        counts: &mut WriteCounts,
    ) -> Result<Self> {
        let mut plan = Self::default();
        // Reserve every existing key first, even on a non-org (None). Never
        // move a key or use a non-organisation as the object of a fact.
        let mut holders = HashMap::new();
        let mut stmt =
            conn.prepare("SELECT value, node_id FROM node_identifier WHERE kind='ror'")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let ror: String = row.get(0)?;
            let node: String = row.get(1)?;
            let holder = orgs.nodes.get_mut(&node).map(|org| {
                org.has_ror = true;
                node
            });
            holders.insert(ror, holder);
        }
        // Every record an existing org node's names could mean. A holder is
        // looked up first, so this only stops a second node being created
        // for a record some node may already be, keyed or not.
        let mut may_exist = Candidates::new();
        for (node, org) in &orgs.nodes {
            may_exist.extend(&org.names.ids);
            if org.has_ror {
                counts.org_already_has_ror += 1;
                continue;
            }
            let Some(id) = org.matched(registry) else {
                if !org.names.ids.is_empty() {
                    counts.org_unresolved += 1;
                } else if org.names.acronym {
                    counts.org_acronym_only += 1;
                } else {
                    counts.org_no_match += 1;
                }
                continue;
            };
            // The one piece of evidence against a unique name: the node's
            // own people write from hosts the record does not have.
            if org.has_domains && org.agreeing.ids.is_empty() && registry.with_host.contains(&id) {
                counts.org_domain_disagrees += 1;
                continue;
            }
            let ror = &registry.records[id].ror;
            if holders.contains_key(ror) {
                counts.ror_held_by_another_node += 1;
                continue;
            }
            holders.insert(ror.clone(), Some(node.clone()));
            plan.identifiers.push((id, node.clone()));
        }

        // A live positive wins over any history. Only a pair with no rows
        // (MAX is NULL) can get a new assertion.
        let mut affiliation = conn.prepare(
            "SELECT MAX(polarity='positive' AND valid_to IS NULL AND invalidated_at IS NULL)
             FROM fact WHERE subject_id=?1 AND predicate='affiliated_with' AND object_id=?2",
        )?;
        for (subject, person) in people {
            let mut targets = HashSet::new();
            for &id in &person.settled {
                let record = &registry.records[id];
                let target = match holders.get(&record.ror) {
                    Some(Some(node)) => node.clone(),
                    Some(None) => {
                        counts.ror_holder_not_org += 1;
                        continue;
                    }
                    None if may_exist.contains(&id) => {
                        counts.org_node_may_exist += 1;
                        continue;
                    }
                    None => {
                        let Some(name) = &record.display else {
                            counts.missing_display_name += 1;
                            continue;
                        };
                        // A node can carry this name without the name
                        // reaching the record (an acronym is never a match).
                        if std::iter::once(normalize(name))
                            .chain(record.acronyms.iter().cloned())
                            .any(|key| orgs.name_counts.contains_key(&key))
                        {
                            counts.org_node_may_exist += 1;
                            continue;
                        }
                        // A distinct ROR id can legitimately share a display name.
                        let node_id = format!("org-{}", uuid::Uuid::new_v4());
                        let mut node = graph::Node::new(&node_id, "org", name);
                        node.source = "ror".into();
                        plan.new_orgs.push(node);
                        plan.identifiers.push((id, node_id.clone()));
                        holders.insert(record.ror.clone(), Some(node_id.clone()));
                        node_id
                    }
                };
                targets.insert(target);
            }
            for target in targets {
                let live: Option<bool> = affiliation.query_row([subject, &target], |r| r.get(0))?;
                match live {
                    Some(true) => counts.affiliation_already_present += 1,
                    Some(false) => counts.affiliation_decided_before += 1,
                    None => plan.affiliations.push((subject.clone(), target)),
                }
            }
        }
        // Predicate aliases take precedence even over a registered name.
        // Never let a local alias route mail evidence to works_at.
        if !plan.affiliations.is_empty()
            && fact::normalize_readonly(conn, "affiliated_with")? != "affiliated_with"
        {
            return Err(Error::Other(
                "affiliated_with is an alias for a different predicate".into(),
            ));
        }
        counts.identifiers_added = plan.identifiers.len();
        counts.org_nodes_created = plan.new_orgs.len();
        counts.affiliation_facts_written = plan.affiliations.len();
        Ok(plan)
    }

    fn write(self, conn: &Connection, registry: &Registry) -> Result<()> {
        for node in self.new_orgs {
            graph::upsert_node(conn, &node)?;
        }
        // A conflict here would contradict the snapshot. Fail the entire
        // transaction instead of silently ignoring an insertion.
        let mut insert = conn.prepare(
            "INSERT INTO node_identifier (kind, value, node_id, source) VALUES ('ror', ?1, ?2, 'ror')",
        )?;
        for (id, node) in self.identifiers {
            insert.execute([&registry.records[id].ror, &node])?;
        }
        let mut names =
            conn.prepare("SELECT p.name, o.name FROM nodes p, nodes o WHERE p.id=?1 AND o.id=?2")?;
        for (subject, target) in self.affiliations {
            let (person, org): (String, String) =
                names.query_row([&subject, &target], |r| Ok((r.get(0)?, r.get(1)?)))?;
            fact::assert_fact(
                conn,
                &subject,
                "affiliated_with",
                Some(&target),
                None,
                &format!("{person} has an email address at {org}"),
                None,
                None,
                1.0,
                "maildomain",
            )?;
        }
        Ok(())
    }
}

pub fn report(conn: &Connection, path: &Path) -> Result<Report> {
    run(conn, path, false)
}

pub fn apply(conn: &Connection, path: &Path) -> Result<Report> {
    run(conn, path, true)
}

/// Load the dump before acquiring a snapshot or reserving the writer.
fn run(conn: &Connection, path: &Path, apply: bool) -> Result<Report> {
    let registry = Registry::load(path)?;
    let behavior = if apply {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    };
    let tx = Transaction::new_unchecked(conn, behavior)?;
    let mut counts = WriteCounts::default();
    let mut orgs = Orgs::load(&tx, &registry)?;
    let mut people = people_with_mail(&tx, &registry, &mut counts)?;
    let text_employers = employment(&tx, &registry, &mut orgs, &mut people)?;
    let mut mail_domains = MailDomains::default();
    for person in people.values() {
        mail_domains.count(person, &registry);
    }
    let plan = Plan::build(&tx, &registry, &mut orgs, &people, &mut counts)?;
    let writes = if apply {
        plan.write(&tx, &registry)?;
        tx.commit()?;
        Writes::Written(counts)
    } else {
        Writes::WouldWrite(counts)
    };
    Ok(Report {
        registry_records: registry.records.len(),
        writes,
        org_nodes: orgs.counts(&registry),
        text_employers,
        mail_domains,
        notes: &[
            "Matching is exact after normalisation.",
            "Acronyms never match.",
            "Only active records are used.",
            "A mail domain often agrees with a parent record and its children; the settled counts use exact host equality and the registry's parent links only.",
            "Counts only.",
        ],
    })
}

/// One pass over live employment keeps aliases and multiple emails from
/// multiplying the fact counts. Employment is only ever read here.
fn employment(
    conn: &Connection,
    registry: &Registry,
    orgs: &mut Orgs,
    people: &mut HashMap<String, Person>,
) -> Result<TextEmployers> {
    let mut employers = HashMap::<String, Vec<String>>::new();
    let mut stmt = conn.prepare(
        "SELECT f.subject_id, f.object_id, f.object_value FROM fact_current f
         JOIN nodes n ON n.id=f.subject_id AND n.node_type='person'
         WHERE f.predicate='works_at'",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let subject: String = row.get(0)?;
        let object: Option<String> = row.get(1)?;
        if let Some(p) = people.get_mut(&subject) {
            p.has_works_at = true;
            if let Some(org) = object.as_ref().and_then(|id| orgs.nodes.get_mut(id)) {
                org.has_domains = true;
                org.agreeing.add_agreeing(&org.names.ids, &p.records);
                p.org_matches |= org.names.ids.len() == 1 && org.names.ids == p.records.ids;
            }
        }
        if object.is_none() {
            if let Some(value) = row.get::<_, Option<String>>(2)? {
                employers
                    .entry(normalize(&value))
                    .or_default()
                    .push(subject);
            }
        }
    }
    Ok(text_counts(employers, &orgs.name_counts, registry, people))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db, trust};
    use tempfile::NamedTempFile;

    fn fixture() -> (Connection, NamedTempFile) {
        let file = NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            r#"[
          {"id":"ror-a","status":"active","names":[
            {"value":"Shared Grove","types":["alias"]},
            {"value":"Quartz Grove","types":["ror_display"]},
            {"value":"QGX","types":["acronym"]}],
           "domains":["quartz.example.edu","tree.example.edu","unit.leaf.example.edu"]},
          {"id":"ror-b","status":"active","names":[
            {"value":"Indigo Grove","types":["ror_display"]},
            {"value":"Shared Grove","types":["alias"]}],
           "domains":["indigo.example.edu","tree.example.edu","leaf.example.edu"],
           "relationships":[{"type":"parent","id":"ror-a"}]},
          {"id":"ror-a","status":"active","names":[]},
          {"id":"old","status":"inactive","names":[{"value":"Quartz Grove","types":["label"]}]}
        ]"#,
        )
        .unwrap();
        (db::open_memory().unwrap(), file)
    }

    fn org(conn: &Connection, id: &str, name: &str) {
        graph::upsert_node(conn, &graph::Node::new(id, "org", name)).unwrap();
    }

    fn person(conn: &Connection, domains: &[&str]) {
        graph::upsert_node(conn, &graph::Node::new("p", "person", "Fixture Quill")).unwrap();
        for (i, domain) in domains.iter().enumerate() {
            let email = format!("quill{i}@{domain}.example.edu");
            graph::upsert_identifier(conn, "email", &email, "p", "fixture").unwrap();
        }
    }

    #[test]
    fn dry_run_previews_the_same_changes_without_writing() {
        let (conn, file) = fixture();
        org(&conn, "o", "Quartz Grove");
        person(&conn, &["quartz", "indigo"]);
        let before = conn.total_changes();
        let preview = serde_json::to_value(report(&conn, file.path()).unwrap()).unwrap();
        assert_eq!(conn.total_changes(), before);
        assert_eq!(preview["registry_records"], 2);
        assert_eq!(preview["would_write"]["identifiers_added"], 2);
        assert_eq!(preview["would_write"]["org_nodes_created"], 1);
        assert_eq!(preview["would_write"]["affiliation_facts_written"], 2);
        let written = serde_json::to_value(apply(&conn, file.path()).unwrap()).unwrap();
        assert_eq!(preview["would_write"], written["written"]);
    }

    #[test]
    fn unique_alias_keys_even_a_url_keyed_org() {
        let (conn, file) = fixture();
        org(&conn, "o", "Fixture Institute");
        graph::add_alias(&conn, "o", "The Quartz-Grove", "fixture").unwrap();
        graph::upsert_identifier(&conn, "url", "quartz.example.edu", "o", "fixture").unwrap();
        apply(&conn, file.path()).unwrap();
        let source: String = conn.query_row(
            "SELECT source FROM node_identifier WHERE kind='ror' AND node_id='o' AND value='ror-a'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(source, "ror");
    }

    #[test]
    fn unresolved_and_acronym_only_names_stay_unkeyed() {
        let (conn, file) = fixture();
        org(&conn, "o", "Shared Grove");
        org(&conn, "a", "QGX");
        let before = conn.total_changes();
        let result = serde_json::to_value(apply(&conn, file.path()).unwrap()).unwrap();
        assert_eq!(conn.total_changes(), before);
        assert_eq!(result["written"]["identifiers_added"], 0);
        assert_eq!(result["written"]["org_acronym_only"], 1);
        assert_eq!(result["written"]["org_unresolved"], 1);
        assert_eq!(result["org_nodes"]["acronym_only"], 1);
        assert_eq!(result["org_nodes"]["ambiguous_unresolved"], 1);
    }

    /// A node keyed to another record can still share this record's name.
    #[test]
    fn settled_domain_does_not_duplicate_an_org_keyed_to_another_record() {
        let (conn, file) = fixture();
        org(&conn, "o", "Shared Grove");
        graph::upsert_identifier(&conn, "ror", "ror-b", "o", "fixture").unwrap();
        person(&conn, &["quartz"]);
        let before = conn.total_changes();
        let result = serde_json::to_value(apply(&conn, file.path()).unwrap()).unwrap();
        let counts = &result["written"];
        assert_eq!(counts["org_nodes_created"], 0);
        assert_eq!(counts["affiliation_facts_written"], 0);
        assert_eq!(counts["org_node_may_exist"], 1);
        assert_eq!(conn.total_changes(), before);
    }

    /// An acronym is never a match, so the node stays unkeyed; it may still
    /// be the organisation, and a second node must not appear beside it.
    #[test]
    fn settled_domain_does_not_duplicate_an_org_named_by_the_acronym() {
        let (conn, file) = fixture();
        org(&conn, "a", "QGX");
        person(&conn, &["quartz"]);
        let before = conn.total_changes();
        let result = serde_json::to_value(apply(&conn, file.path()).unwrap()).unwrap();
        let counts = &result["written"];
        assert_eq!(counts["org_acronym_only"], 1);
        assert_eq!(counts["org_nodes_created"], 0);
        assert_eq!(counts["affiliation_facts_written"], 0);
        assert_eq!(counts["org_node_may_exist"], 1);
        assert_eq!(conn.total_changes(), before);
    }

    /// A unique name is not enough when the node's own people write from
    /// hosts the record does not have.
    #[test]
    fn a_unique_name_the_mail_domains_contradict_is_not_keyed() {
        let (conn, file) = fixture();
        org(&conn, "o", "Indigo Grove");
        person(&conn, &["quartz"]);
        fact::assert_fact(
            &conn,
            "p",
            "works_at",
            Some("o"),
            None,
            "Fixture Quill works at Indigo Grove",
            None,
            None,
            1.0,
            "manual",
        )
        .unwrap();
        let result = serde_json::to_value(apply(&conn, file.path()).unwrap()).unwrap();
        let counts = &result["written"];
        assert_eq!(counts["org_domain_disagrees"], 1);
        assert!(graph::get_node_by_identifier(&conn, "ror", "ror-b")
            .unwrap()
            .is_none());
    }

    #[test]
    fn settled_domain_does_not_duplicate_an_unresolved_org() {
        let (conn, file) = fixture();
        org(&conn, "o", "Shared Grove");
        person(&conn, &["quartz"]);
        let before = conn.total_changes();
        let result = serde_json::to_value(apply(&conn, file.path()).unwrap()).unwrap();
        let counts = &result["written"];
        assert_eq!(counts["org_nodes_created"], 0);
        assert_eq!(counts["identifiers_added"], 0);
        assert_eq!(counts["affiliation_facts_written"], 0);
        assert_eq!(counts["org_node_may_exist"], 1);
        assert_eq!(conn.total_changes(), before);
    }

    #[test]
    fn existing_ror_is_never_replaced_or_taken() {
        let (conn, file) = fixture();
        org(&conn, "holder", "Indigo Grove");
        org(&conn, "other", "Quartz Grove");
        graph::upsert_identifier(&conn, "ror", "ror-a", "holder", "fixture").unwrap();
        let before = conn.total_changes();
        let result = serde_json::to_value(apply(&conn, file.path()).unwrap()).unwrap();
        assert_eq!(conn.total_changes(), before);
        assert_eq!(result["written"]["ror_held_by_another_node"], 1);
        assert_eq!(result["written"]["org_already_has_ror"], 1);
    }

    #[test]
    fn settled_domain_creates_a_confirmed_affiliation_per_distinct_org() {
        let (conn, file) = fixture();
        person(&conn, &["tree", "quartz", "indigo", "indigo"]);
        apply(&conn, file.path()).unwrap();
        let affiliations =
            fact::facts_for_node(&conn, "p", 10, crate::trust::Quotes::Omit).unwrap();
        assert_eq!(affiliations.len(), 2);
        for (id, name) in [("ror-a", "Quartz Grove"), ("ror-b", "Indigo Grove")] {
            let node = graph::get_node_by_identifier(&conn, "ror", id)
                .unwrap()
                .unwrap();
            assert_eq!(node.node_type, "org");
            assert_eq!(node.name, name);
            let f = affiliations
                .iter()
                .find(|f| f.object_id.as_ref() == Some(&node.id))
                .unwrap();
            assert_eq!(f.predicate, "affiliated_with");
            assert_eq!(f.extractor.as_deref(), Some("maildomain"));
            assert_eq!(
                f.statement,
                format!("Fixture Quill has an email address at {name}")
            );
            assert_eq!(
                trust::support_for(&conn, f.id).unwrap().tier,
                trust::Tier::Confirmed
            );
        }
    }

    #[test]
    fn root_settles_an_ambiguous_org_without_corroborating_employment() {
        let (conn, file) = fixture();
        person(&conn, &["tree"]);
        org(&conn, "o", "Shared Grove");
        let uid = fact::assert_fact(
            &conn,
            "p",
            "works_at",
            Some("o"),
            None,
            "fixture",
            None,
            None,
            0.7,
            "fixture",
        )
        .unwrap();
        let employment =
            || serde_json::to_value(fact::get_fact_by_uid(&conn, &uid).unwrap()).unwrap();
        let before = employment();
        apply(&conn, file.path()).unwrap();
        assert_eq!(employment(), before);
        assert_eq!(
            graph::get_node_by_identifier(&conn, "ror", "ror-a")
                .unwrap()
                .unwrap()
                .id,
            "o"
        );
        assert_eq!(
            fact::facts_for_node(&conn, "o", 10, crate::trust::Quotes::Omit)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn conflicting_exact_host_and_root_write_nothing() {
        let (conn, file) = fixture();
        person(&conn, &["leaf"]);
        let before = conn.total_changes();
        let result = serde_json::to_value(apply(&conn, file.path()).unwrap()).unwrap();
        assert_eq!(conn.total_changes(), before);
        assert_eq!(result["written"]["domain_conflict"], 1);
    }

    #[test]
    fn repeat_apply_does_not_even_add_an_observation() {
        let (conn, file) = fixture();
        person(&conn, &["quartz"]);
        apply(&conn, file.path()).unwrap();
        let before = conn.total_changes();
        let result = serde_json::to_value(apply(&conn, file.path()).unwrap()).unwrap();
        assert_eq!(conn.total_changes(), before);
        let counts = &result["written"];
        assert_eq!(counts["identifiers_added"], 0);
        assert_eq!(counts["org_nodes_created"], 0);
        assert_eq!(counts["affiliation_facts_written"], 0);
        assert_eq!(counts["affiliation_already_present"], 1);
        assert_eq!(counts["org_already_has_ror"], 1);
    }

    fn deny_affiliation(conn: &Connection, org: &str) {
        fact::assert_negative_fact(
            conn,
            "p",
            "affiliated_with",
            Some(org),
            None,
            "Fixture Quill has no address there",
            None,
            1.0,
            "manual",
        )
        .unwrap();
    }

    #[test]
    fn repeat_apply_respects_a_rejected_affiliation() {
        let (conn, file) = fixture();
        person(&conn, &["quartz"]);
        apply(&conn, file.path()).unwrap();
        let affiliation =
            &fact::facts_for_node(&conn, "p", 1, crate::trust::Quotes::Omit).unwrap()[0];
        fact::invalidate_never_true(&conn, &affiliation.uid).unwrap();
        deny_affiliation(&conn, affiliation.object_id.as_deref().unwrap());
        assert_affiliation_decided_before(&conn, file.path());
    }

    #[test]
    fn a_negative_affiliation_alone_blocks_the_first_apply() {
        let (conn, file) = fixture();
        person(&conn, &["quartz"]);
        org(&conn, "o", "Quartz Grove");
        graph::upsert_identifier(&conn, "ror", "ror-a", "o", "fixture").unwrap();
        deny_affiliation(&conn, "o");
        assert_affiliation_decided_before(&conn, file.path());
    }

    #[test]
    fn repeat_apply_respects_a_closed_affiliation() {
        let (conn, file) = fixture();
        person(&conn, &["quartz"]);
        apply(&conn, file.path()).unwrap();
        let affiliation =
            &fact::facts_for_node(&conn, "p", 1, crate::trust::Quotes::Omit).unwrap()[0];
        fact::close_valid_time(&conn, &affiliation.uid, None).unwrap();
        assert_affiliation_decided_before(&conn, file.path());
    }

    fn assert_affiliation_decided_before(conn: &Connection, path: &Path) {
        let before = conn.total_changes();
        let result = serde_json::to_value(apply(conn, path).unwrap()).unwrap();
        let counts = &result["written"];
        assert_eq!(counts["affiliation_facts_written"], 0);
        assert_eq!(counts["affiliation_decided_before"], 1);
        assert_eq!(counts["affiliation_already_present"], 0);
        assert_eq!(conn.total_changes(), before);
    }

    #[test]
    fn a_predicate_alias_cannot_turn_an_affiliation_into_employment() {
        let (conn, file) = fixture();
        person(&conn, &["quartz"]);
        org(&conn, "o", "Quartz Grove");
        fact::assert_fact(
            &conn,
            "p",
            "works_at",
            Some("o"),
            None,
            "fixture",
            None,
            None,
            0.7,
            "fixture",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO predicate_alias VALUES ('affiliated_with', 'works_at')",
            [],
        )
        .unwrap();
        let before = conn.total_changes();
        assert!(apply(&conn, file.path()).is_err());
        assert_eq!(conn.total_changes(), before);
    }

    #[test]
    fn a_unique_exact_host_survives_an_independent_domain_conflict() {
        let (conn, file) = fixture();
        std::fs::write(
            file.path(),
            r#"[
            {"id":"r1","status":"active","domains":["example.edu"],
                "names":[{"value":"Fixture Grove","types":["ror_display"]}]},
            {"id":"r2","status":"active","domains":["unit.example.edu"],
                "names":[{"value":"Fixture Vale","types":["ror_display"]}]},
            {"id":"r3","status":"active","domains":["leaf.example.edu"],
                "names":[{"value":"Fixture Leaf","types":["ror_display"]}],
                "relationships":[{"type":"parent","id":"r1"}]}
        ]"#,
        )
        .unwrap();
        person(&conn, &["unit", "leaf"]);
        let result = serde_json::to_value(apply(&conn, file.path()).unwrap()).unwrap();
        assert_eq!(result["written"]["domain_conflict"], 1);
        assert_eq!(result["written"]["affiliation_facts_written"], 1);
        let org = graph::get_node_by_identifier(&conn, "ror", "r2")
            .unwrap()
            .unwrap();
        let facts = fact::facts_for_node(&conn, "p", 10, crate::trust::Quotes::Omit).unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].object_id.as_ref(), Some(&org.id));
    }

    #[test]
    fn fact_failure_rolls_back_nodes_and_identifiers() {
        let (conn, file) = fixture();
        org(&conn, "o", "Quartz Grove");
        person(&conn, &["indigo"]);
        conn.execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON fact BEGIN
            SELECT RAISE(ABORT, 'fixture'); END;",
        )
        .unwrap();
        assert!(apply(&conn, file.path()).is_err());
        assert_eq!(graph::get_nodes_by_type(&conn, "org", 10).unwrap().len(), 1);
        for id in ["ror-a", "ror-b"] {
            assert!(graph::get_node_by_identifier(&conn, "ror", id)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn normalizes_only_case_ampersands_separators_and_one_article() {
        for (raw, expected) in [
            ("  THE...WestFIELD,  Lab! ", "westfield lab"),
            ("The The Institute", "the institute"),
            ("R&D / Lab-42", "r and d lab 42"),
            ("  ÉCOLE & Ångström 東京 ", "école and ångström 東京"),
            ("Theatre of Labs", "theatre of labs"),
            ("The", "the"),
            ("!?", ""),
        ] {
            assert_eq!(normalize(raw), expected);
        }
    }

    #[test]
    fn streams_active_records_and_matches_whole_labels_in_both_directions() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), r#"[
            {"id":"hidden-key","status":"active","unknown":{"nested":[1,2]},
             "names":[{"value":"The Westfield","types":["ror_display","label"],"lang":"en"},
                      {"value":"Hidden Lab","types":["alias"]},
                      {"value":"HWX","types":["acronym"]}],
             "domains":["Westfield.test"],
             "links":[{"type":"website","value":"https://WWW.unit.hidden-lab.test:443/about"},
                      {"type":"other","value":"https://other.test"}]},
            {"id":"hidden-key","status":"active","names":[{"value":"Westfield","types":["label"]}]},
            {"id":"hidden-past","status":"inactive","domains":["past.test"],
             "names":[{"value":"Westfield","types":["label"]},{"value":"Hidden Studio","types":["alias"]}]}
        ]"#).unwrap();
        let registry = Registry::load(file.path()).unwrap();
        let hits = registry.lookup(["westfield", "hidden lab", "hwx"]);
        assert_eq!(hits.ids.len(), 1);
        assert!(hits.acronym);
        assert!(registry.lookup(["hwx", "hidden studio"]).ids.is_empty());
        for domain in [
            "westfield.test",
            "team.WESTFIELD.test",
            "hidden-lab.test",
            "unit.hidden-lab.test",
        ] {
            let mut records = DomainMatches::default();
            registry.add_domain(domain, &mut records);
            assert_eq!(records.ids, hits.ids);
            assert_eq!(
                records.exact == hits.ids,
                matches!(domain, "westfield.test" | "unit.hidden-lab.test")
            );
        }
        let mut records = DomainMatches::default();
        for domain in [
            "other.test",
            "past.test",
            "otherwestfield.test",
            "team.hidden-lab.test",
        ] {
            registry.add_domain(domain, &mut records);
        }
        assert!(records.ids.is_empty());
    }

    #[test]
    fn walks_only_active_parents_and_requires_one_common_candidate_even_in_cycles() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            r#"[
            {"id":"hidden-leaf","status":"active","names":[],"relationships":[
                {"type":"parent","id":"hidden-branch","label":"private"},
                {"type":"parent","id":"hidden-old"},
                {"type":"parent","id":"hidden-absent"},
                {"type":"related","id":"hidden-other"}]},
            {"id":"hidden-old","status":"inactive","names":[],
             "relationships":[{"type":"parent","id":"hidden-other"}]},
            {"id":"hidden-branch","status":"active","names":[],"relationships":[
                {"type":"parent","id":"hidden-loop"},
                {"type":"parent","id":"hidden-root"}]},
            {"id":"hidden-loop","status":"active","names":[],
             "relationships":[{"type":"parent","id":"hidden-branch"}]},
            {"id":"hidden-root","status":"active","names":[],
             "relationships":[{"type":"child","id":"hidden-leaf"}]},
            {"id":"hidden-other","status":"active","names":[]},
            {"id":"hidden-sibling","status":"active","names":[],
             "relationships":[{"type":"parent","id":"hidden-root"}]}
        ]"#,
        )
        .unwrap();
        let registry = Registry::load(file.path()).unwrap();
        let [leaf, branch, cycle, root, other, sibling] = [0, 1, 2, 3, 4, 5];
        assert_eq!(
            registry.ancestors_including_self(leaf),
            Candidates::from([leaf, branch, cycle, root])
        );
        assert_eq!(
            registry.one_root(&Candidates::from([leaf, root])),
            Some(root)
        );
        assert_eq!(registry.one_root(&Candidates::from([branch, cycle])), None);
        assert_eq!(registry.one_root(&Candidates::from([leaf, sibling])), None);
        assert_eq!(
            registry.one_root(&Candidates::from([leaf, sibling, root])),
            Some(root)
        );
        assert_eq!(
            registry.one_root(&Candidates::from([leaf, root, other])),
            None
        );
    }

    #[test]
    fn parent_walk_stops_at_depth_limit() {
        let mut registry = Registry::default();
        for child in 0..=MAX_PARENT_DEPTH {
            registry.parents.insert(child, vec![child + 1]);
        }
        assert_eq!(
            registry.ancestors_including_self(0),
            (0..=MAX_PARENT_DEPTH).collect()
        );
    }

    #[test]
    fn missing_or_invalid_dump_reports_path_without_quoting_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing-or-invalid.json");
        let check_error = || {
            let error = Registry::load(&path).err().unwrap().to_string();
            assert!(error.contains(path.to_str().unwrap()));
            assert!(!error.contains("hidden-value"));
        };
        check_error();
        for invalid in [
            "",
            "{}",
            "[{",
            "[] trailing",
            r#"[{"names":"hidden-value"}]"#,
        ] {
            std::fs::write(&path, invalid).unwrap();
            check_error();
        }
    }
}
