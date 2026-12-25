use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;

fn cli(home: &Path, args: &[&str]) -> Result<Value, String> {
    let out = Command::new(env!("CARGO_BIN_EXE_mecha-graph"))
        .env("HOME", home)
        .env_remove("MECHA_GRAPH_CONFIG")
        .env("MECHA_GRAPH_DB", home.join(".mecha-graph/graph.db"))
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

#[test]
fn projects_and_task_filing_on_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| cli(dir.path(), args).unwrap();
    let p = run(&["projects", "create", "Violet bobbin"]);
    let id = p["node_id"].as_str().unwrap();
    assert!(p["rank"].is_null());
    assert_eq!(
        run(&["projects", "create", "violet bobbin"])["matches"][0]["node_id"],
        id
    );
    assert_eq!(run(&["projects", "suggest", "bob"])[0]["node_id"], id);
    assert_eq!(run(&["projects", "adopt", id]), p);
    run(&["projects", "rename", id, "Violet shuttle"]);
    run(&["projects", "set-layout", id, "checklist"]);
    let task = run(&[
        "task-create",
        "Stamp blanks",
        "--project",
        id,
        "--actor",
        "run",
        "--surface",
        "board",
    ]);
    let t = task["node_id"].as_str().unwrap();
    assert_eq!(task["project"], "Violet shuttle");
    assert_eq!(task["project_listed"], true);
    assert_eq!(task["project_layout"], "checklist");
    assert_eq!(run(&["projects"])[0]["open_tasks"], 1);
    assert_eq!(run(&["projects", "archive", id])["status"], "archived");
    assert_eq!(run(&["tasks"])[0], task);
    assert_eq!(run(&["projects", "restore", id])["status"], "active");
    let other = run(&["projects", "create", "Violet shuttle", "--insist"]);
    let second = other["node_id"].as_str().unwrap();
    assert!(cli(dir.path(), &["projects", "pin", second, "3"]).is_err());
    assert_eq!(run(&["projects", "pin", second, "1"])["rank"], 1);
    assert_eq!(run(&["tasks"])[0]["project_position"], 2);
    assert!(run(&["tasks"])[0]["project_rank"].is_null());
    assert!(run(&["projects", "unpin", second])["rank"].is_null());
    run(&[
        "task-project",
        t,
        second,
        "--who",
        "owner",
        "--surface",
        "web",
    ]);
    run(&[
        "task-project",
        t,
        "",
        "--actor",
        "harness",
        "--surface",
        "board",
    ]);
    assert!(cli(dir.path(), &["task-project", t, id, "--actor", "harness"]).is_err());
    let log = run(&["task-log", t]);
    assert_eq!(log.as_array().unwrap().len(), 4);
    assert_eq!(log[1]["actor"], "run");
    assert_eq!(log[2]["actor"], "owner");
    assert_eq!(log[2]["surface"], "web");
    assert_eq!(log[2]["from_project_id"], id);
    assert_eq!(log[2]["to_project_id"], second);
    assert_eq!(log[3]["actor"], "harness");
    assert_eq!(log[3]["to"], "cleared");
}

#[test]
fn someday_preview_guard_and_return_on_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| cli(dir.path(), args).unwrap();
    let row = run(&["task-create", "Check reed"]);
    let t = row["node_id"].as_str().unwrap();
    let candidates = run(&[
        "task-park-candidates",
        "--days",
        "60",
        "--now",
        "2100-01-01T00:00:00Z",
    ]);
    assert_eq!(candidates[0]["node_id"], t);
    let activity = candidates[0]["last_activity_at"].as_str().unwrap();
    let park = |stamp: &str| {
        run(&[
            "task-park",
            t,
            "--last-activity-at",
            stamp,
            "--actor",
            "harness",
            "--surface",
            "sweep",
        ])
    };
    let parked = park(activity);
    assert_eq!(parked["parked_by"], "harness");
    assert_eq!(parked["status"], "inbox");
    assert_eq!(run(&["tasks", "--all"]), json!([]));
    assert_eq!(run(&["tasks", "--include-parked"])[0], parked);
    let back = run(&["task-bring-back", t, "--who", "owner", "--surface", "web"]);
    assert!(back["parked_at"].is_null());
    assert!(cli(
        dir.path(),
        &["task-park", t, "--last-activity-at", activity]
    )
    .is_err());
    park(back["last_activity_at"].as_str().unwrap());
    let next = run(&["task-update", t, "--status", "working"]);
    assert!(next["parked_at"].is_null());
    assert_eq!(run(&["tasks"])[0], next);
    let log = run(&["task-log", t]);
    assert_eq!(log[1]["kind"], "someday");
    assert_eq!(log[1]["surface"], "sweep");
    assert_eq!(log[2]["actor"], "owner");
    assert_eq!(log[4]["kind"], "status");
    assert_eq!(log[5]["to"], "active");
}
