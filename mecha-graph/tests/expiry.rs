use mecha_graph_core::{db, expiry, fact, graph, gtd, ladder, rusqlite::Connection, search, trust};
use serde_json::{json, Value};
use std::process::{Command, Output};

struct Fixture {
    conn: Connection,
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let conn = db::open(&dir.path().join("fixture.db")).unwrap();
        for id in ["kilnfixture", "clayfixture", "glazefixture"] {
            graph::upsert_node(&conn, &graph::Node::new(id, "topic", id)).unwrap();
        }
        conn.execute_batch(
            r#"INSERT INTO episode(uid,source,source_id,body,occurred_at,content_hash,meta) VALUES
            ('a','mail.thread','1','hidden','2001-01-01','a',NULL),
            ('b','mail.thread','2','hidden','2001-01-02','b',NULL),
            ('c','note','3','hidden','2001-01-03','c',NULL),
            ('d','agent:test','4','hidden','2001-01-04','d',NULL),
            ('e','note','5','hidden','2001-01-05','e','{"via":"kg_upsert"}') "#,
        )
        .unwrap();
        Self { conn, dir }
    }

    fn claim(&self, value: &str, method: &str, episode: i64) -> String {
        fact::assert_fact(
            &self.conn,
            "kilnfixture",
            "uses",
            None,
            Some(value),
            &format!("hiddenstatement {value}"),
            Some(episode),
            None,
            0.8,
            method,
        )
        .unwrap()
    }

    fn shadow_claim(&self, value: &str, method: &str, episode: i64) -> String {
        // assert_fact also upgrades acceptance on corroboration.
        let uid = self.claim(value, method, episode);
        self.conn
            .execute("UPDATE fact SET tier='shadow' WHERE uid=?1", [&uid])
            .unwrap();
        uid
    }

    fn edge(&self, predicate: &str, object: &str) -> String {
        fact::assert_fact(
            &self.conn,
            "kilnfixture",
            predicate,
            Some(object),
            None,
            "hidden edge",
            Some(1),
            None,
            0.8,
            "llm",
        )
        .unwrap()
    }

    fn expired_edge(&self, predicate: &str) -> (String, String) {
        let uid = self.edge(predicate, "clayfixture");
        self.conn
            .execute("UPDATE fact SET tier='shadow' WHERE uid=?1", [&uid])
            .unwrap();
        self.age(100);
        let (report, run) = expiry::sweep(&self.conn, true, expiry::DEFAULT_LIMIT).unwrap();
        assert_eq!(report.closed, 1);
        assert!(!self.live(&uid));
        (uid, run.unwrap())
    }

    fn age(&self, days: i64) {
        self.conn
            .execute_batch(&format!(
                "UPDATE fact SET ingested_at=datetime('now','-{days} days');
            UPDATE fact_observation SET observed_at=datetime('now','-{days} days');"
            ))
            .unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_mecha-graph"))
            .arg("--db")
            .arg(self.dir.path().join("fixture.db"))
            .args(args)
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn live(&self, uid: &str) -> bool {
        let f = fact::get_fact_by_uid(&self.conn, uid).unwrap().unwrap();
        f.valid_to.is_none() && f.invalidated_at.is_none()
    }

    fn apply(&self) -> Value {
        self.json(&["expire", "--apply", "--json"])
    }
}

#[test]
fn class_utility_keeps_misses_through_expiry_and_undo() {
    let f = Fixture::new();
    for i in 0..100 {
        f.shadow_claim(&format!("mix-{i}"), "llm", 1);
    }
    f.age(100);
    f.conn
        .execute(
            "INSERT INTO retrieval_touch(kind,ref_id,first_at,last_at)
             SELECT 'fact',uid,datetime('now'),datetime('now') FROM fact ORDER BY id LIMIT 4",
            [],
        )
        .unwrap();
    let check = |live| {
        let classes = ladder::class_utility(&f.conn, 21).unwrap();
        assert_eq!(classes.len(), 1);
        let c = &classes[0];
        assert_eq!((c.live, c.eligible, c.retrieved), (live, 100, 4));
        assert_eq!(c.rate, Some(0.04));
    };
    check(100);
    let (report, run) = expiry::sweep(&f.conn, true, expiry::DEFAULT_LIMIT).unwrap();
    assert_eq!(report.closed, 96);
    check(4);
    let undo = f.json(&["expire", "--undo", &run.unwrap(), "--json"]);
    assert_eq!(undo["reopened"], 96);
    check(100);
}

#[test]
fn class_utility_counts_old_retrievals_on_expired_facts_only_while_expiry_owns_them() {
    let f = Fixture::new();
    let uid = f.shadow_claim("glaze", "llm", 1);
    f.age(120);
    f.conn
        .execute(
            "INSERT INTO retrieval_touch(kind,ref_id,first_at,last_at)
             VALUES ('fact',?1,datetime('now','-100 days'),datetime('now','-100 days'))",
            [&uid],
        )
        .unwrap();
    assert_eq!(f.apply()["closed"], 1);
    let classes = ladder::class_utility(&f.conn, 180).unwrap();
    assert_eq!(classes.len(), 1);
    let c = &classes[0];
    assert_eq!((c.live, c.eligible, c.retrieved), (0, 1, 1));
    fact::invalidate_never_true(&f.conn, &uid).unwrap();
    assert!(ladder::class_utility(&f.conn, 180).unwrap().is_empty());
}

#[test]
fn apply_with_nothing_due_creates_no_run_or_undo_command() {
    let f = Fixture::new();
    f.shadow_claim("fresh", "llm", 1);
    let (report, run) = expiry::sweep(&f.conn, true, expiry::DEFAULT_LIMIT).unwrap();
    assert_eq!(report.closed, 0);
    assert!(run.is_none());

    let out = f.run(&["expire", "--apply", "--json"]);
    assert!(out.status.success());
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["eligible"], 0);
    assert!(r.get("run_id").is_none());
    assert!(out.stderr.is_empty());
    let runs: i64 = f
        .conn
        .query_row(
            "SELECT count(*) FROM event_log WHERE kind='expiry_run'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(runs, 0);
}

#[test]
fn accepted_unverified_survives_while_an_equally_old_shadow_expires() {
    let f = Fixture::new();
    let accepted = f.claim("accepted", "llm", 1);
    let shadow = f.shadow_claim("shadow", "llm", 1);
    f.age(100);
    for uid in [&accepted, &shadow] {
        let fact = fact::get_fact_by_uid(&f.conn, uid).unwrap().unwrap();
        assert_eq!(
            trust::support_for(&f.conn, fact.id).unwrap().tier,
            trust::Tier::Unverified
        );
    }

    let r = f.apply();
    assert!(f.live(&accepted));
    assert!(!f.live(&shadow));
    assert_eq!(r["protected"]["accepted"], 1);
    assert_eq!(r["by_acceptance"]["reviewed"], 0);
    assert_eq!(r["by_acceptance"]["shadow"], 1);
    assert_eq!(r["closed"], 1);
}

#[test]
fn repeated_survives_if_accepted_but_expires_with_unknown_acceptance() {
    let f = Fixture::new();
    let accepted = f.claim("accepted", "llm", 1);
    f.claim("accepted", "llm", 2);
    let unknown = f.claim("unknown", "llm", 1);
    f.claim("unknown", "llm", 2);
    f.conn
        .execute("UPDATE fact SET tier='future' WHERE uid=?1", [&unknown])
        .unwrap();
    f.age(400);

    let r = f.apply();
    assert!(f.live(&accepted));
    assert!(!f.live(&unknown));
    assert_eq!(r["protected"]["accepted"], 1);
    assert_eq!(r["by_tier"]["repeated"], 1);
    assert_eq!(r["by_acceptance"]["shadow"], 1);
}

#[test]
fn preview_is_byte_identical_and_counts_only_in_both_formats() {
    let f = Fixture::new();
    let uid = f.shadow_claim("glaze", "llm", 1);
    f.claim("accepted", "llm", 1);
    f.age(100);
    let path = f.dir.path().join("fixture.db");
    f.conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    drop(f.conn);
    let before = std::fs::read(&path).unwrap();
    for format in ["--json", "--text"] {
        let out = Command::new(env!("CARGO_BIN_EXE_mecha-graph"))
            .arg("--db")
            .arg(&path)
            .args(["expire", format])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let s = String::from_utf8(out.stdout).unwrap();
        for private in ["hiddenstatement", "kilnfixture", "glaze", &uid] {
            assert!(!s.contains(private));
        }
        assert!(out.stderr.is_empty());
        if format == "--json" {
            let r: Value = serde_json::from_str(&s).unwrap();
            assert_eq!(r["eligible"], 1);
            assert_eq!(r["protected"]["accepted"], 1);
            assert_eq!(r["closed"], 0);
            assert_eq!(r["remaining"], 1);
            assert_eq!(r["limit"], 500);
            assert!(r.get("run_id").is_none());
        } else {
            assert!(s.contains("accepted 1"));
            assert!(s.contains("dry run") && s.contains("unverified") && s.contains("uses"));
            assert!(!s.contains("Eligible by route") && !s.contains("shadow_minted"));
            assert!(!s.contains('\x1b'));
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    let conn = db::open_read_only(&path).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM event_log", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn only_eligible_recorded_sightings_and_fact_retrieval_reset_the_clock() {
    let f = Fixture::new();
    let old = f.shadow_claim("old", "llm", 1);
    let kept = f.shadow_claim("kept", "llm", 1);
    let used = f.shadow_claim("used", "llm", 1);
    let repeated = f.shadow_claim("repeated", "llm", 1);
    f.shadow_claim("repeated", "llm", 2);
    f.age(180);
    let new = f.shadow_claim("new", "llm", 1);
    f.shadow_claim("kept", "llm", 1);
    for (method, ep) in [
        ("agent:test", 2),
        ("probe", 2),
        ("npmi", 2),
        ("rule:test", 2),
        ("llm", 4),
        ("llm", 5),
    ] {
        f.shadow_claim("old", method, ep);
    }
    for (kind, uid, age) in [
        ("node", &old, 1),
        ("fact", &old, 92),
        ("fact", &used, 1),
        ("fact", &new, 1),
    ] {
        f.conn
            .execute(
                "INSERT INTO retrieval_touch(kind,ref_id,touches,first_at,last_at)
            VALUES (?1,?2,1,datetime('now','-200 days'),datetime('now',?3))",
                (kind, uid, format!("-{age} days")),
            )
            .unwrap();
    }
    let r = f.apply();
    assert_eq!(r["kept_by_retrieval"], 1);
    assert_eq!(r["closed"], 1);
    assert!(!f.live(&old));
    for uid in [new, kept, used, repeated] {
        assert!(f.live(&uid));
    }
}

#[test]
fn windows_bands_acceptance_and_oldest_first_cap_use_the_latest_clock() {
    let f = Fixture::new();
    let shadow = f.shadow_claim("shadow", "llm", 1);
    let repeated = f.shadow_claim("repeated", "llm", 1);
    f.shadow_claim("repeated", "llm", 2);
    f.shadow_claim("boundary", "llm", 1);
    f.shadow_claim("young", "llm", 1);
    f.age(365);
    f.conn.execute_batch("UPDATE fact_observation SET observed_at=datetime('now','-180 days') WHERE fact_id=(SELECT id FROM fact WHERE object_value='shadow');
        UPDATE fact SET ingested_at=datetime('now','-90 days') WHERE object_value='boundary';
        UPDATE fact SET ingested_at=datetime('now','-89 days') WHERE object_value='young';").unwrap();
    // A preview shows the cap: what an apply would close, with nothing closed.
    let preview = f.json(&["expire", "--limit", "1", "--json"]);
    assert_eq!(preview["eligible"], 3);
    assert_eq!(preview["within_limit"], 1);
    assert_eq!(preview["closed"], 0);
    assert_eq!(preview["remaining"], 3);
    let r = f.json(&["expire", "--limit", "1", "--apply", "--json"]);
    assert_eq!(r["eligible"], 3);
    assert_eq!(r["closed"], 1);
    assert_eq!(r["within_limit"], 1);
    assert_eq!(r["remaining"], 2);
    assert_eq!(r["by_tier"]["unverified"], 2);
    assert_eq!(r["by_tier"]["repeated"], 1);
    assert_eq!(r["by_acceptance"]["shadow"], 3);
    assert_eq!(r["by_acceptance"]["reviewed"], 0);
    assert!(r.get("by_route").is_none());
    assert_eq!(r["by_predicate"], json!({"uses":3}));
    assert_eq!(r["by_age_days"], json!({"90-180":1,"180-365":1,"365+":1}));
    assert!(!f.live(&repeated) && f.live(&shadow));
    assert_eq!(f.json(&["evidence", "--json"])["expired"]["repeated"], 1);
    assert_eq!(f.apply()["closed"], 2);
    assert_eq!(f.apply()["closed"], 0);
}

#[test]
fn protected_facts_keep_every_extractor_and_both_sides_of_open_conflicts() {
    let f = Fixture::new();
    f.claim("verified", "manual", 1);
    f.claim("two kinds", "llm", 1);
    f.claim("two kinds", "llm", 3);
    f.claim("fixed", "correction", 1);
    for method in ["npmi", "temporal_join", "linker:test", "rule:test", "knn"] {
        f.claim(method, method, 1);
    }
    for predicate in gtd::TASK_ENTITY_PREDICATES {
        fact::assert_fact(
            &f.conn,
            "kilnfixture",
            predicate,
            Some("clayfixture"),
            None,
            "hidden",
            None,
            None,
            0.8,
            "llm",
        )
        .unwrap();
    }
    fact::assert_negative_fact(
        &f.conn,
        "kilnfixture",
        "knows_of",
        Some("clayfixture"),
        None,
        "hidden",
        None,
        0.8,
        "llm",
    )
    .unwrap();
    for (pred, obj) in [
        ("knows_of", "clayfixture"),
        ("works_at", "glazefixture"),
        ("works_at", "clayfixture"),
    ] {
        fact::assert_fact(
            &f.conn,
            "kilnfixture",
            pred,
            Some(obj),
            None,
            "hidden",
            None,
            None,
            0.8,
            "llm",
        )
        .unwrap();
    }
    let disputed = f.claim("disputed", "llm", 1);
    let id = fact::get_fact_by_uid(&f.conn, &disputed)
        .unwrap()
        .unwrap()
        .id;
    fact::record_observation(&f.conn, id, None, "disputed", "gossip:tier1", None).unwrap();
    let pending = f.shadow_claim("pending", "llm", 1);
    f.conn
        .execute(
            "INSERT INTO fact_candidate(payload) VALUES (?1)",
            [json!({"precheck_contradicts":"hiddenstatement pending"}).to_string()],
        )
        .unwrap();
    f.age(500);
    let r = f.apply();
    assert_eq!(r["closed"], 0);
    assert_eq!(
        r["protected"],
        json!({"confirmed":2,"aggregate":5,"denial":1,"correction":1,
        "task_association":gtd::TASK_ENTITY_PREDICATES.len(),"dispute":5,"accepted":0})
    );
    f.conn
        .execute_batch("UPDATE fact_candidate SET status='rejected'")
        .unwrap();
    assert_eq!(f.apply()["closed"], 1);
    assert!(!f.live(&pending));
}

#[test]
fn valid_time_close_keeps_history_and_reassertion_gets_a_clean_trail() {
    let f = Fixture::new();
    let old = f.shadow_claim("glaze", "llm", 1);
    f.shadow_claim("glaze", "llm", 2);
    f.age(500);
    assert_eq!(f.apply()["closed"], 1);
    let c = &f.conn;
    let row = fact::get_fact_by_uid(c, &old).unwrap().unwrap();
    assert!(row.invalidated_at.is_none());
    assert_eq!(
        fact::facts_as_of(c, "kilnfixture", &row.ingested_at, 10, false).unwrap()[0].uid,
        old
    );
    assert!(
        fact::facts_as_of(c, "kilnfixture", row.valid_to.as_ref().unwrap(), 10, false)
            .unwrap()
            .is_empty()
    );
    assert!(
        fact::facts_for_node(c, "kilnfixture", 10, trust::Quotes::Omit)
            .unwrap()
            .is_empty()
    );
    assert!(search::hybrid_facts(c, None, "hiddenstatement", false, 10)
        .unwrap()
        .is_empty());
    let new = f.claim("glaze", "llm", 3);
    assert_ne!(new, old);
    assert_eq!(fact::observations_for_fact(c, &old).unwrap().len(), 2);
    assert_eq!(fact::observations_for_fact(c, &new).unwrap().len(), 1);
    let fresh = fact::get_fact_by_uid(c, &new).unwrap().unwrap();
    assert_eq!(
        trust::support_for(c, fresh.id).unwrap().tier,
        trust::Tier::Unverified
    );
}

#[test]
fn undo_refuses_a_different_live_object_on_a_single_valued_predicate() {
    let f = Fixture::new();
    let (old, run) = f.expired_edge("works_at");
    let new = f.edge("works_at", "glazefixture");
    let r = f.json(&["expire", "--undo", &run, "--json"]);
    assert_eq!(r, json!({"reopened":0, "conflicts":1, "unchanged":0}));
    assert!(!f.live(&old) && f.live(&new));
    let live: i64 = f
        .conn
        .query_row("SELECT count(*) FROM fact_current", [], |r| r.get(0))
        .unwrap();
    assert_eq!(live, 1);
    assert!(fact::live_contradictions(&f.conn).unwrap().is_empty());
}

#[test]
fn undo_allows_a_different_live_object_on_a_many_valued_predicate() {
    let f = Fixture::new();
    let (old, run) = f.expired_edge("works_on");
    let new = f.edge("works_on", "glazefixture");
    let r = f.json(&["expire", "--undo", &run, "--json"]);
    assert_eq!(r, json!({"reopened":1, "conflicts":0, "unchanged":0}));
    assert!(f.live(&old) && f.live(&new));
}

#[test]
fn undo_refuses_a_live_denial_even_for_a_different_object() {
    let f = Fixture::new();
    let (old, run) = f.expired_edge("works_on");
    // detect_denial keys on subject and predicate alone.
    let denial = fact::assert_negative_fact(
        &f.conn,
        "kilnfixture",
        "works_on",
        Some("glazefixture"),
        None,
        "hidden denial",
        Some(2),
        0.8,
        "llm",
    )
    .unwrap();
    let r = f.json(&["expire", "--undo", &run, "--json"]);
    assert_eq!(r, json!({"reopened":0, "conflicts":1, "unchanged":0}));
    assert!(!f.live(&old) && f.live(&denial));
    fact::close_valid_time(&f.conn, &denial, None).unwrap();
    assert_eq!(f.json(&["expire", "--undo", &run, "--json"])["reopened"], 1);
}

#[test]
fn undo_respects_disputes_recorded_while_closed() {
    let f = Fixture::new();
    let (old, run) = f.expired_edge("works_on");
    f.conn
        .execute(
            "INSERT INTO fact_candidate(payload) VALUES (?1)",
            [json!({"precheck_contradicts":"hidden edge"}).to_string()],
        )
        .unwrap();
    let undo = || f.json(&["expire", "--undo", &run, "--json"]);
    assert_eq!(undo()["conflicts"], 1);
    f.conn
        .execute_batch("UPDATE fact_candidate SET status='rejected'")
        .unwrap();
    let id = fact::get_fact_by_uid(&f.conn, &old).unwrap().unwrap().id;
    fact::record_observation(&f.conn, id, None, "disputed", "gossip:tier1", None).unwrap();
    assert_eq!(undo()["conflicts"], 1);
    assert!(!f.live(&old));
}

#[test]
fn undo_is_run_scoped_refuses_replacements_and_cannot_reverse_a_later_close() {
    let f = Fixture::new();
    let a = f.shadow_claim("a", "llm", 1);
    let b = f.shadow_claim("b", "llm", 1);
    let c = f.shadow_claim("c", "llm", 1);
    f.age(500);
    let out = f.run(&["expire", "--apply", "--json"]);
    assert!(out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    let run = stderr.trim().split_once("--undo ").unwrap().1;
    let stdout = String::from_utf8(out.stdout).unwrap();
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["run_id"], run);
    for private in ["hiddenstatement", "kilnfixture", &a, &b, &c] {
        assert!(!stdout.contains(private));
    }
    let replacement = f.claim("a", "llm", 2);
    fact::invalidate_never_true(&f.conn, &c).unwrap();
    let undo = || f.json(&["expire", "--undo", run, "--json"]);
    let r = undo();
    assert_eq!(r["reopened"], 1);
    assert_eq!(r["conflicts"], 1);
    assert!(!f.live(&a) && f.live(&replacement) && f.live(&b) && !f.live(&c));
    let expired = &f.json(&["evidence", "--json"])["expired"];
    assert_eq!(expired["total"], 1);
    assert_eq!(expired["unverified"], 1);
    assert_eq!(f.apply()["closed"], 1);
    assert_eq!(undo()["reopened"], 0);
    assert!(!f.live(&b));
    assert!(!f.run(&["expire", "--undo", "missing"]).status.success());
}

#[test]
fn unavailable_measurement_and_ledger_failure_leave_every_fact_live() {
    let f = Fixture::new();
    let a = f.shadow_claim("a", "llm", 1);
    f.age(500);
    f.conn
        .execute_batch(
            "CREATE TRIGGER fail_record BEFORE INSERT ON event_log
        BEGIN SELECT RAISE(ABORT, 'ledger failure'); END;",
        )
        .unwrap();
    let out = f.run(&["expire", "--apply"]);
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("ledger failure")
    );
    assert!(f.live(&a));
    f.conn
        .execute_batch("DROP TRIGGER fail_record; DROP TABLE fact_observation;")
        .unwrap();
    for args in [vec!["expire"], vec!["expire", "--apply"]] {
        let out = f.run(&args);
        assert!(
            !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("evidence_off")
        );
        assert!(f.live(&a));
    }
}

#[test]
fn default_cap_and_top_fifteen_predicates_do_not_truncate_totals() {
    let f = Fixture::new();
    let tx = f.conn.unchecked_transaction().unwrap();
    for i in 0..501 {
        let predicate = format!("fixture_{:02}", i % 16);
        fact::assert_fact(
            &tx,
            "kilnfixture",
            &predicate,
            None,
            Some(&i.to_string()),
            "hidden",
            None,
            None,
            0.8,
            "llm",
        )
        .unwrap();
    }
    tx.execute("UPDATE fact SET tier='shadow'", []).unwrap();
    tx.commit().unwrap();
    f.age(400);
    let r = f.apply();
    assert_eq!(r["closed"], 500);
    assert_eq!(r["remaining"], 1);
    assert_eq!(r["eligible"], 501);
    let counts = r["by_predicate"].as_object().unwrap();
    assert_eq!(counts.len(), 15);
    assert_eq!(counts["fixture_00"], 32);
    assert!(!counts.contains_key("fixture_15"));
}

#[test]
fn readers_distinguish_expiry_from_other_valid_time_closes() {
    let f = Fixture::new();
    let expired = f.shadow_claim("expired", "llm", 1);
    let decayed = f.claim("decayed", "npmi", 1);
    f.age(500);
    fact::close_valid_time(&f.conn, &decayed, None).unwrap();
    assert_eq!(f.apply()["closed"], 1);
    assert_eq!(f.json(&["stats", "--json"])["decayed_beliefs"], 1);
    let check = f.json(&["verify", "--fact", &expired, "--json"]);
    assert!(check[0]["detail"].as_str().unwrap().contains("expired"));
    let out = f.run(&["evidence", "--text"]);
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("Expired facts"));
}

#[test]
fn unreadable_sighting_time_cannot_be_mistaken_for_no_recent_support() {
    let f = Fixture::new();
    let old = f.shadow_claim("old", "llm", 1);
    let unknown = f.shadow_claim("unknown", "llm", 1);
    f.age(500);
    f.shadow_claim("unknown", "llm", 2);
    f.conn
        .execute(
            "UPDATE fact_observation SET observed_at='unknown' WHERE kind='corroborated'",
            [],
        )
        .unwrap();
    let out = f.run(&["expire", "--apply"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains(&format!(
            "unreadable expiry clock (sighting_age) for fact {unknown}"
        )),
        "{stderr}"
    );
    assert!(f.live(&old) && f.live(&unknown));
}

#[test]
fn missing_measurement_names_the_fact_on_stderr_only() {
    let f = Fixture::new();
    let uid = f.shadow_claim("glaze", "llm", 1);
    f.age(100);
    // A duplicate scan row has no measurement left after the first consumes it.
    f.conn
        .execute_batch(
            "DROP VIEW fact_current;
             CREATE VIEW fact_current AS SELECT * FROM fact UNION ALL SELECT * FROM fact;",
        )
        .unwrap();
    let out = f.run(&["expire", "--apply", "--json"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains(&format!(
            "evidence_off: missing fact measurement for fact {uid}"
        )),
        "{stderr}"
    );
    assert!(f.live(&uid));
}
