use mecha_graph_core::{db, episode, graph, ids, rusqlite::Connection};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const ULID: &str = "01JGFJJZ000000000000000000";
const STAMP: &str = "2024-10-01 12:00:00";

struct Studio {
    temp: tempfile::TempDir,
    root: PathBuf,
}

impl Studio {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("studio");
        fs::create_dir_all(root.join("notes")).unwrap();
        Self { temp, root }
    }

    fn db(&self) -> Connection {
        db::open(&self.temp.path().join("graph.db")).unwrap()
    }

    fn write(&self, path: &str, content: &str) {
        let file = self.root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let home = self.temp.path();
        Command::new(env!("CARGO_BIN_EXE_mecha-graph"))
            .env_clear()
            .current_dir(home)
            .env("HOME", home)
            .env("PATH", home)
            .env("MECHA_GRAPH_BEE_BIN", home.join("unused"))
            .env("MECHA_GRAPH_CONFIG", home.join("config.toml"))
            .arg("--db")
            .arg(home.join("graph.db"))
            .arg("source")
            .args(args)
            .output()
            .unwrap()
    }

    fn source(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{output:?}");
        let log = String::from_utf8(output.stdout).unwrap();
        assert!(!log.contains("FAILED"), "{log}");
        log
    }

    fn add(&self) {
        self.source(&["add", "reflect-open", "--dir", self.root.to_str().unwrap()]);
    }

    fn sync(&self) -> String {
        self.source(&["sync", "reflect-open"])
    }
}

fn get(conn: &Connection, key: &str) -> episode::Episode {
    let id = conn
        .query_row("SELECT id FROM episode WHERE source_id=?1", [key], |r| {
            r.get(0)
        })
        .unwrap();
    episode::get_episode(conn, id).unwrap().unwrap()
}

fn count(conn: &Connection, sql: &str) -> usize {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn seed(conn: &Connection, key: &str, body: &str) -> i64 {
    conn.execute("INSERT INTO episode(uid,source,source_id,body,content_hash,occurred_at) VALUES (?1,'reflect.note',?1,?2,?3,?4)",
        mecha_graph_core::rusqlite::params![key, body, ids::content_hash(body), STAMP]).unwrap();
    conn.last_insert_rowid()
}

#[test]
fn probe_sync_list_and_repeat() {
    let s = Studio::new();
    let conn = s.db();
    for (id, title) in [("owner", "Owner"), ("kiln", "Kiln")] {
        graph::upsert_node(&conn, &graph::Node::new(id, "project", title)).unwrap();
    }
    s.write(
        "daily/2026-11-04.md",
        "# Firing day\n[[Owner]] used the Kiln.\n",
    );
    s.write("notes/Glazes/Blue.md", "A blue glaze. #test\n");
    let raw =
        format!("---\r\nid: {ULID}\r\npinned: true\r\ntags: [clay, glaze]\r\n---\r\n# Bowl\r\n");
    s.write("notes/Bowl.md", &raw);
    s.add();
    let probe = s.source(&["test", "reflect-open"]);
    assert!(probe.contains("1 daily files, 2 note files"), "{probe}");
    assert_eq!(count(&conn, "SELECT count(*) FROM episode"), 0);
    let log = s.sync();
    assert!(log.contains("+3 inserted, 0 updated, 0 unchanged"), "{log}");
    // The zip importer's key for a day, so the two never make two rows.
    let day = get(&conn, "daily:2026-11-04");
    assert_eq!(day.source, "reflect.daily");
    assert_eq!(day.occurred_at, "2026-11-04 00:00:00");
    assert_eq!(count(&conn, "SELECT count(*) FROM mention WHERE (node_id='owner' AND extractor='backlink') OR (node_id='kiln' AND extractor='alias')"), 2);
    let note = get(&conn, ULID);
    assert_eq!(note.source, "reflect.note");
    assert_eq!(note.occurred_at, "2025-01-01 00:00:00");
    assert_eq!(note.sensitivity, "personal");
    assert_eq!(note.body, "# Bowl\r\n");
    assert_eq!(
        note.meta.unwrap(),
        serde_json::json!({"pinned": true, "tags":["clay","glaze"]})
    );
    assert_eq!(episode::get_raw(&conn, note.id).unwrap().unwrap(), raw);
    assert_eq!(
        get(&conn, "path:notes/Glazes/Blue.md").body,
        "# Blue\n\nA blue glaze. #test\n"
    );
    let log = s.sync();
    assert!(log.contains("+0 inserted, 0 updated, 3 unchanged"), "{log}");
    assert!(log.contains("0 adopted"));
    assert_eq!(count(&conn, "SELECT count(*) FROM episode_raw"), 3);
    let list = s.source(&["list"]);
    let line = list
        .lines()
        .find(|l| l.starts_with("reflect-open"))
        .unwrap();
    assert!(line.ends_with(" 3") && !line.contains("never"), "{line}");
}

#[test]
fn only_body_edits_invalidate_vectors_and_extraction() {
    let s = Studio::new();
    s.write("notes/Kiln.md", "# Kiln\nFirst firing");
    s.add();
    s.sync();
    let conn = s.db();
    let key = "path:notes/Kiln.md";
    let old = get(&conn, key);
    conn.execute(
        "INSERT INTO vec_episode(episode_id,embedding) VALUES (?1,zeroblob(768*4))",
        [old.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO extract_state(episode_id) VALUES (?1)",
        [old.id],
    )
    .unwrap();
    let cached = || {
        count(
            &conn,
            "SELECT (SELECT count(*) FROM vec_episode)+(SELECT count(*) FROM extract_state)",
        )
    };
    let raw = "---\npinned: true\n---\n# Kiln\nFirst firing";
    s.write("notes/Kiln.md", raw);
    assert!(s.sync().contains("1 updated"));
    assert_eq!(get(&conn, key).meta.unwrap()["pinned"], true);
    assert_eq!(episode::get_raw(&conn, old.id).unwrap().unwrap(), raw);
    assert_eq!(cached(), 2);
    s.write("notes/Kiln.md", "# Kiln\nSecond firing");
    assert!(s.sync().contains("1 updated"));
    let edited = get(&conn, key);
    assert_eq!(old.id, edited.id);
    assert_eq!(old.uid, edited.uid);
    assert_eq!(edited.occurred_at, old.occurred_at);
    assert_eq!(edited.body, "# Kiln\nSecond firing");
    assert!(edited.meta.is_none());
    assert_eq!(cached(), 0);
    let hash: String = conn
        .query_row("SELECT content_hash FROM episode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(hash, ids::content_hash(&edited.body));
    assert_eq!(
        episode::get_raw(&conn, edited.id).unwrap().unwrap(),
        edited.body
    );
}

#[test]
fn adopts_unique_zip_title_but_leaves_ambiguous_matches_and_claimed_keys() {
    let s = Studio::new();
    let conn = s.db();
    let id = seed(&conn, "0123456789abcdef0123456789abcdef", "#  KILN  \nOld");
    seed(&conn, "bowl", "# Bowl");
    seed(&conn, "other-bowl", "# Bowl");
    let reserved = seed(&conn, "glaze", "# Glaze");
    s.write(
        "notes/Firing.md",
        &format!("---\nid: {ULID}\n---\n# Kiln\nNew"),
    );
    s.write("notes/Bowl.md", "No heading");
    s.write("notes/Glaze.md", "# Glaze");
    s.write("notes/Reserved.md", "---\nid: glaze\n---\n# Changed");
    s.add();
    let log = s.sync();
    assert!(
        log.contains("1 adopted") && log.contains("+2 inserted, 1 updated"),
        "{log}"
    );
    let note = get(&conn, ULID);
    assert_eq!(note.id, id);
    assert_eq!(note.occurred_at, STAMP);
    assert_eq!(note.body, "# Kiln\nNew");
    assert_eq!(get(&conn, "glaze").id, reserved);
    // The title lives in the file name when the text has no heading; the
    // body carries it as the zip importer's does.
    assert_eq!(
        get(&conn, "path:notes/Bowl.md").body,
        "# Bowl\n\nNo heading"
    );
    assert_eq!(count(&conn, "SELECT count(*) FROM episode"), 6);
    assert!(s.sync().contains("4 unchanged"));
    s.write(
        "notes/Firing.md",
        &format!("---\nid: {ULID}\n---\n# Kiln\nEdited"),
    );
    s.sync();
    assert_eq!(get(&conn, ULID).occurred_at, STAMP);
}

#[test]
fn gaining_an_id_preserves_identity_and_absence_never_deletes() {
    let s = Studio::new();
    s.write("notes/Kiln.md", "No heading");
    s.add();
    s.sync();
    let conn = s.db();
    let original = get(&conn, "path:notes/Kiln.md");
    let raw = format!("---\nid: {ULID}\n---\nNo heading");
    s.write("notes/Kiln.md", &raw);
    assert!(s.sync().contains("1 adopted"));
    let adopted = get(&conn, ULID);
    assert_eq!(adopted.uid, original.uid);
    assert_eq!(adopted.occurred_at, original.occurred_at);
    assert_eq!(episode::get_raw(&conn, adopted.id).unwrap().unwrap(), raw);
    assert!(s.sync().contains("1 unchanged"));
    fs::remove_file(s.root.join("notes/Kiln.md")).unwrap();
    assert!(s.sync().contains("1 notes no longer in the folder"));
    assert_eq!(get(&conn, ULID).id, original.id);
}

#[test]
fn tombstones_block_rekey_and_reimport() {
    let s = Studio::new();
    let conn = s.db();
    let old = seed(&conn, "kiln", "# Kiln");
    conn.execute_batch(
        "INSERT INTO episode_tombstone(source,source_id) VALUES
        ('reflect.note','deleted'), ('reflect.note','path:notes/Bowl.md'),
        ('reflect.daily','daily:2026-11-04')",
    )
    .unwrap();
    s.write("notes/Kiln.md", "---\nid: deleted\n---\n# Kiln\nNew");
    s.write("notes/Bowl.md", "---\nid: bowl\n---\n# Bowl");
    s.write("daily/2026-11-04.md", "# Firing");
    s.add();
    assert!(s.sync().contains("3 deleted-skipped"));
    assert_eq!(get(&conn, "kiln").id, old);
    assert_eq!(count(&conn, "SELECT count(*) FROM episode"), 1);
}

#[test]
fn probe_requires_a_real_folder_and_does_not_open_a_database() {
    let s = Studio::new();
    let dir = s.root.join("absent");
    let config = s.temp.path().join("config.toml");
    let text = format!(
        "[sources.studio]\nkind='reflect-open'\ndir='{}'\n",
        dir.display()
    );
    fs::write(&config, &text).unwrap();
    for expected in [dir.to_str().unwrap(), "neither daily/ nor notes/"] {
        // Like every other kind: a failed test is a printed FAIL line.
        let log = s.source(&["test", "studio"]);
        assert!(log.contains("FAIL") && log.contains(expected), "{log}");
        fs::create_dir_all(&dir).unwrap();
    }
    fs::create_dir(dir.join("daily")).unwrap();
    assert!(s
        .source(&["test", "studio"])
        .contains("0 daily files, 0 note files"));
    assert!(!s.temp.path().join("graph.db").exists());
    assert_eq!(fs::read_to_string(config).unwrap(), text);
}

fn snapshot(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut before = BTreeMap::new();
    for entry in fs::read_dir(path).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            before.extend(snapshot(&path));
            before.insert(path, Vec::new());
        } else {
            before.insert(path.clone(), fs::read(path).unwrap());
        }
    }
    before
}

#[test]
fn every_retention_setting_leaves_the_tree_byte_identical() {
    for mode in ["keep", "capture", "capture_delete"] {
        let s = Studio::new();
        s.write("notes/Kiln.md", "# Kiln\n");
        s.write("daily/2026-11-04.md", "# Firing day\n");
        s.write(".reflect/cache", "Index");
        s.write(".gitignore", "*.tmp");
        let before = snapshot(&s.root);
        s.source(&[
            "add",
            "reflect-open",
            "--dir",
            s.root.to_str().unwrap(),
            "--retention",
            mode,
        ]);
        assert!(s.sync().contains("+2 inserted"));
        assert_eq!(snapshot(&s.root), before, "{mode}");
        assert_eq!(count(&s.db(), "SELECT count(*) FROM episode_raw"), 2);
    }
}

#[cfg(unix)]
#[test]
fn counts_skips_without_reading_hidden_or_linked_contents() {
    use std::os::unix::fs::symlink;
    let s = Studio::new();
    s.write("daily/2026-11-04.md", "# Firing");
    s.write("daily/extra/2026-11-05.md", "# Nested");
    s.write(
        "notes/Clay (conflict 2026-11-04 16-43-35 95d20e67).md",
        "# Clay",
    );
    s.write(
        "notes/Clay.md (conflict 2026-11-04 16-43-35 95d20e67)",
        "# Clay",
    );
    s.write("notes/Big.md", &"a".repeat(2 * 1024 * 1024 + 1));
    s.write("notes/.hidden/Shelf.md", "# Shelf");
    s.write(".git/Log.md", "# Log");
    s.write(".reflect/Cache.md", "# Cache");
    s.write("notes/Kiln.txt", "# Text");
    let outside = s.temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("private.md"), [0xff]).unwrap();
    symlink(&outside, s.root.join("notes/linked")).unwrap();
    symlink(outside.join("private.md"), s.root.join("notes/linked.md")).unwrap();
    symlink(
        s.root.join("daily/2026-11-04.md"),
        s.root.join("notes/inside.md"),
    )
    .unwrap();
    s.add();
    assert!(s
        .source(&["test", "reflect-open"])
        .contains("1 daily files, 0 note files"));
    let log = s.sync();
    for expected in [
        "+1 inserted",
        "2 conflicts",
        "1 oversize",
        "3 symlinks",
        "3 dot-directories",
    ] {
        assert!(log.contains(expected), "{log}");
    }
    assert_eq!(count(&s.db(), "SELECT count(*) FROM episode"), 1);
    let link = s.temp.path().join("link");
    symlink(&s.root, &link).unwrap();
    assert!(!s
        .run(&["add", "reflect-open", "--dir", link.to_str().unwrap()])
        .status
        .success());
}

#[test]
fn one_file_the_reader_cannot_take_does_not_stop_the_rest() {
    let s = Studio::new();
    s.write("notes/Glaze.md", "# Glaze\nBlue");
    fs::write(s.root.join("notes/Broken.md"), [0xff, 0xfe, b'#']).unwrap();
    // A leading rule that is not front matter: the whole file is the note.
    s.write(
        "notes/Rule.md",
        "---\nA line between rules\n---\n# Rule\nText",
    );
    // A copied note carries the same id; the first by path is the note.
    let twin = format!("---\nid: {ULID}\n---\n# Wheel\n");
    s.write("notes/Wheel.md", &twin);
    s.write("notes/Wheel copy.md", &twin);
    s.add();
    let log = s.sync();
    assert!(
        log.contains("1 unreadable") && log.contains("1 repeating another note's id"),
        "{log}"
    );
    let conn = s.db();
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM episode WHERE source='reflect.note'"
        ),
        3
    );
    assert!(get(&conn, "path:notes/Rule.md")
        .body
        .starts_with("# Rule\n\n---\nA line"));
    assert_eq!(
        get(&conn, ULID).source_ref.as_deref(),
        Some("notes/Wheel copy.md")
    );
    assert!(s.sync().contains("0 inserted"));
}

#[test]
fn the_same_file_under_a_new_key_is_the_same_note_whatever_its_title() {
    // Two notes share a title, so a title match is not available. A note that
    // gains an id, or whose front matter stops parsing, is still recognised
    // by its path and never becomes a second episode.
    let s = Studio::new();
    s.write("notes/a/Firing.md", "# Firing\nBisque");
    s.write("notes/b/Firing.md", "# Firing\nGlaze");
    s.add();
    s.sync();
    let conn = s.db();
    let before = get(&conn, "path:notes/a/Firing.md");
    s.write(
        "notes/a/Firing.md",
        &format!("---\nid: {ULID}\n---\n# Firing\nBisque"),
    );
    let log = s.sync();
    assert!(
        log.contains("1 adopted") && log.contains("0 inserted"),
        "{log}"
    );
    assert_eq!(get(&conn, ULID).id, before.id);
    s.write(
        "notes/a/Firing.md",
        "---\nid: [unclosed\n---\n# Firing\nBisque",
    );
    let log = s.sync();
    assert!(log.contains("0 inserted"), "{log}");
    assert_eq!(get(&conn, "path:notes/a/Firing.md").id, before.id);
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM episode WHERE source='reflect.note'"
        ),
        2
    );
}

#[test]
fn an_adopted_note_is_not_sent_back_through_extraction() {
    let s = Studio::new();
    let conn = s.db();
    let old = seed(&conn, "kiln-notes", "# Kiln\n\nFirst firing");
    conn.execute("INSERT INTO extract_state(episode_id) VALUES (?1)", [old])
        .unwrap();
    // The new app wrote the same note with different spacing.
    s.write("notes/Kiln.md", "# Kiln\nFirst firing\n");
    s.add();
    assert!(s.sync().contains("1 adopted"));
    assert_eq!(get(&conn, "path:notes/Kiln.md").id, old);
    assert_eq!(count(&conn, "SELECT count(*) FROM extract_state"), 1);
    // One edited since the export is adopted and read again in the same sync.
    let edited = seed(&conn, "bowl-notes", "# Bowl\n\nThrown on Monday");
    conn.execute(
        "INSERT INTO extract_state(episode_id) VALUES (?1)",
        [edited],
    )
    .unwrap();
    s.write(
        "notes/Bowl.md",
        "# Bowl\nThrown on Monday, trimmed on Tuesday\n",
    );
    assert!(s.sync().contains("1 adopted"));
    assert_eq!(get(&conn, "path:notes/Bowl.md").id, edited);
    assert_eq!(
        count(
            &conn,
            &format!("SELECT count(*) FROM extract_state WHERE episode_id={edited}")
        ),
        0
    );
    assert_eq!(count(&conn, "SELECT count(*) FROM extract_state"), 1);
    // A real edit afterwards is read again.
    s.write("notes/Kiln.md", "# Kiln\nSecond firing\n");
    s.sync();
    assert_eq!(count(&conn, "SELECT count(*) FROM extract_state"), 0);
}

#[test]
fn a_file_that_cannot_be_opened_or_named_is_counted_and_the_rest_are_read() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let s = Studio::new();
    s.write("notes/Glaze.md", "# Glaze\nBlue");
    s.write("notes/Locked.md", "# Locked");
    s.write("daily/2026-11-4.md", "# Short date");
    s.write("daily/extra/2026-11-05.md", "# Nested day");
    let locked = s.root.join("notes/Locked.md");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    fs::write(
        s.root
            .join("notes")
            .join(std::ffi::OsStr::from_bytes(b"Cl\xffay.md")),
        "# Clay",
    )
    .unwrap();
    // A folder of notes that cannot be listed, an empty note, an empty day
    // and a note that is only front matter.
    s.write("notes/shut/Slip.md", "# Slip");
    let shut = s.root.join("notes/shut");
    fs::set_permissions(&shut, fs::Permissions::from_mode(0o000)).unwrap();
    s.write("notes/Empty.md", " \n");
    s.write("daily/2026-11-06.md", "");
    s.write("notes/MetaOnly.md", &format!("---\nid: {ULID}\n---\n"));
    // Root reads through any mode, so there is nothing to test there.
    if fs::read(&locked).is_ok() {
        return;
    }
    s.add();
    assert!(!s.source(&["test", "reflect-open"]).contains("FAIL"));
    let log = s.sync();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&shut, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        log.contains("could not read: ") && log.contains("notes/Locked.md (PermissionDenied)"),
        "{log}"
    );
    assert!(
        log.contains("3 unreadable")
            && log.contains("3 empty")
            && log.contains("+1 inserted")
            && log.contains("2 misplaced in daily/")
            && log.contains("0 notes no longer in the folder"),
        "{log}"
    );
    assert_eq!(get(&s.db(), "path:notes/Glaze.md").body, "# Glaze\nBlue");
}

#[test]
fn a_deleted_note_stays_deleted_whichever_key_its_file_wears_next() {
    let s = Studio::new();
    s.write("notes/Kiln.md", &format!("---\nid: {ULID}\n---\n# Kiln"));
    s.add();
    s.sync();
    let conn = s.db();
    let uid = get(&conn, ULID).uid;
    mecha_graph_core::redact::redact_uid(&conn, &uid).unwrap();
    // The front matter breaks, so the file is now known only by its path.
    s.write("notes/Kiln.md", "---\nid: [unclosed\n---\n# Kiln");
    let log = s.sync();
    assert!(log.contains("+0 inserted"), "{log}");
    assert_eq!(count(&conn, "SELECT count(*) FROM episode"), 0);
}

#[test]
fn a_headingless_note_is_promoted_and_linked_by_the_title_in_its_file_name() {
    // The same structured note the zip importer would promote: without the
    // title in the body, reflect-process reads it as plain prose.
    let s = Studio::new();
    s.write(
        "notes/Kiln.md",
        "- Type: #person\n- Email: kiln@studio.test\n",
    );
    s.write("notes/Merge (conflict resolution).md", "Notes on a clash.");
    s.write(
        "notes/Clay (conflict 2026-11-04 16-43-35 95d20e67).md",
        "# Clay",
    );
    // A hash alone, opening with a letter.
    s.write("notes/Clay (conflict a1b2c3d4).md", "# Clay");
    s.add();
    let log = s.sync();
    assert!(
        log.contains("+2 inserted") && log.contains("2 conflicts"),
        "{log}"
    );
    let conn = s.db();
    assert!(get(&conn, "path:notes/Kiln.md")
        .body
        .starts_with("# Kiln\n\n"));
    assert!(get(&conn, "path:notes/Merge (conflict resolution).md")
        .body
        .starts_with("# Merge (conflict resolution)"));
    let report = mecha_graph_core::sources::reflect::process_notes(&conn).unwrap();
    assert_eq!(report.promoted, 1, "the structured note is promoted");
}

#[test]
fn a_second_notes_folder_is_refused_and_overwrites_nothing() {
    // Notes are keyed by id or by path inside the folder, so a second folder
    // holding notes/Kiln.md would take over the first one's episode.
    let s = Studio::new();
    s.write("notes/Kiln.md", "# Kiln\nFirst studio");
    s.add();
    s.sync();
    let other = s.temp.path().join("other");
    fs::create_dir_all(other.join("notes")).unwrap();
    fs::write(other.join("notes/Kiln.md"), "# Kiln\nSecond studio").unwrap();
    let add = s.run(&[
        "add",
        "reflect-open",
        "--name",
        "second",
        "--dir",
        other.to_str().unwrap(),
    ]);
    assert!(!add.status.success());
    assert!(String::from_utf8_lossy(&add.stderr).contains("already reads a notes folder"));

    // One written into the config by hand, disabled as the old advice said:
    // a sync by name would still read it, so neither is read.
    let config = s.temp.path().join("config.toml");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str(&format!(
        "\n[sources.second]\nkind = \"reflect-open\"\nenabled = false\ndir = \"{}\"\n",
        other.display()
    ));
    fs::write(&config, text).unwrap();
    for name in ["second", "reflect-open"] {
        let output = s.run(&["sync", name]);
        let log = String::from_utf8(output.stdout).unwrap();
        assert!(
            log.contains("FAILED — 2 reflect-open sources are configured"),
            "{log}"
        );
    }
    assert_eq!(
        get(&s.db(), "path:notes/Kiln.md").body,
        "# Kiln\nFirst studio"
    );
}

#[test]
fn a_linked_daily_or_notes_directory_fails_the_sync() {
    // Counted as one skipped link, a whole half of the folder would stop
    // importing while the test and the nightly both read clean.
    let s = Studio::new();
    s.write("notes/Kiln.md", "# Kiln");
    let real = s.temp.path().join("elsewhere");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("2026-11-04.md"), "Fired the kiln").unwrap();
    std::os::unix::fs::symlink(&real, s.root.join("daily")).unwrap();
    fs::write(
        s.temp.path().join("config.toml"),
        format!(
            "[sources.studio]\nkind='reflect-open'\ndir='{}'\n",
            s.root.display()
        ),
    )
    .unwrap();
    let test = s.run(&["test", "studio"]);
    let out = String::from_utf8(test.stdout).unwrap();
    assert!(
        out.contains("FAIL") && out.contains("daily/ is a symlink"),
        "{out}"
    );
}

#[test]
fn a_note_the_reader_could_not_take_keeps_its_episode_from_a_namesake() {
    // Seen but not read (here not UTF-8; the same for an unreadable, oversize
    // or momentarily empty file): its episode is still its own, so a
    // same-titled note elsewhere must not take over the row and its uid.
    let s = Studio::new();
    s.write("notes/Kiln.md", "# Kiln\nFirst firing");
    s.add();
    s.sync();
    let conn = s.db();
    let first = get(&conn, "path:notes/Kiln.md").id;
    fs::write(s.root.join("notes/Kiln.md"), b"# Kiln\n\xff\xfe").unwrap();
    s.write("notes/Archive/Kiln.md", "# Kiln\nSomething else entirely");
    let log = s.sync();
    assert!(
        log.contains("0 adopted") && log.contains("+1 inserted") && log.contains("1 unreadable"),
        "{log}"
    );
    let kept = get(&conn, "path:notes/Kiln.md");
    assert_eq!(kept.id, first);
    assert_eq!(kept.body, "# Kiln\nFirst firing");
    assert_ne!(get(&conn, "path:notes/Archive/Kiln.md").id, first);
}

#[test]
fn a_note_under_a_folder_that_will_not_open_is_neither_gone_nor_adopted() {
    use std::os::unix::fs::PermissionsExt;
    let s = Studio::new();
    s.write("notes/shut/Slip.md", "# Slip\nPoured on Monday");
    s.add();
    s.sync();
    let conn = s.db();
    let first = get(&conn, "path:notes/shut/Slip.md").id;
    let shut = s.root.join("notes/shut");
    fs::set_permissions(&shut, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&shut).is_ok() {
        // Root lists through any mode, so there is nothing to test there.
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    s.write("notes/Slip.md", "# Slip\nAn unrelated note");
    let log = s.sync();
    fs::set_permissions(&shut, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        log.contains("0 adopted, 0 notes no longer in the folder")
            && log.contains("+1 inserted")
            && log.contains("1 unreadable"),
        "{log}"
    );
    let kept = get(&conn, "path:notes/shut/Slip.md");
    assert_eq!(kept.id, first);
    assert_eq!(kept.body, "# Slip\nPoured on Monday");
}

#[test]
fn a_files_own_path_beats_an_earlier_files_title_match() {
    // The note gains an id and a new title in one edit, and a new note that
    // sorts before it takes the old title. The episode stays with its file.
    let s = Studio::new();
    s.write("notes/Kiln.md", "# Kiln\nFirst firing");
    s.add();
    s.sync();
    let conn = s.db();
    let first = get(&conn, "path:notes/Kiln.md").id;
    s.write(
        "notes/Kiln.md",
        &format!("---\nid: {ULID}\n---\n# Furnace\nFirst firing"),
    );
    s.write("notes/Archive/Kiln.md", "# Kiln\nSomething else entirely");
    let log = s.sync();
    assert!(
        log.contains("1 adopted") && log.contains("+1 inserted"),
        "{log}"
    );
    assert_eq!(get(&conn, ULID).id, first);
    assert_ne!(get(&conn, "path:notes/Archive/Kiln.md").id, first);
}
