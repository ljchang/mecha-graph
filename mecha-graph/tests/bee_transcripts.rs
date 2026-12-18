#![cfg(unix)]

use mecha_graph_core::{db, episode};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bee");
    fs::write(
        dir.path().join("config.toml"),
        "[sources.wearable]\nkind='bee'\nmode='stream'\n",
    )
    .unwrap();
    fs::write(&bin, r#"#!/bin/sh
echo "$*" >> calls
case "$1 $2" in
  "daily list") echo '{"daily_summaries":[]}' ;;
  "conversations list")
    if [ -f edited ]; then
      echo '{"conversations":[{"id":11,"start_time":101000,"summary":"Updated","state":"COMPLETED"}]}'
    else
      echo '{"conversations":[
        {"id":11,"start_time":101000,"short_summary":"Outline","summary":"A pottery workshop","state":"COMPLETED"},
        {"id":12,"start_time":102000,"summary":"In progress","state":"PROCESSING"},
        {"id":13,"start_time":103000,"summary":"No speech yet","state":"COMPLETED"},
        {"id":14,"start_time":104000,"summary":"New paraphrase","state":"COMPLETED"}]}'
    fi ;;
  "conversations get")
    [ "$4" = "--json" ] || exit 1
    if [ "$3" = 12 ] && [ ! -f ready ]; then
      echo '{"state":"PROCESSING"}'
    else
      echo '{"state":"COMPLETED"}'
    fi ;;
  "conversations transcript")
    [ "$4" = "--json" ] || exit 1
    if [ "$3" = 13 ] && [ ! -f ready ]; then exit 1; fi
    if [ -f edited ]; then
      echo '{"conversationId":11,"transcript":[{"speaker":"Unknown","start":2,"text":"Corrected"}]}'
    else
      echo '{"conversationId":'"$3"',"transcript":[
        {"speaker":"Unknown","text":"Check the kiln.","start":12.5,"spoken_at":100012},
        {"speaker":"Owner","text":"I use blue glaze.","start":17.75,"spoken_at":105262}]}'
    fi ;;
  *) exit 1 ;;
esac
"#).unwrap();
    fs::set_permissions(bin, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn sync(dir: &Path, full: bool) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mecha-graph"));
    cmd.current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .env("PATH", dir)
        .env("MECHA_GRAPH_CONFIG", dir.join("config.toml"))
        .env("MECHA_GRAPH_BEE_BIN", dir.join("bee"))
        .arg("--db")
        .arg(dir.join("graph.db"))
        .args(["source", "sync"]);
    if full {
        cmd.arg("--full");
    }
    let result = cmd.output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let log = String::from_utf8(result.stdout).unwrap();
    assert!(!log.contains("FAILED"), "{log}");
    log
}

#[test]
fn stream_stores_separate_speech_retries_marks_and_leaves_legacy_episodes_alone() {
    let fixture = fixture();
    let dir = fixture.path();
    let conn = db::open(&dir.join("graph.db")).unwrap();
    conn.execute_batch(
        "INSERT INTO episode(uid,source,source_id,body,occurred_at,content_hash,sensitivity)
        VALUES ('old','bee.conversation','14','Historical','1970-01-01','legacy','private')",
    )
    .unwrap();
    let scalar = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
    let log = sync(dir, true);
    assert!(
        log.contains("1 stored, 1 pending, 1 missing, 0 retried and stored"),
        "{log}"
    );
    let id: i64 = conn
        .query_row("SELECT id FROM episode WHERE source_id='11'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let ep = episode::get_episode(&conn, id).unwrap().unwrap();
    assert_eq!(ep.body, "Outline\n\nA pottery workshop");
    assert_eq!(ep.sensitivity, "private");
    assert!(ep.utterances.is_none());
    let raw: serde_json::Value =
        serde_json::from_str(&episode::get_raw(&conn, id).unwrap().unwrap()).unwrap();
    assert_eq!(raw["summary"], "A pottery workshop");
    assert!(raw.get("transcript").is_none());
    assert_eq!(
        mecha_graph_core::enrich::get_enrichment(&conn, id)
            .unwrap()
            .unwrap()
            .summary,
        "Outline"
    );
    assert_eq!(
        scalar(
            "SELECT speaker || ' ' || text || ' ' || spoken_at || ' ' || offset_s
                FROM episode_utterance WHERE seq=1"
        ),
        "Owner I use blue glaze. 1970-01-01 00:01:45.262 5.25"
    );
    assert_eq!(
        scalar("SELECT json_extract(meta,'$.transcript') FROM episode WHERE source_id='12'"),
        "pending"
    );
    assert_eq!(
        scalar("SELECT json_extract(meta,'$.transcript') FROM episode WHERE source_id='13'"),
        "missing"
    );
    conn.execute_batch(
        "INSERT INTO extract_state(episode_id, model) SELECT id,'test' FROM episode;
        UPDATE episode SET meta=json_set(meta,'$.preserve',1) WHERE source_id='12';",
    )
    .unwrap();

    fs::write(dir.join("ready"), "").unwrap();
    let log = sync(dir, false);
    assert!(
        log.contains("0 stored, 0 pending, 0 missing, 2 retried and stored"),
        "{log}"
    );
    assert_eq!(
        scalar("SELECT meta FROM episode WHERE source_id='12'"),
        r#"{"preserve":1}"#
    );
    assert_eq!(
        scalar("SELECT coalesce(meta,'clear') FROM episode WHERE source_id='13'"),
        "clear"
    );
    assert_eq!(
        scalar(
            "SELECT group_concat(source_id) FROM (SELECT source_id FROM episode
                JOIN extract_state ON id=episode_id ORDER BY source_id)"
        ),
        "11,14"
    );
    assert_eq!(
        scalar(
            "SELECT group_concat(source_id) FROM (SELECT source_id FROM episode
                JOIN episode_utterance ON id=episode_id WHERE seq=0 ORDER BY source_id)"
        ),
        "11,12,13"
    );
    assert_eq!(
        scalar("SELECT body FROM episode WHERE uid='old'"),
        "Historical"
    );
    let calls = fs::read_to_string(dir.join("calls")).unwrap();
    assert!(!calls.contains(" 14 "));
    assert_eq!(calls.matches("transcript 12 ").count(), 1);
    assert_eq!(calls.matches("transcript 11 ").count(), 1);

    fs::write(dir.join("edited"), "").unwrap();
    assert!(sync(dir, true).contains("1 updated"));
    assert_eq!(
        scalar(
            "SELECT group_concat(text) FROM episode_utterance
                JOIN episode ON id=episode_id WHERE source_id='11'"
        ),
        "Corrected"
    );
}

#[test]
fn retry_takes_only_the_twenty_oldest_marks() {
    let fixture = fixture();
    let dir = fixture.path();
    let conn = db::open(&dir.join("graph.db")).unwrap();
    for day in (1..=21).rev() {
        conn.execute("INSERT INTO episode(uid,source,source_id,body,occurred_at,content_hash,meta,sensitivity)
            VALUES (?1,'bee.conversation',?1,'Brief',?2,'hash',json_object('transcript','pending'),'private')",
            [(day+100).to_string(), format!("2001-01-{day:02}")]).unwrap();
    }
    conn.execute(
        "INSERT INTO ingest_state(source,cursor) VALUES ('bee','2020-01-01')",
        [],
    )
    .unwrap();
    let log = sync(dir, false);
    assert!(
        log.contains("1 pending, 0 missing, 20 retried and stored"),
        "{log}"
    );
    let calls = fs::read_to_string(dir.join("calls")).unwrap();
    let ids: Vec<_> = calls
        .lines()
        .filter_map(|s| s.strip_prefix("conversations get "))
        .collect();
    assert_eq!(ids.len(), 20);
    assert_eq!((ids[0], ids[19]), ("101 --json", "120 --json"));
}

#[test]
fn transcript_fetch_skips_tombstones_and_agent_supplied_marks() {
    let fixture = fixture();
    let dir = fixture.path();
    let conn = db::open(&dir.join("graph.db")).unwrap();
    conn.execute_batch(
        "INSERT INTO episode_tombstone(source,source_id) VALUES ('bee.conversation','11');
         INSERT INTO episode(uid,source,source_id,body,occurred_at,content_hash,meta)
         VALUES ('agent','bee.conversation','14','Note','2001-01-01','hash',
                 json_object('via','kg_upsert','transcript','pending'));",
    )
    .unwrap();
    let log = sync(dir, true);
    assert!(log.contains("1 deleted-skipped"), "{log}");
    assert!(log.contains("0 stored, 1 pending, 1 missing"), "{log}");
    let calls = fs::read_to_string(dir.join("calls")).unwrap();
    assert!(
        !calls.contains(" 11 ") && !calls.contains(" 14 "),
        "{calls}"
    );
}
