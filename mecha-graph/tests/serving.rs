use mecha_graph_core::{db, fact, graph};
use serde_json::json;
use std::process::Command;

#[test]
fn compare_only_emits_counts_and_preserves_the_database() {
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
    let before = std::fs::read(&db).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_mecha-graph"))
        .arg("--db")
        .arg(&db)
        .args(["evidence-compare", "--json", "--k", "1", "--queries"])
        .arg(queries)
        .output()
        .unwrap();
    assert!(result.status.success(), "{:?}", result.stderr);
    assert_eq!(std::fs::read(&db).unwrap(), before);
    let empty = json!({"confirmed":0,"repeated":0,"unverified":0});
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap(),
        json!([
            {"old":{"confirmed":0,"repeated":0,"unverified":1},"new":{"confirmed":1,"repeated":0,"unverified":0},"positions_changed":1,"entered":1,"left":1},
            {"old":empty,"new":empty,"positions_changed":0,"entered":0,"left":0}
        ])
    );
}
