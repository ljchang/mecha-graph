//! Read-only ROR dry run. Only counters and fixed notes cross the report boundary.

use crate::{evidence, graph, Error, Result};
use rusqlite::Connection;
use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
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

#[derive(Default)]
struct Registry {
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
            let next = ids.len();
            let id = *ids.entry(record.id).or_insert(next);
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

    fn resolves(&self, registry: &Registry) -> bool {
        match self.ids.len() {
            0 => false,
            1 => true,
            _ => self.tie_breaks(registry).settled(),
        }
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

    fn settled(&self) -> bool {
        (self.exact.is_some() || self.root.is_some()) && !self.conflict()
    }
}

#[derive(Serialize)]
pub struct Report {
    pub org_nodes: OrgNodes,
    pub text_employers: TextEmployers,
    pub mail_domains: MailDomains,
    pub notes: &'static [&'static str],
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
    records: DomainMatches,
    has_works_at: bool,
    org_matches: bool,
}

fn people_with_mail(conn: &Connection, registry: &Registry) -> Result<HashMap<String, Person>> {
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
            registry.add_domain(domain, &mut person.records);
        }
    }
    Ok(people)
}

impl MailDomains {
    fn count(&mut self, person: Person, registry: &Registry) {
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
                if rules.settled() {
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
    has_domains: bool,
    agreeing: DomainMatches,
}

#[derive(Default)]
struct Orgs {
    nodes: HashMap<String, Org>,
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
                    if org.agreeing.resolves(registry) {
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
                            agreeing.resolves(registry)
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

/// Build the registry before pinning the read snapshot. One pass over live
/// facts keeps multiple emails and aliases from multiplying the fact counts.
pub fn report(conn: &Connection, path: &Path) -> Result<Report> {
    let registry = Registry::load(path)?;
    let tx = conn.unchecked_transaction()?;
    let mut orgs = Orgs::load(&tx, &registry)?;
    let mut people = people_with_mail(&tx, &registry)?;
    let mut employers = HashMap::<String, Vec<String>>::new();
    let mut stmt = tx.prepare(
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
    let text_employers = text_counts(employers, &orgs.name_counts, &registry, &people);
    let mut mail_domains = MailDomains::default();
    for person in people.into_values() {
        mail_domains.count(person, &registry);
    }
    Ok(Report {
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

#[cfg(test)]
mod tests {
    use super::*;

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
