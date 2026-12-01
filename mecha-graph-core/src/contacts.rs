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

/// An address nobody writes to. Filtered rather than ranked down: a
/// composer never wants one, and there are a great many of them.
fn is_unreplyable(email: &str) -> bool {
    let local = email.split('@').next().unwrap_or("");
    let squashed: String = local
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    ["noreply", "donotreply", "mailerdaemon", "bounce"]
        .iter()
        .any(|w| squashed.contains(w))
}

/// Contacts whose name, alias or address starts with `query` — at the
/// start of the field or at the start of any word in a name. An empty
/// query matches nothing (an address book is not dumped by asking for
/// nothing). `limit` is clamped to `1..=MAX_LIMIT`.
///
/// Order: an address or display name that *begins* with the query first,
/// then by how much the owner corresponds with them, then by recency.
pub fn lookup(conn: &Connection, query: &str, limit: usize) -> Result<Vec<Contact>> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let limit = limit.clamp(1, MAX_LIMIT);
    let start = format!("{}%", like_escape(&q));
    let word = format!("% {}%", like_escape(&q));

    // Over-fetch so the unreplyable filter cannot starve the list.
    let fetch = (limit * 4) as i64;
    let mut stmt = conn.prepare(
        "SELECT n.id, n.node_type, n.name, i.value,
                COALESCE(pi.interaction_count, 0), pi.last_email_at, pi.last_seen_at,
                (i.value LIKE ?1 ESCAPE '\\' OR n.name LIKE ?1 ESCAPE '\\') AS leading
         FROM node_identifier i
         JOIN nodes n ON n.id = i.node_id
         LEFT JOIN person_interaction pi ON pi.node_id = n.id
         WHERE i.kind = 'email'
           AND (i.value LIKE ?1 ESCAPE '\\'
                OR n.name LIKE ?1 ESCAPE '\\' OR n.name LIKE ?2 ESCAPE '\\'
                OR EXISTS (SELECT 1 FROM node_alias a
                           WHERE a.node_id = n.id
                             AND (a.alias LIKE ?1 ESCAPE '\\' OR a.alias LIKE ?2 ESCAPE '\\')))
         ORDER BY leading DESC,
                  COALESCE(pi.interaction_count, 0) DESC,
                  COALESCE(pi.last_email_at, pi.last_seen_at, '') DESC,
                  n.name, i.value
         LIMIT ?3",
    )?;
    let rows = stmt.query_map(params![start, word, fetch], |r| {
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
    let mut out = Vec::new();
    for row in rows {
        let c = row?;
        if is_unreplyable(&c.email) {
            continue;
        }
        out.push(c);
        if out.len() == limit {
            break;
        }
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
}
