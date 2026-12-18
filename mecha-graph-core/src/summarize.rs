//! Scope summaries (§4.5): refresh `node_context.summary` — the generated,
//! refreshable half of a node's context (the hand-authored `instruction` is
//! NEVER touched here). A summary is a materialized view over the node's
//! facts + episode neighborhood; staleness is computed dynamically by
//! comparing `summary_updated_at` against the newest ingested episode that
//! mentions the node, so no trigger maintenance is needed and backfilled
//! episodes (old occurred_at, fresh ingested_at) still mark it stale.
//!
//! Privacy: private+ episodes (private, secret) are EXCLUDED from summary
//! evidence — allowlist form, so an unknown or future tier fails closed.
//! Summaries are served un-gated by every consumer surface (context packs,
//! kg_entity), so private content must not launder into them.

use crate::context;
use crate::error::{Error, Result};
use crate::llm::ChatClient;
use rusqlite::{params, Connection};
use serde::Serialize;

/// Node types that accumulate enough narrative to be worth a summary.
/// Tasks/events/documents are point-like — their name and facts suffice.
const SUMMARY_TYPES: &str = "('person','project','org','topic','area','goal','place')";

/// Below this many mentioning episodes a summary would just restate the name.
pub const SUMMARY_MIN_EPISODES: i64 = 3;

pub const SUMMARY_EPISODE_SNIPPETS: usize = 8;
pub const SUMMARY_SNIPPET_CHARS: usize = 400;
pub const SUMMARY_MAX_FACTS: usize = 15;

#[derive(Debug, Default, Serialize)]
pub struct SummarizeReport {
    pub refreshed: usize,
    pub errors: Vec<String>,
}

/// Nodes whose summary is missing or older than the newest ingested episode
/// mentioning them. Ordered by episode volume — the busiest scopes are the
/// most valuable summaries and get refreshed first under a nightly limit.
pub fn stale_summary_nodes(conn: &Connection, limit: usize) -> Result<Vec<String>> {
    let sql = format!(
        "WITH activity AS (
             SELECT m.node_id, COUNT(*) AS eps, MAX(e.ingested_at) AS latest
             FROM mention m JOIN episode e ON e.id = m.episode_id
             GROUP BY m.node_id
         )
         SELECT n.id FROM nodes n
         JOIN activity a ON a.node_id = n.id
         LEFT JOIN node_context c ON c.node_id = n.id
         WHERE n.node_type IN {SUMMARY_TYPES}
           AND a.eps >= ?1
           AND (c.node_id IS NULL OR c.summary = ''
                OR c.summary_updated_at IS NULL
                OR c.summary_updated_at < a.latest)
         ORDER BY a.eps DESC
         LIMIT ?2"
    );
    let mut stmt = conn.prepare(&sql)?;
    let ids = stmt
        .query_map(params![SUMMARY_MIN_EPISODES, limit as i64], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(ids)
}

/// Assemble the evidence block the model summarizes from. Public for tests.
pub fn summary_evidence(conn: &Connection, node_id: &str) -> Result<Option<String>> {
    let Some(node) = crate::graph::get_node(conn, node_id)? else {
        return Ok(None);
    };

    let mut out = format!("Entity: {} (type: {})\n", node.name, node.node_type);
    if !node.aliases.is_empty() {
        out.push_str(&format!("Also known as: {}\n", node.aliases.join(", ")));
    }

    if let Some(pi) = crate::rollup::get_person_interaction(conn, node_id)? {
        out.push_str(&format!(
            "Interactions: {} total; first seen {}; last seen {}\n",
            pi.interaction_count,
            pi.first_seen_at.as_deref().unwrap_or("?"),
            pi.last_seen_at.as_deref().unwrap_or("?"),
        ));
    }

    let facts = crate::fact::facts_for_node(
        conn,
        node_id,
        SUMMARY_MAX_FACTS as i64,
        crate::trust::Quotes::PublicAndPersonal,
    )?;
    if !facts.is_empty() {
        out.push_str("\nKnown facts:\n");
        for f in &facts {
            // Persisting a fallback tier would mark this summary fresh.
            if f.evidence_off {
                return Err(Error::EvidenceUnavailable);
            }
            // Denials are marked structurally, not left to the model
            // noticing a "not" mid-sentence: a summary that inverts one
            // would assert the opposite of a recorded answer, and
            // summaries are served un-gated (§4.5).
            let neg = if f.polarity == "negative" {
                "[KNOWN FALSE] "
            } else {
                ""
            };
            let unrev = f.review_prefix();
            let evidence = f.evidence.label();
            match &f.valid_from {
                Some(v) => out.push_str(&format!(
                    "- {unrev}{neg}(as of {v}) {} {evidence}\n",
                    f.statement
                )),
                None => out.push_str(&format!("- {unrev}{neg}{} {evidence}\n", f.statement)),
            }
        }
    }

    // Newest first; private episodes never feed a summary (see module doc).
    let mut stmt = conn.prepare(
        "SELECT e.source, e.occurred_at, e.body FROM episode e
         JOIN mention m ON m.episode_id = e.id
         WHERE m.node_id = ?1 AND e.sensitivity IN ('public','personal')
         ORDER BY e.occurred_at DESC LIMIT ?2",
    )?;
    let episodes: Vec<(String, String, String)> = stmt
        .query_map(params![node_id, SUMMARY_EPISODE_SNIPPETS as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    if !episodes.is_empty() {
        out.push_str("\nRecent episodes (newest first):\n");
        for (source, at, body) in &episodes {
            let snippet: String = body.chars().take(SUMMARY_SNIPPET_CHARS).collect();
            out.push_str(&format!(
                "- [{at} {source}] {}\n",
                snippet.replace('\n', " ")
            ));
        }
    }
    Ok(Some(out))
}

const SYSTEM_PROMPT: &str =
    "You write reference summaries for entities in a personal knowledge graph. \
Given the evidence block, return JSON: {\"summary\": \"...\"}. \
The summary is 2-4 sentences, third person, present tense where still true. \
State only what the evidence supports — never speculate or embellish. \
Prefer concrete specifics (roles, affiliations, projects, meeting cadence, current status) \
over generic filler. Do not mention the evidence block or the knowledge graph itself.";

/// Generate and store the summary for one node. Returns false if the node has
/// no evidence worth summarizing.
pub fn summarize_node(conn: &Connection, chat: &ChatClient, node_id: &str) -> Result<bool> {
    let Some(evidence) = summary_evidence(conn, node_id)? else {
        return Ok(false);
    };
    let v = chat.complete_json(SYSTEM_PROMPT, &evidence)?;
    let summary = v["summary"].as_str().unwrap_or_default().trim().to_string();
    if summary.is_empty() {
        return Ok(false);
    }
    context::set_summary(conn, node_id, &summary)?;
    Ok(true)
}

/// Refresh up to `limit` stale summaries, busiest scopes first. Per-node
/// failures are collected, not fatal — one bad generation must not stall the
/// nightly pipeline.
pub fn refresh_summaries(
    conn: &Connection,
    chat: &ChatClient,
    limit: usize,
) -> Result<SummarizeReport> {
    let mut report = SummarizeReport::default();
    let mut server_faults = 0usize;
    for id in stale_summary_nodes(conn, limit)? {
        match summarize_node(conn, chat, &id) {
            Ok(true) => report.refreshed += 1,
            Ok(false) => {}
            // Local failure before generation. No server canary needed.
            Err(e @ Error::EvidenceUnavailable) => report.errors.push(format!("{id}: {e}")),
            // Whose failure is it? Ask the server (`ChatClient::canary`): if
            // it cannot answer a trivial request either, every later node
            // would wait out the same timeout (900 s each) for the same
            // nothing, and a hung server would hold the nightly for hours.
            // Stop, and fail the command so the nightly logs and alerts it.
            // If it answers, the failure was this node's; record it and go on.
            // A fault the answer names as the server's own setup is recorded
            // and the run goes on: stopping at it would stop at the same node
            // every night (the order is deterministic and nothing here ages a
            // node), and nothing behind it would ever be summarized (found on
            // review of #22). The command still fails at the end, so the
            // nightly alerts it. A server that answers nothing — the canary
            // fails too — stops the run: every later node would wait out the
            // same timeout for the same nothing.
            Err(e) => {
                if matches!(e, Error::Server(_)) {
                    server_faults += 1;
                } else if let Err(canary) =
                    chat.canary(SYSTEM_PROMPT, ChatClient::json_object_format())
                {
                    // Say what was done before stopping: the summaries written
                    // so far are committed, and the log must not understate them.
                    eprintln!(
                        "summarize: stopping — {} refreshed, {} failed before the server \
                         stopped answering",
                        report.refreshed,
                        report.errors.len()
                    );
                    for e in &report.errors {
                        eprintln!("summarize: {e}");
                    }
                    return Err(Error::Other(format!(
                        "summarize: {id} failed ({e}) and a trivial request then failed too \
                         ({canary}) — the server is not answering"
                    )));
                }
                report.errors.push(format!("{id}: {e}"));
            }
        }
    }
    if server_faults > 0 {
        eprintln!(
            "summarize: {} refreshed; {} node(s) failed on the server's setup",
            report.refreshed, server_faults
        );
        for e in &report.errors {
            eprintln!("summarize: {e}");
        }
        return Err(Error::Other(format!(
            "summarize: {server_faults} node(s) failed on a fault of the server's own setup \
             (the errors above name it); the rest ran"
        )));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_memory;
    use crate::episode::{add_mention, upsert_episode, Episode};
    use crate::graph::{upsert_node, Node};

    fn ep(sid: &str, at: &str, sensitivity: &str, body: &str) -> Episode {
        Episode {
            id: 0,
            uid: String::new(),
            source: "note".into(),
            source_id: sid.into(),
            source_ref: None,
            body: body.into(),
            occurred_at: at.into(),
            occurred_end: None,
            ingested_at: String::new(),
            lat: None,
            lon: None,
            location: None,
            sensitivity: sensitivity.into(),
            scope_id: None,
            meta: None,
            raw: None,
            utterances: None,
        }
    }

    fn seed(conn: &Connection, node: &str, n: usize, sensitivity: &str) {
        for k in 0..n {
            let (id, _) = upsert_episode(
                conn,
                &ep(
                    &format!("{node}-{k}"),
                    "2026-01-01 10:00:00",
                    sensitivity,
                    &format!("episode {k} about {node}"),
                ),
            )
            .unwrap();
            add_mention(conn, id, node, "manual", 1.0).unwrap();
        }
    }

    #[test]
    fn test_stale_selection_lifecycle() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("aim2", "project", "Aim 2")).unwrap();
        upsert_node(&conn, &Node::new("thin", "project", "Thin")).unwrap();
        upsert_node(&conn, &Node::new("t1", "task", "A task")).unwrap();
        seed(&conn, "aim2", 4, "personal");
        seed(&conn, "thin", 2, "personal"); // below the episode floor
        seed(&conn, "t1", 4, "personal"); // type excluded

        assert_eq!(stale_summary_nodes(&conn, 10).unwrap(), vec!["aim2"]);

        // A stored summary satisfies the node until newer episodes arrive.
        context::set_summary(&conn, "aim2", "A project.").unwrap();
        assert!(stale_summary_nodes(&conn, 10).unwrap().is_empty());

        // New episode with a later ingested_at re-stales it.
        conn.execute(
            "UPDATE node_context SET summary_updated_at = '2020-01-01 00:00:00'
             WHERE node_id = 'aim2'",
            [],
        )
        .unwrap();
        assert_eq!(stale_summary_nodes(&conn, 10).unwrap(), vec!["aim2"]);
    }

    #[test]
    fn refresh_retries_unmeasured_facts_without_overwriting_the_summary() {
        use crate::llm::test_http::{answer, stub_recording};
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("kiln", "project", "Kiln")).unwrap();
        seed(&conn, "kiln", 3, "personal");
        crate::fact::assert_fact(
            &conn,
            "kiln",
            "uses",
            None,
            Some("clay"),
            "Uses clay",
            None,
            None,
            0.8,
            "manual",
        )
        .unwrap();
        let (url, requests) = stub_recording(vec![
            answer(r#"{"summary":"Uses clay."}"#),
            answer(r#"{"summary":"Bad replacement."}"#),
        ]);
        let chat = ChatClient::at(&url);
        let read = || context::get_node_context(&conn, "kiln").unwrap().unwrap();
        let report = refresh_summaries(&conn, &chat, 1).unwrap();
        assert_eq!(report.refreshed, 1);
        assert_eq!(read().summary, "Uses clay.");
        assert!(read().summary_updated_at.is_some());
        assert!(stale_summary_nodes(&conn, 1).unwrap().is_empty());

        conn.execute_batch(
            "UPDATE node_context SET summary_updated_at='2020-01-01';
             DROP TABLE fact_observation",
        )
        .unwrap();
        let report = refresh_summaries(&conn, &chat, 1).unwrap();
        assert_eq!(read().summary, "Uses clay.");
        assert_eq!(read().summary_updated_at.as_deref(), Some("2020-01-01"));
        assert_eq!(stale_summary_nodes(&conn, 1).unwrap(), ["kiln"]);
        assert_eq!((report.refreshed, report.errors.len()), (0, 1));
        assert!(report.errors[0].contains("kiln"));
        assert!(summary_evidence(&conn, "kiln").is_err());
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn test_evidence_excludes_private_episodes() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p", "project", "Project P")).unwrap();
        seed(&conn, "p", 3, "personal");
        let (id, _) = upsert_episode(
            &conn,
            &ep(
                "secret",
                "2026-01-02 10:00:00",
                "private",
                "the private matter",
            ),
        )
        .unwrap();
        add_mention(&conn, id, "p", "manual", 1.0).unwrap();

        let ev = summary_evidence(&conn, "p").unwrap().unwrap();
        assert!(ev.contains("episode 0 about p"));
        assert!(
            !ev.contains("private matter"),
            "private episodes must not feed summaries"
        );
    }

    fn two_stale(conn: &Connection) {
        for id in ["a", "b"] {
            upsert_node(conn, &Node::new(id, "project", id)).unwrap();
            seed(conn, id, 4, "personal");
        }
    }

    /// A node's failure while the server answers the canary is that node's;
    /// one the canary shares — a hung server — stops the run with an error,
    /// so the nightly alerts instead of waiting out every node (found on
    /// review of #22: a timeout used to fall through and return `Ok`).
    #[test]
    fn a_failure_is_charged_by_asking_the_server() {
        use crate::llm::test_http::{answer, hung_server, stub};
        let conn = open_memory().unwrap();
        two_stale(&conn);
        let chat = ChatClient::at(&stub(vec![
            (400, r#"{"error":{"message":"bad node"}}"#.into()),
            answer(r#"{"ok":true}"#),
            answer(r#"{"summary":"A project."}"#),
        ]));
        let r = refresh_summaries(&conn, &chat, 10).unwrap();
        assert_eq!((r.refreshed, r.errors.len()), (1, 1));

        let conn = open_memory().unwrap();
        two_stale(&conn);
        let mut chat = ChatClient::at(&hung_server());
        chat.timeout = std::time::Duration::from_secs(1);
        assert!(refresh_summaries(&conn, &chat, 10).is_err());
    }

    /// A fault of the server's setup on one node is recorded and the run goes
    /// on — it would otherwise stop at the same node every night — and the
    /// command still fails, so the nightly alerts (found on review of #22).
    #[test]
    fn a_server_fault_does_not_stop_the_rest_but_fails_the_command() {
        use crate::llm::test_http::{answer, stub};
        let conn = open_memory().unwrap();
        two_stale(&conn);
        let exhausted = serde_json::json!({"choices": [{
            "message": {"content": "", "reasoning_content": "hmm"},
            "finish_reason": "length"
        }]})
        .to_string();
        let chat = ChatClient::at(&stub(vec![
            (200, exhausted),
            answer(r#"{"summary":"A project."}"#),
        ]));
        assert!(refresh_summaries(&conn, &chat, 10).is_err());
        assert!(
            stale_summary_nodes(&conn, 10).unwrap().len() == 1,
            "the node behind the fault was still summarized"
        );
    }
}
