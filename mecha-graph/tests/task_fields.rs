use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;

fn cli(home: &Path, args: &[&str]) -> Result<Value, String> {
    let out = Command::new(env!("CARGO_BIN_EXE_mecha-graph"))
        .env("HOME", home)
        .env_remove("MECHA_GRAPH_CONFIG")
        .env_remove("MECHA_GRAPH_DB")
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(serde_json::from_slice(&out.stdout).unwrap())
}

#[test]
fn task_fields_on_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| cli(dir.path(), args).unwrap();
    let task = run(&[
        "task-create",
        "Check valve",
        "--status",
        "working",
        "--notes",
        "Read twice",
        "--now",
        "--shape",
        "look-up",
        "--lane",
        "mecha",
    ]);
    assert_eq!(task["status"], "working");
    assert_eq!(task["now"], true);
    assert_eq!(task["notes"], "Read twice");
    assert_eq!(task["shape"], "look-up");
    assert_eq!(task["lane"], "mecha");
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
        "--shape",
        "decide",
        "--lane",
        "shared",
    ]);
    assert_eq!(edited["status"], "next");
    assert_eq!(edited["now"], false);
    assert!(edited["notes"].is_null());
    assert_eq!(edited["shape"], "decide");
    assert_eq!(edited["lane"], "shared");
    assert_eq!(run(&["tasks", "--now=false"]), json!([edited]));
    let events = run(&["task-log", id]);
    assert_eq!(events.as_array().unwrap().len(), 10);
    assert_eq!(events[8]["kind"], "shape");
    assert_eq!(events[8]["from"], "look-up");
    assert_eq!(events[8]["to"], "decide");
    assert_eq!(events[9]["kind"], "lane");
    assert_eq!(events[9]["from"], "mecha");
    assert_eq!(events[9]["to"], "shared");
    assert!(events
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["surface"] == "graph-cli" && e["actor"].is_null()));
}

#[test]
fn standalone_cli_can_create_closed_close_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| cli(dir.path(), args).unwrap();
    let task = run(&["task-create", "Check seal", "--status", "dropped"]);
    assert!(task["completed_at"].is_string());
    let id = task["node_id"].as_str().unwrap();
    let reopened = run(&["task-update", id, "--status", "working"]);
    assert!(reopened["completed_at"].is_null());
    let closed = run(&["task-update", id, "--status", "done"]);
    assert_eq!(closed["status"], "done");
    assert!(closed["completed_at"].is_string());
}

#[test]
fn opted_in_cli_refuses_the_whole_close_or_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| cli(dir.path(), args).unwrap();
    let closed = run(&["task-create", "Check seal", "--status", "done"]);
    let closed_id = closed["node_id"].as_str().unwrap();
    let config = dir.path().join(".mecha-graph/config.toml");
    std::fs::write(&config, "[board]\nclose_through = '/bin/false'\n").unwrap();
    let open = run(&["task-create", "Check valve", "--status", "working"]);
    let id = open["node_id"].as_str().unwrap();
    let moved = run(&["task-update", id, "--status", "next", "--notes", "Retest"]);
    assert_eq!(moved["status"], "next");
    let edited = run(&["task-update", closed_id, "--status", "done", "--now"]);
    assert_eq!(edited["now"], true);
    let before = run(&["tasks", "--all"]);
    let events = run(&["task-log"]);
    let refused = |args: &[&str]| {
        let err = cli(dir.path(), args).unwrap_err();
        assert!(err.contains("mecha tasks set"), "{err}");
    };
    for status in ["done", "dropped"] {
        refused(&[
            "task-update",
            id,
            "--status",
            status,
            "--notes",
            "",
            "--now",
        ]);
        refused(&["task-create", "Check gauge", "--status", status]);
    }
    refused(&["task-update", closed_id, "--status", "working"]);
    refused(&["task-update", closed_id, "--status", "dropped"]);
    assert_eq!(run(&["tasks", "--all"]), before);
    assert_eq!(run(&["task-log"]), events);
}

#[test]
fn unreadable_config_blocks_cli_verdicts_but_allows_open_moves() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| cli(dir.path(), args);
    let task = run(&["task-create", "Check seal"]).unwrap();
    let id = task["node_id"].as_str().unwrap();
    std::fs::write(dir.path().join(".mecha-graph/config.toml"), "[board").unwrap();
    let moved = run(&["task-update", id, "--status", "working"]).unwrap();
    let err = run(&["task-update", id, "--status", "done"]).unwrap_err();
    assert!(err.contains("config unreadable"), "{err}");
    assert_eq!(run(&["tasks"]).unwrap(), json!([moved]));
}
