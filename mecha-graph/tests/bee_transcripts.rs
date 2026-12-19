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
  "daily list")
    if [ -f vanish ]; then /bin/mv bee gone; fi
    echo '{"daily_summaries":[]}' ;;
  "conversations list")
    if [ -f list-fault ]; then
      echo 'private output'
      echo 'private error' >&2
      exit 9
    elif [ -f ready ]; then
      echo '{"conversations":[{"id":12,"start_time":102000,"summary":"Finished firing","state":"COMPLETED"}]}'
    elif [ -f edited ]; then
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
    if [ -f get-fault ]; then
      echo 'private output'
      echo 'private error' >&2
      exit 7
    fi
    if [ -f "gone-$3" ]; then echo 'private error' >&2; exit 1; fi
    if [ -f stuck ] && [ "$3" -le 120 ]; then echo '{'; exit 0; fi
    if [ "$3" = 12 ] && [ ! -f ready ]; then
      echo '{"state":"PROCESSING"}'
    else
      echo '{"state":"COMPLETED"}'
    fi ;;
  "conversations transcript")
    [ "$4" = "--json" ] || exit 1
    if [ -f transcript-fault ]; then exit 8; fi
    if [ -f "silent-$3" ]; then echo '{"transcript":[]}'; exit 0; fi
    if [ "$3" = 13 ] && [ ! -f ready ]; then echo '{"transcript":[]}'; exit 0; fi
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

fn source(dir: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mecha-graph"));
    cmd.current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .env("PATH", dir)
        .env("MECHA_GRAPH_CONFIG", dir.join("config.toml"))
        .env("MECHA_GRAPH_BEE_BIN", dir.join("bee"))
        .arg("--db")
        .arg(dir.join("graph.db"))
        .arg("source")
        .args(args);
    let result = cmd.output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!String::from_utf8_lossy(&result.stderr).contains("private"));
    String::from_utf8(result.stdout).unwrap()
}

fn sync(dir: &Path, full: bool) -> String {
    let log = if full {
        source(dir, &["sync", "wearable", "--full"])
    } else {
        source(dir, &["sync", "wearable"])
    };
    assert!(!log.contains("FAILED"), "{log}");
    log
}

#[test]
fn stream_stores_separate_speech_retries_marks_and_skips_legacy_speech() {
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
        "New paraphrase"
    );
    let calls = fs::read_to_string(dir.join("calls")).unwrap();
    assert!(!calls.contains(" 14 "));
    assert_eq!(calls.matches("transcript 12 ").count(), 1);
    assert_eq!(calls.matches("transcript 11 ").count(), 1);

    fs::rename(dir.join("ready"), dir.join("edited")).unwrap();
    assert!(sync(dir, true).contains("1 updated"));
    assert_eq!(
        scalar(
            "SELECT group_concat(text) FROM episode_utterance
                JOIN episode ON id=episode_id WHERE source_id='11'"
        ),
        "Corrected"
    );
}

fn backlog(dir: &Path) {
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
}

#[test]
fn retry_takes_only_the_twenty_oldest_marks() {
    let fixture = fixture();
    let dir = fixture.path();
    backlog(dir);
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
    conn.execute(
        "INSERT INTO episode(uid,source,source_id,body,occurred_at,content_hash,meta)
         VALUES ('broken','bee.conversation','13','Old summary','2001-01-01','hash','{')",
        [],
    )
    .unwrap();
    let log = sync(dir, true);
    assert_eq!(
        conn.query_row(
            "SELECT body || meta FROM episode WHERE uid='broken'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "No speech yet{"
    );
    assert!(log.contains("1 deleted-skipped"), "{log}");
    assert!(log.contains("0 stored, 1 pending, 0 missing"), "{log}");
    let calls = fs::read_to_string(dir.join("calls")).unwrap();
    assert!(
        !calls.contains(" 11 ") && !calls.contains(" 13 ") && !calls.contains(" 14 "),
        "{calls}"
    );
}

#[test]
fn processing_summary_updates_without_bypassing_the_retry_queue() {
    let fixture = fixture();
    let dir = fixture.path();
    sync(dir, true);
    fs::write(dir.join("ready"), "").unwrap();
    let log = sync(dir, true);
    assert!(
        log.contains("1 updated") && log.contains("2 retried and stored"),
        "{log}"
    );
    let conn = db::open(&dir.join("graph.db")).unwrap();
    let body: String = conn
        .query_row("SELECT body FROM episode WHERE source_id='12'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(body, "Finished firing");
    let calls = fs::read_to_string(dir.join("calls")).unwrap();
    assert_eq!(calls.matches("transcript 12 ").count(), 1);
}

#[test]
fn rotates_retries_retires_and_revives_only_known_marks() {
    let fixture = fixture();
    let dir = fixture.path();
    backlog(dir);
    fs::write(dir.join("stuck"), "").unwrap();
    let conn = db::open(&dir.join("graph.db")).unwrap();
    conn.execute_batch("INSERT INTO episode(uid,source,source_id,body,occurred_at,content_hash,meta)
        VALUES ('unknown','bee.conversation','90','Old','1970','hash','{\"transcript\":\"other\"}'),
               ('broken','bee.conversation','91','Old','1970','hash','{'),
               ('none','bee.conversation','92','Old','1970','hash',NULL),
               ('agent','bee.conversation','93','Old','1970','hash','{\"via\":\"kg_upsert\",\"transcript\":\"absent\"}');").unwrap();
    let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, usize>(0)).unwrap();
    assert!(sync(dir, false).contains("20 missing"));
    assert_eq!(count("SELECT count(*) FROM episode WHERE source_id='101'
        AND json_extract(meta,'$.transcript_tries')=1 AND datetime(json_extract(meta,'$.transcript_tried_at')) IS NOT NULL"), 1);
    assert!(sync(dir, false).contains("1 retried and stored"));
    assert_eq!(count("SELECT count(*) FROM episode JOIN episode_utterance ON episode_id=id WHERE source_id='121'"), 2);
    for _ in 0..3 {
        sync(dir, false);
    }
    assert_eq!(count("SELECT count(*) FROM episode WHERE source_id='101'
        AND json_extract(meta,'$.transcript')='absent' AND json_extract(meta,'$.transcript_tries')=5"), 1);
    assert!(sync(dir, false).contains("20 given up"));
    assert!(sync(dir, false).contains("20 given up"));
    let log = fs::read_to_string(dir.join("calls")).unwrap();
    assert_eq!(log.matches("get 101 ").count(), 5);
    let log = source(dir, &["sync", "wearable", "--retry-absent"]);
    assert!(
        log.contains("20 missing") && log.contains("0 given up"),
        "{log}"
    );
    assert_eq!(
        count("SELECT json_extract(meta,'$.transcript_tries') FROM episode WHERE source_id='101'"),
        1
    );
    fs::rename(dir.join("stuck"), dir.join("fixed")).unwrap();
    assert!(sync(dir, false).contains("20 retried and stored"));
    assert_eq!(
        count("SELECT count(*) FROM episode WHERE uid='101' AND meta IS NULL"),
        1
    );
    assert!(!fs::read_to_string(dir.join("calls"))
        .unwrap()
        .contains("get 9"));
}

#[test]
fn pending_has_a_longer_retry_budget() {
    let fixture = fixture();
    let dir = fixture.path();
    sync(dir, true);
    let conn = db::open(&dir.join("graph.db")).unwrap();
    conn.execute(
        "UPDATE episode SET meta=json_set(meta,'$.transcript_tries',28) WHERE source_id='12'",
        [],
    )
    .unwrap();
    assert!(sync(dir, false).contains("1 pending"));
    assert!(sync(dir, false).contains("1 given up"));
}

#[test]
fn tool_fault_stops_retries_and_never_charges_the_conversation() {
    for (flag, reason) in [
        ("get-fault", "exit status: 7"),
        ("transcript-fault", "exit status: 8"),
        ("vanish", "NotFound"),
    ] {
        let fixture = fixture();
        let dir = fixture.path();
        backlog(dir);
        fs::write(dir.join(flag), "").unwrap();
        let conn = db::open(&dir.join("graph.db")).unwrap();
        conn.execute(
            "UPDATE episode SET meta=json_object('transcript','missing','transcript_tries',4)",
            [],
        )
        .unwrap();
        let log = sync(dir, false);
        assert!(
            log.contains(&format!("Bee tool failed: {reason}")) && !log.contains("private"),
            "{log}"
        );
        assert!(
            log.contains("21 missing") && log.contains("0 given up"),
            "{log}"
        );
        // A tool that cannot start stops at once. A non-zero exit may be about
        // one conversation, so three in a row with no answer between them stop
        // the pass. Neither charges a try; a refusal only moves to the back.
        let (spawned, rotated) = if flag == "vanish" { (0, 0) } else { (3, 3) };
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        assert_eq!(calls.matches("conversations get ").count(), spawned);
        let (uncharged, moved): (usize, usize) = conn.query_row("SELECT count(*) FILTER (WHERE json_extract(meta,'$.transcript_tries')=4 AND json_extract(meta,'$.transcript')='missing'), count(*) FILTER (WHERE json_extract(meta,'$.transcript_tried_at') IS NOT NULL) FROM episode", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((uncharged, moved), (21, rotated));
    }
}

#[test]
fn a_backlog_of_nothing_but_refusals_still_ages() {
    // Three conversations the tool refuses and nothing else left to retry.
    // The pass asks about a conversation it already holds: served, so the
    // refusals are charged and the backlog can retire with no standing alert;
    // not served, so the tool is at fault and nobody is charged.
    let fixture = fixture();
    let dir = fixture.path();
    backlog(dir);
    for id in [119, 120, 121] {
        fs::write(dir.join(format!("gone-{id}")), "").unwrap();
    }
    sync(dir, false);
    let log = sync(dir, false);
    assert!(!log.contains("Bee tool failed"), "{log}");
    assert_eq!(
        [119, 120, 121].map(|id| mark_of(dir, &id.to_string())),
        [
            ("pending".into(), 2),
            ("pending".into(), 2),
            ("pending".into(), 1)
        ]
    );
    fs::write(dir.join("transcript-fault"), "").unwrap();
    let log = sync(dir, false);
    assert!(log.contains("Bee tool failed: exit status: 1"), "{log}");
    assert_eq!(mark_of(dir, "121"), ("pending".into(), 1));
}

fn mark_of(dir: &Path, source_id: &str) -> (String, i64) {
    let conn = db::open(&dir.join("graph.db")).unwrap();
    conn.query_row(
        "SELECT json_extract(meta,'$.transcript'), json_extract(meta,'$.transcript_tries')
         FROM episode WHERE source_id=?1",
        [source_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

#[test]
fn one_refused_conversation_is_charged_and_does_not_stop_the_pass() {
    // The CLI exits non-zero for a conversation that no longer exists, exactly
    // as it does for a lost login. With the tool answering for the others, the
    // refusal is the conversation's own, and the pass goes on past it.
    let fixture = fixture();
    let dir = fixture.path();
    backlog(dir);
    fs::write(dir.join("gone-101"), "").unwrap();
    let log = sync(dir, false);
    assert!(!log.contains("Bee tool failed"), "{log}");
    assert!(
        log.contains("2 pending, 0 missing, 19 retried and stored") && !log.contains("private"),
        "{log}"
    );
    let conn = db::open(&dir.join("graph.db")).unwrap();
    // A refusal keeps the mark the conversation had and counts against that
    // mark's budget: one refusal must not retire a conversation that has
    // waited four passes as still processing.
    assert_eq!(mark_of(dir, "101"), ("pending".into(), 1));
    conn.execute(
        "UPDATE episode SET meta=json_set(meta,'$.transcript_tries',4) WHERE source_id='101'",
        [],
    )
    .unwrap();
    sync(dir, false);
    assert_eq!(mark_of(dir, "101"), ("pending".into(), 5));
    // Found complete but silent, it starts the shorter budget from one.
    fs::remove_file(dir.join("gone-101")).unwrap();
    fs::write(dir.join("silent-101"), "").unwrap();
    sync(dir, false);
    assert_eq!(mark_of(dir, "101"), ("missing".into(), 1));
    fs::remove_file(dir.join("silent-101")).unwrap();
    fs::write(dir.join("gone-101"), "").unwrap();
    // It retires on that budget while everything newer has been served.
    for _ in 0..3 {
        sync(dir, false);
    }
    assert_eq!(mark_of(dir, "101"), ("missing".into(), 4));
    let log = sync(dir, false);
    assert!(
        log.contains("0 pending, 0 missing") && log.contains("1 given up"),
        "{log}"
    );
}

#[test]
fn tool_fault_during_ingest_leaves_new_speech_for_later() {
    let fixture = fixture();
    let dir = fixture.path();
    fs::write(dir.join("transcript-fault"), "").unwrap();
    let log = sync(dir, true);
    assert_eq!(log.matches("Bee tool failed: exit status: 8").count(), 1);
    let calls = fs::read_to_string(dir.join("calls")).unwrap();
    assert_eq!(calls.matches("conversations transcript ").count(), 1);
    assert!(!calls.contains("conversations get "));
    let conn = db::open(&dir.join("graph.db")).unwrap();
    let missing: usize = conn.query_row("SELECT count(*) FROM episode WHERE json_extract(meta,'$.transcript')='missing' AND coalesce(json_extract(meta,'$.transcript_tries'),0)=0", [], |r| r.get(0)).unwrap();
    assert_eq!(missing, 3);
}

#[test]
fn listing_faults_report_only_the_status_and_keep_the_success_exit_code() {
    let fixture = fixture();
    let dir = fixture.path();
    fs::write(dir.join("list-fault"), "").unwrap();
    let log = source(dir, &["sync", "wearable"]);
    assert!(
        log.contains("wearable: FAILED — Bee tool failed: exit status: 9"),
        "{log}"
    );
    assert!(!log.contains("private") && !log.contains("Bee transcripts:"));
}

#[test]
fn source_list_json_reports_stream_configuration_without_probing_or_secrets() {
    let fixture = fixture();
    let dir = fixture.path();
    fs::write(
        dir.join("config.toml"),
        "[sources.wearable]\nkind='bee'\nmode='stream'\ntoken='secret'\n",
    )
    .unwrap();
    let log = source(dir, &["list", "--json"]);
    let rows: Vec<serde_json::Value> = serde_json::from_str(&log).unwrap();
    assert!(rows.contains(
        &serde_json::json!({"name":"wearable", "kind":"bee", "mode":"stream", "enabled":true})
    ));
    assert!(!log.contains("secret") && !dir.join("calls").exists());
}

#[test]
fn nightly_alerts_on_this_sync_only_and_counts_all_stream_reports() {
    let fixture = tempfile::tempdir().unwrap();
    let dir = fixture.path();
    fs::create_dir(dir.join("scripts")).unwrap();
    for script in ["nightly.sh", "nightly-env.sh"] {
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../scripts")
                .join(script),
            dir.join("scripts").join(script),
        )
        .unwrap();
    }
    fs::create_dir_all(dir.join("target/release")).unwrap();
    let bin = dir.join("target/release/mecha-graph");
    fs::write(&bin, r#"#!/bin/sh
case "$*" in
    "source sync") echo "$SYNC" ;;
    "source list --json") echo "$SOURCES" ;;
    stats) echo '{"merge_queue_depth":0,"isolated_pct":0,"live_contradictions":0,"ingest_state":[]}' ;;
esac
"#).unwrap();
    fs::set_permissions(bin, fs::Permissions::from_mode(0o700)).unwrap();
    let run = |sync: &str, sources: &str| {
        let result = Command::new("bash")
            .arg("scripts/nightly.sh")
            .current_dir(dir)
            .env_clear()
            .env("HOME", dir)
            .env("USER", "Owner")
            .env("MECHA_GRAPH_DIR", dir)
            .env("PATH", "/usr/bin:/bin")
            .env("GPU_WAIT_MINUTES", "0")
            .env("SYNC", sync)
            .env("SOURCES", sources)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let log = fs::read_dir(dir.join("logs"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::read_to_string(log)
            .unwrap()
            .lines()
            .rev()
            .nth(1)
            .unwrap()
            .to_owned()
    };
    let enabled = r#"[{"kind":"bee","mode":"stream","enabled":true}]"#;
    let log = run(
        "Bee transcripts: 0 stored, 0 pending, 2 missing, 0 retried and stored, 1 given up
Bee tool failed: NotFound
Bee transcripts: 0 stored, 0 pending, 3 missing, 0 retried and stored, 6 given up",
        enabled,
    );
    assert!(
        log.contains("5 Bee transcript(s) missing")
            && !log.contains("given up")
            && log.contains("Bee tool failed"),
        "{log}"
    );
    let log = run(
        "wearable: FAILED — private error\nmail: FAILED — private error",
        enabled,
    );
    assert!(
        log.contains("source wearable failed")
            && log.contains("source mail failed")
            && !log.contains("private"),
        "{log}"
    );
    assert!(
        log.contains("Bee transcript backlog unknown: sync did not report"),
        "{log}"
    );
    let quiet = r#"[{"kind":"bee","mode":"stream","enabled":false},{"kind":"bee","enabled":true}]"#;
    let log = run("", quiet);
    assert!(log.contains("health: no alerts"), "{log}");
    // A notes folder the reader could partly not read is named in the alerts.
    let log = run(
        "studio: 0 adopted, 0 notes no longer in the folder, skipped 0 conflicts, 0 oversize, 0 symlinks, 0 dot-directories, 2 unreadable, 0 repeating another note's id, 0 misplaced in daily/, 0 empty",
        quiet,
    );
    assert!(log.contains("2 unreadable in source studio"), "{log}");
    let log = run(
        "studio: 0 adopted, 0 notes no longer in the folder, skipped 0 conflicts, 0 oversize, 0 symlinks, 0 dot-directories, 0 unreadable, 0 repeating another note's id, 0 misplaced in daily/, 0 empty",
        quiet,
    );
    assert!(log.contains("health: no alerts"), "{log}");
}
