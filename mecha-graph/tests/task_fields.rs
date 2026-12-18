use serde_json::{json, Value};
use std::process::Command;

#[test]
fn task_fields_on_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_mecha-graph"))
            .arg("--db")
            .arg(dir.path().join("board.db"))
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let task = run(&[
        "task-create",
        "Check valve",
        "--status",
        "working",
        "--notes",
        "Read twice",
        "--now",
    ]);
    assert_eq!(task["status"], "working");
    assert_eq!(task["now"], true);
    assert_eq!(task["notes"], "Read twice");
    assert_eq!(run(&["tasks", "--now"]), json!([task]));
    assert_eq!(run(&["tasks", "--status", "inbox,next"]), json!([]));
    let id = task["node_id"].as_str().unwrap();
    let edited = run(&[
        "task-update",
        id,
        "--status",
        "next",
        "--now=false",
        "--notes",
        "",
    ]);
    assert_eq!(edited["status"], "next");
    assert_eq!(edited["now"], false);
    assert!(edited["notes"].is_null());
    assert_eq!(run(&["tasks", "--now=false"]), json!([edited]));
    let events = run(&["task-log", id]);
    assert_eq!(events.as_array().unwrap().len(), 6);
    assert!(events
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["surface"] == "graph-cli" && e["actor"].is_null()));
}
