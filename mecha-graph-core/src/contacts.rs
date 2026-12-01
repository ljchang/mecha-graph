//! The address book: nodes that hold an email identifier, found by what
//! someone starts typing into a recipient field.
//!
//! No new store. An email is already a deterministic identity key
//! (`node_identifier`, kind `email`, stored lowercased), so a contact is a
//! node holding one; ranking reuses the `person_interaction` rollup, so the
//! people the owner actually corresponds with come before the long tail of
//! one-off senders an mbox ingest leaves behind.
//!
//! Read-only, and deliberately narrow: names and addresses out, never a
//! fact, an episode or a note — a recipient box has no business carrying
//! the rest of the graph.

use crate::error::Result;
use rusqlite::{params, Connection};
use serde::Serialize;

/// The most a caller may ask for. A suggestion list longer than this is
/// not a suggestion list.
pub const MAX_LIMIT: usize = 50;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Contact {
    pub node_id: String,
    pub node_type: String,
    pub name: String,
    /// Normalized (lowercase), as the identifier table stores it.
    pub email: String,
    pub interaction_count: i64,
    pub last_email_at: Option<String>,
    pub last_seen_at: Option<String>,
}

/// Escape a user string for a `LIKE … ESCAPE '\'` pattern, so a typed `%`
/// or `_` is matched literally rather than as a wildcard.
fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The spellings of an address nobody writes to, as runs of local-part
/// segments: `no-reply` is `["no", "reply"]`, `noreply` is one segment.
const UNREPLYABLE: &[&[&str]] = &[
    &["noreply"],
    &["no", "reply"],
    &["donotreply"],
    &["do", "not", "reply"],
    &["mailerdaemon"],
    &["mailer", "daemon"],
    &["bounce"],
    &["bounces"],
];

/// An address nobody writes to. Filtered rather than ranked down: a
/// composer never wants one, and there are a great many of them.
///
/// Matched on whole segments of the local part (split at anything not a
/// letter or digit, trailing digits dropped per segment), never as a
/// substring of the squashed part: squashing first matched across the
/// boundaries it needed, and dropped `bruno.reply@` ("brunoreply" holds
/// "noreply") and `ramirez.bouncer@` with no other way to reach them (found
/// in review of #29).
fn is_unreplyable(email: &str) -> bool {
    let local = email.split('@').next().unwrap_or("").to_ascii_lowercase();
    let segs: Vec<&str> = local
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(|s| s.trim_end_matches(|c: char| c.is_ascii_digit()))
        .filter(|s| !s.is_empty())
        .collect();
    UNREPLYABLE
        .iter()
        .any(|term| segs.windows(term.len()).any(|w| w == *term))
}

/// Contacts whose name, alias or address starts with `query` — at the
/// start of the field or at the start of any word of a name or alias (after
/// a space or a hyphen, so `jane` finds Mary-Jane). An empty query matches
/// nothing (an address book is not dumped by asking for nothing). `limit`
/// counts **contacts**, clamped to `1..=MAX_LIMIT`, and each contributes every
/// address on file: the graph keeps no per-address recency, so any cap would
/// choose by alphabet and could withhold the address the owner writes to
/// (found in review of #29). Counting people is what keeps the second Kim
/// on the list.
///
/// Order: a contact whose address, name or alias *begins* with the query
/// first, then by how much the owner corresponds with them, then by recency;
/// within a contact, an address that begins with the query first.
///
/// Names are compared through `canonical_name` and `node_alias`, both stored
/// lowercased, against a lowercased query — SQLite's `LIKE` folds case for
/// ASCII only, so `n.name` would miss `Ólafur` typed as `ól`.
pub fn lookup(conn: &Connection, query: &str, limit: usize) -> Result<Vec<Contact>> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let limit = limit.clamp(1, MAX_LIMIT);
    let esc = like_escape(&q);
    let start = format!("{esc}%");
    let after_space = format!("% {esc}%");
    let after_hyphen = format!("%-{esc}%");

    // No LIMIT here, deliberately: the unreplyable filter runs in Rust, and a
    // SQL limit would cut before it — a prefix matching two hundred no-reply
    // senders and one real person would return nothing (found in review of
    // #29). The cost is honest, not hidden: the leading key is a correlated
    // EXISTS, so the plan is `USE TEMP B-TREE FOR ORDER BY` — every match is
    // sorted before the first row comes back, and the `break` below saves the
    // copying, not the sort. Measured on the owner's store, release build:
    // about 10 ms a call for a one-letter prefix.
    //
    // Every sort key but the last two is per node, so one contact's rows are
    // contiguous, which is what lets the loop count contacts.
    let mut stmt = conn.prepare(
        "SELECT n.id, n.node_type, n.name, i.value,
                COALESCE(pi.interaction_count, 0), pi.last_email_at, pi.last_seen_at
         FROM node_identifier i
         JOIN nodes n ON n.id = i.node_id
         LEFT JOIN person_interaction pi ON pi.node_id = n.id
         WHERE i.kind = 'email'
           -- Every condition is the CONTACT's, not this row's: a match on one
           -- address brings all of that person's addresses, or the one the
           -- owner writes to could be withheld (found in review of #29).
           AND (EXISTS (SELECT 1 FROM node_identifier m
                        WHERE m.node_id = n.id AND m.kind = 'email'
                          AND m.value LIKE ?1 ESCAPE '\\')
                OR n.canonical_name LIKE ?1 ESCAPE '\\'
                OR n.canonical_name LIKE ?2 ESCAPE '\\'
                OR n.canonical_name LIKE ?3 ESCAPE '\\'
                OR EXISTS (SELECT 1 FROM node_alias a
                           WHERE a.node_id = n.id
                             AND (a.alias LIKE ?1 ESCAPE '\\' OR a.alias LIKE ?2 ESCAPE '\\'
                                  OR a.alias LIKE ?3 ESCAPE '\\')))
         ORDER BY (n.canonical_name LIKE ?1 ESCAPE '\\'
                   OR EXISTS (SELECT 1 FROM node_alias a
                              WHERE a.node_id = n.id AND a.alias LIKE ?1 ESCAPE '\\')
                   OR EXISTS (SELECT 1 FROM node_identifier j
                              WHERE j.node_id = n.id AND j.kind = 'email'
                                AND j.value LIKE ?1 ESCAPE '\\')) DESC,
                  COALESCE(pi.interaction_count, 0) DESC,
                  COALESCE(pi.last_email_at, pi.last_seen_at, '') DESC,
                  n.canonical_name, n.id,
                  (i.value LIKE ?1 ESCAPE '\\') DESC, i.value",
    )?;
    let rows = stmt.query_map(params![start, after_space, after_hyphen], |r| {
        Ok(Contact {
            node_id: r.get(0)?,
            node_type: r.get(1)?,
            name: r.get(2)?,
            email: r.get(3)?,
            interaction_count: r.get(4)?,
            last_email_at: r.get(5)?,
            last_seen_at: r.get(6)?,
        })
    })?;
    let mut out: Vec<Contact> = Vec::new();
    let mut contacts = 0usize;
    for row in rows {
        let c = row?;
        if is_unreplyable(&c.email) {
            continue;
        }
        if out.last().is_none_or(|p| p.node_id != c.node_id) {
            if contacts == limit {
                break;
            }
            contacts += 1;
        }
        out.push(c);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::graph;

    fn person(conn: &Connection, email: &str, name: &str, interactions: i64) -> String {
        let node = graph::get_or_create_person(conn, Some(email), name, "test").unwrap();
        if interactions > 0 {
            conn.execute(
                "INSERT OR REPLACE INTO person_interaction (node_id, interaction_count, last_email_at)
                 VALUES (?1, ?2, '2026-11-01')",
                params![node.id, interactions],
            )
            .unwrap();
        }
        node.id
    }

    fn emails(v: &[Contact]) -> Vec<&str> {
        v.iter().map(|c| c.email.as_str()).collect()
    }

    #[test]
    fn matches_name_word_starts_and_address_starts() {
        let conn = db::open_memory().unwrap();
        person(&conn, "nadia.petrova@example.edu", "Nadia Petrova", 0);
        person(&conn, "okafor@example.org", "Tomas Okafor", 0);

        assert_eq!(
            emails(&lookup(&conn, "nad", 8).unwrap()),
            ["nadia.petrova@example.edu"]
        );
        // A later word in the name.
        assert_eq!(
            emails(&lookup(&conn, "petr", 8).unwrap()),
            ["nadia.petrova@example.edu"]
        );
        // The address, not the name.
        assert_eq!(
            emails(&lookup(&conn, "okaf", 8).unwrap()),
            ["okafor@example.org"]
        );
        // Case does not matter.
        assert_eq!(
            emails(&lookup(&conn, "TOMAS", 8).unwrap()),
            ["okafor@example.org"]
        );
        // The middle of a word is not a start.
        assert!(lookup(&conn, "etrov", 8).unwrap().is_empty());
    }

    #[test]
    fn empty_query_returns_nothing_rather_than_the_book() {
        let conn = db::open_memory().unwrap();
        person(&conn, "a@example.org", "Ana Lima", 3);
        assert!(lookup(&conn, "", 8).unwrap().is_empty());
        assert!(lookup(&conn, "   ", 8).unwrap().is_empty());
    }

    #[test]
    fn wildcards_in_the_query_are_literal() {
        let conn = db::open_memory().unwrap();
        person(&conn, "ana@example.org", "Ana Lima", 0);
        assert!(lookup(&conn, "%", 8).unwrap().is_empty());
        assert!(lookup(&conn, "_na", 8).unwrap().is_empty());
    }

    #[test]
    fn correspondents_rank_above_strangers() {
        let conn = db::open_memory().unwrap();
        person(&conn, "sam.rarely@example.org", "Sam Rarely", 1);
        person(&conn, "sam.often@example.org", "Sam Often", 40);
        person(&conn, "sam.never@example.org", "Sam Never", 0);
        assert_eq!(
            emails(&lookup(&conn, "sam", 8).unwrap()),
            [
                "sam.often@example.org",
                "sam.rarely@example.org",
                "sam.never@example.org"
            ]
        );
    }

    #[test]
    fn a_leading_match_beats_a_busier_later_word() {
        let conn = db::open_memory().unwrap();
        person(&conn, "jo.reyes@example.org", "Jo Reyes", 0);
        person(&conn, "mara@example.org", "Mara Jordan", 50);
        let got = lookup(&conn, "jo", 8).unwrap();
        assert_eq!(emails(&got), ["jo.reyes@example.org", "mara@example.org"]);
    }

    #[test]
    fn aliases_find_the_node() {
        let conn = db::open_memory().unwrap();
        let id = person(&conn, "w.ito@example.org", "Wendell Ito", 0);
        graph::add_alias(&conn, &id, "Wen Ito", "manual").unwrap();
        assert_eq!(
            emails(&lookup(&conn, "wen i", 8).unwrap()),
            ["w.ito@example.org"]
        );
    }

    #[test]
    fn unreplyable_addresses_are_dropped_and_do_not_starve_the_limit() {
        let conn = db::open_memory().unwrap();
        for i in 0..6 {
            person(
                &conn,
                &format!("no-reply{i}@shop.example"),
                &format!("Shop {i}"),
                99,
            );
        }
        person(&conn, "shopkeeper@example.org", "Shop Keeper", 0);
        let got = lookup(&conn, "shop", 2).unwrap();
        assert_eq!(emails(&got), ["shopkeeper@example.org"]);
        assert!(is_unreplyable("do_not_reply@x.example"));
        assert!(is_unreplyable("no-reply@x.example"));
        assert!(is_unreplyable("noreply7@x.example"));
        assert!(is_unreplyable("bounces+abc@x.example"));
        // Real people whose addresses merely contain a term are kept.
        for kept in [
            "bruno.reply@x.example",
            "arno.reply@x.example",
            "bob.ounce@x.example",
            "ramirez.bouncer@x.example",
            "mail.erdaemon@x.example",
        ] {
            assert!(!is_unreplyable(kept), "{kept}");
        }
        assert!(is_unreplyable("MAILER-DAEMON@x.example"));
        assert!(!is_unreplyable("replies@x.example"));
    }

    #[test]
    fn limit_is_clamped() {
        let conn = db::open_memory().unwrap();
        for i in 0..3 {
            person(
                &conn,
                &format!("kit{i}@example.org"),
                &format!("Kit {i}"),
                0,
            );
        }
        assert_eq!(lookup(&conn, "kit", 0).unwrap().len(), 1);
        assert_eq!(lookup(&conn, "kit", 2).unwrap().len(), 2);
    }

    #[test]
    fn a_crowd_of_no_reply_senders_cannot_hide_a_real_person() {
        let conn = db::open_memory().unwrap();
        for i in 0..200 {
            person(
                &conn,
                &format!("noreply{i}@nora-shop.example"),
                &format!("Nora Shop {i}"),
                0,
            );
        }
        person(&conn, "nora.vance@example.org", "Nora Vance", 0);
        assert_eq!(
            emails(&lookup(&conn, "nora", 8).unwrap()),
            ["nora.vance@example.org"]
        );
    }

    #[test]
    fn a_hyphen_starts_a_word() {
        let conn = db::open_memory().unwrap();
        person(&conn, "mj@example.org", "Mary-Jane Okonkwo", 0);
        assert_eq!(
            emails(&lookup(&conn, "jane", 8).unwrap()),
            ["mj@example.org"]
        );
    }

    #[test]
    fn the_limit_counts_people_not_addresses() {
        let conn = db::open_memory().unwrap();
        let id = person(&conn, "kim.a1@example.org", "Kim Alder", 9);
        for n in 2..=4 {
            graph::upsert_identifier(
                &conn,
                "email",
                &format!("kim.a{n}@example.org"),
                &id,
                "test",
            )
            .unwrap();
        }
        person(&conn, "kim.b@example.org", "Kim Brandt", 1);
        let got = lookup(&conn, "kim", 2).unwrap();
        let alder = got.iter().filter(|c| c.name == "Kim Alder").count();
        // Every address of the first Kim, none withheld by alphabet.
        assert_eq!(alder, 4, "{got:?}");
        assert!(
            got.iter().any(|c| c.name == "Kim Brandt"),
            "the second Kim is offered: {got:?}"
        );
        // One person's addresses arrive together.
        let first_other = got.iter().position(|c| c.name != "Kim Alder").unwrap();
        assert!(
            got[first_other..].iter().all(|c| c.name != "Kim Alder"),
            "{got:?}"
        );
    }

    #[test]
    fn an_alias_that_is_the_query_leads() {
        let conn = db::open_memory().unwrap();
        let id = person(&conn, "e.hart@example.org", "Elizabeth Hart", 0);
        graph::add_alias(&conn, &id, "Liz", "manual").unwrap();
        person(&conn, "omar@example.org", "Omar Lizarraga", 50);
        assert_eq!(
            emails(&lookup(&conn, "liz", 8).unwrap())[0],
            "e.hart@example.org"
        );
    }

    #[test]
    fn a_non_ascii_prefix_leads_like_an_ascii_one() {
        let conn = db::open_memory().unwrap();
        person(&conn, "rae@example.org", "Rae Ólason", 50);
        person(&conn, "olafur@example.org", "Ólafur Jónsson", 0);
        assert_eq!(
            emails(&lookup(&conn, "Ól", 8).unwrap())[0],
            "olafur@example.org"
        );
    }

    #[test]
    fn an_address_match_brings_every_address_of_the_contact() {
        let conn = db::open_memory().unwrap();
        let id = person(&conn, "js@a.example", "Jo Smith", 20);
        graph::upsert_identifier(&conn, "email", "jane.smith@b.example", &id, "test").unwrap();
        let mut got = emails(&lookup(&conn, "jane.s", 8).unwrap())
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        got.sort();
        assert_eq!(got, ["jane.smith@b.example", "js@a.example"]);
    }
}
