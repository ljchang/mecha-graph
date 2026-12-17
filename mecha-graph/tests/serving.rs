use mecha_graph_core::{db, fact, graph};
use serde_json::json;
use std::process::Command;

fn compare_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fixture.db");
    let queries = dir.path().join("queries.txt");
    std::fs::write(&queries, "kilnfixture\n\nabsentfixture\n").unwrap();
    {
        let conn = db::open(&db).unwrap();
        graph::upsert_node(&conn, &graph::Node::new("fixture", "topic", "Kilnfixture")).unwrap();
        for (value, method) in [
            ("kilnfixture", "llm"),
            ("kilnfixture stores glaze", "manual"),
        ] {
            fact::assert_fact(
                &conn,
                "fixture",
                "uses",
                None,
                Some(value),
                value,
                None,
                None,
                0.8,
                method,
            )
            .unwrap();
        }
    }
    dir
}

fn compare(dir: &tempfile::TempDir, format: &str) -> std::process::Output {
    let queries = dir.path().join("queries.txt");
    let file = queries.to_str().unwrap();
    cli(
        &dir.path().join("fixture.db"),
        &["evidence-compare", format, "--k", "1", "--queries", file],
    )
}

#[test]
fn compare_only_emits_counts_and_preserves_the_database() {
    let dir = compare_fixture();
    let db = dir.path().join("fixture.db");
    let before = std::fs::read(&db).unwrap();
    let result = compare(&dir, "--json");
    assert_eq!(std::fs::read(&db).unwrap(), before);
    let empty = json!({"confirmed":0,"repeated":0,"unverified":0});
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap(),
        json!([
            {"old":{"confirmed":0,"repeated":0,"unverified":1},"new":{"confirmed":1,"repeated":0,"unverified":0},"positions_changed":1,"entered":1,"left":1},
            {"old":empty,"new":empty,"positions_changed":0,"entered":0,"left":0}
        ])
    );

    // The quote query depends on fact_candidate. Counting tiers must not run it.
    db::open(&db)
        .unwrap()
        .execute_batch("DROP TABLE fact_candidate")
        .unwrap();
    let counts = compare(&dir, "--json");
    assert_eq!(counts.stdout, result.stdout);
    assert!(!String::from_utf8_lossy(&counts.stderr).contains("quotes failed"));
}

#[test]
fn compare_marks_only_unmeasured_queries() {
    let dir = compare_fixture();
    let conn = db::open(&dir.path().join("fixture.db")).unwrap();
    let json =
        || serde_json::from_slice::<serde_json::Value>(&compare(&dir, "--json").stdout).unwrap();
    let text = || String::from_utf8(compare(&dir, "--text").stdout).unwrap();
    assert!(json()[0].get("evidence_off").is_none());
    assert!(!text().contains("evidence_off"));
    conn.execute_batch("DROP TABLE fact_observation").unwrap();
    let rows = json();
    assert_eq!(rows[0]["evidence_off"], true);
    assert!(rows[1].get("evidence_off").is_none());
    let text = text();
    assert!(text.lines().nth(1).unwrap().contains("evidence_off"));
    assert!(!text.lines().nth(2).unwrap().contains("evidence_off"));
}

fn cli(db: &std::path::Path, args: &[&str]) -> std::process::Output {
    let out = Command::new(env!("CARGO_BIN_EXE_mecha-graph"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

#[test]
fn as_of_warns_on_unresolved_input_in_text_json_and_pipes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.db");
    db::open(&path).unwrap();
    let query = |flags: &[&str]| {
        let mut args = vec!["query", "Absent Fixture", "--as-of", "2099-01-01"];
        args.extend_from_slice(flags);
        cli(&path, &args)
    };
    let text = query(&["--text"]);
    assert!(String::from_utf8_lossy(&text.stderr).contains("--as-of needs a resolvable entity"));
    for out in [query(&[]), query(&["--json"])] {
        let pack: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(pack["unresolved"], json!(["Absent Fixture"]));
        assert_eq!(out.stderr, text.stderr);
        assert_eq!(pack["items"], json!([]));
        assert_eq!(pack["truncated"], false);
    }
}

#[test]
fn as_of_names_each_group_and_reports_only_actual_overflow() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.db");
    let conn = db::open(&path).unwrap();
    for name in ["Kilnfixture", "Clayfixture"] {
        graph::upsert_node(&conn, &graph::Node::new(name, "topic", name)).unwrap();
    }
    let query = || {
        let out = cli(
            &path,
            &[
                "query",
                "kilnfixture clayfixture",
                "--as-of",
                "2099-01-01",
                "--json",
            ],
        );
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let empty = query();
    assert!(empty.get("unresolved").is_none());
    assert_eq!(empty["items"], json!([]));
    let add = |name: &str, i: usize| {
        let value = format!("{name} sample {i}");
        fact::assert_fact(
            &conn,
            name,
            "uses",
            None,
            Some(&value),
            &value,
            None,
            None,
            0.8,
            "manual",
        )
        .unwrap();
    };
    add("Clayfixture", 0);
    for i in 0..25 {
        add("Kilnfixture", i);
    }
    assert_eq!(query()["truncated"], false);
    add("Kilnfixture", 25);
    let pack = query();
    assert_eq!(pack["truncated"], true);
    let items = pack["items"].as_array().unwrap();
    assert_eq!(items.len(), 26);
    assert_eq!(
        items
            .iter()
            .filter(|f| f["entity"] == "Kilnfixture")
            .count(),
        25
    );
    for item in items {
        let name = item["text"].as_str().unwrap().split_once(' ').unwrap().0;
        assert_eq!(item["entity"], name);
    }
}

#[test]
fn cli_task_about_confirms_the_owners_link() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.db");
    let conn = db::open(&path).unwrap();
    graph::upsert_node(&conn, &graph::Node::new("kiln", "topic", "Kilnfixture")).unwrap();
    let id = mecha_graph_core::gtd::create_task(&conn, "Inspect glaze", None, None, None).unwrap();
    cli(&path, &["task-about", &id, "--add", "Kilnfixture"]);
    let out = cli(&path, &["tasks", "--entity", "Kilnfixture", "--json"]);
    let board: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(board[0]["about"][0]["evidence_tier"], "confirmed");
    assert_eq!(
        mecha_graph_core::evidence::report(&conn)
            .unwrap()
            .tiers
            .by_route["manual"]
            .confirmed,
        1
    );
}

#[test]
fn cli_historical_reads_require_private_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.db");
    let conn = db::open(&path).unwrap();
    graph::upsert_node(&conn, &graph::Node::new("kiln", "topic", "Kilnfixture")).unwrap();
    fact::assert_fact(
        &conn,
        "kiln",
        "uses",
        None,
        Some("glaze"),
        "Restricted glaze",
        None,
        None,
        0.9,
        "manual",
    )
    .unwrap();
    conn.execute("UPDATE fact SET sensitivity='private'", [])
        .unwrap();
    for command in ["query", "entity"] {
        for format in ["--json", "--text"] {
            let mut args = vec![command, "Kilnfixture", "--as-of", "2099-01-01", format];
            let visible = |args: &[&str]| {
                String::from_utf8_lossy(&cli(&path, args).stdout).contains("Restricted glaze")
            };
            assert!(!visible(&args));
            args.push("--private");
            assert!(visible(&args));
        }
    }
}

#[test]
fn cli_reports_evidence_failure_on_each_entity_and_as_of_pack() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.db");
    let conn = db::open(&path).unwrap();
    for name in ["Kilnfixture", "Clayfixture"] {
        graph::upsert_node(&conn, &graph::Node::new(name, "topic", name)).unwrap();
    }
    fact::assert_fact(
        &conn,
        "Kilnfixture",
        "uses",
        Some("Clayfixture"),
        None,
        "Glaze",
        None,
        None,
        0.9,
        "manual",
    )
    .unwrap();
    conn.execute_batch("DROP TABLE fact_observation").unwrap();
    for args in [
        vec!["entity", "Kilnfixture", "--json"],
        vec!["entity", "Kilnfixture", "--json", "--as-of", "2099-01-01"],
        vec![
            "query",
            "Kilnfixture Clayfixture",
            "--json",
            "--as-of",
            "2099-01-01",
        ],
    ] {
        let out = cli(&path, &args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let envelope = if args[0] == "entity" { &json[0] } else { &json };
        assert_eq!(envelope["evidence_off"], true);
        // As-of measures each endpoint separately in a single CLI process.
        let calls = if args[0] == "query" { 2 } else { 1 };
        assert_eq!(stderr.matches("measure_facts failed").count(), calls);
        assert_eq!(stderr.matches("quotes failed").count(), calls);
    }
}

#[test]
fn confirmed_shadow_keeps_acceptance_in_prompts_and_cli() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.db");
    let conn = db::open(&path).unwrap();
    graph::upsert_node(&conn, &graph::Node::new("kiln", "topic", "Kilnfixture")).unwrap();
    conn.execute_batch(
        "INSERT INTO episode (id,uid,source,source_id,body,occurred_at,content_hash)
         VALUES (1,'a','note','a','Glaze','2026-01-01','a'),
                (2,'b','mail','b','Glaze sample','2026-01-02','b')",
    )
    .unwrap();
    let uid = fact::assert_fact(
        &conn,
        "kiln",
        "uses",
        None,
        Some("glaze"),
        "Uses glaze",
        Some(1),
        None,
        0.9,
        "llm",
    )
    .unwrap();
    let id = fact::get_fact_by_uid(&conn, &uid).unwrap().unwrap().id;
    fact::record_observation(&conn, id, Some(2), "corroborated", "llm", None).unwrap();
    conn.execute_batch(
        "UPDATE fact SET tier='shadow', tags='kiln';
         INSERT INTO retrieval_touch (kind, ref_id, touches, first_at, last_at)
         SELECT 'fact', uid, 1, datetime('now'), datetime('now') FROM fact",
    )
    .unwrap();

    let json = |args: &[&str]| {
        serde_json::from_slice::<serde_json::Value>(&cli(&path, args).stdout).unwrap()
    };
    for row in [
        &json(&["entity", "Kilnfixture", "--json"])[0]["facts"][0],
        &json(&["query", "Kilnfixture", "--as-of", "2099-01-01", "--json"])["items"][0],
        &json(&["shadow", "list"])[0],
        &json(&["verify", "--fact", &uid, "--json"])[0],
    ] {
        assert_eq!(row["tier"], "shadow", "{row}");
        assert_eq!(row["evidence_tier"], "confirmed", "{row}");
    }
    let text = |args: &[&str]| String::from_utf8(cli(&path, args).stdout).unwrap();
    for output in [
        text(&["memory-md"]),
        mecha_graph_core::summarize::summary_evidence(&conn, "kiln")
            .unwrap()
            .unwrap(),
        text(&["entity", "Kilnfixture", "--text"]),
        text(&["query", "Kilnfixture", "--as-of", "2099-01-01", "--text"]),
        text(&["facts", "--tag", "kiln", "--text"]),
        text(&["verify", "--fact", &uid, "--text"]),
        text(&["shadow", "--text"]),
        text(&["shadow", "show", &uid]),
    ] {
        assert!(
            output.lines().any(|line| {
                line.contains("[UNREVIEWED] Uses glaze") && line.contains("[confirmed]")
            }),
            "{output}"
        );
    }
}

#[test]
fn missing_claim_has_no_evidence_tier() {
    let dir = compare_fixture();
    let path = dir.path().join("fixture.db");
    for format in ["--json", "--text"] {
        let out = cli(&path, &["verify", "--fact", "absent", format]);
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(!text.contains("unverified"), "{text}");
    }
}

#[test]
fn memory_md_preserves_output_when_measurement_fails() {
    let dir = compare_fixture();
    let path = dir.path().join("fixture.db");
    let out = dir.path().join("MEMORY.md");
    std::fs::write(&out, "last good digest").unwrap();
    db::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE fact_observation")
        .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_mecha-graph"))
        .arg("--db")
        .arg(path)
        .args(["memory-md", "--out"])
        .arg(&out)
        .output()
        .unwrap();
    let digest = std::fs::read_to_string(out).unwrap();
    assert!(!result.status.success(), "unexpected success with {digest}");
    assert!(String::from_utf8_lossy(&result.stderr).contains("fact evidence unavailable"));
    assert_eq!(digest, "last good digest");
}
