//! A live Reflect Open checkout. The only writes are to the graph.
//! Scan the whole tree before matching titles so a later file's exact key
//! always takes precedence over adoption.
use super::{reflect, IngestReport};
use crate::episode::{self, IngestOutcome};
use crate::{ids, Error, Result};
use chrono::{DateTime, NaiveDate};
use granit_parser::{Event, Parser, ScalarStyle};
use rusqlite::{params, Connection};
use rustix::fs::{openat, statat, AtFlags, Dir, FileType, Mode, OFlags, CWD};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

const LIMIT: u64 = 2 * 1024 * 1024;

#[derive(Debug, Default)]
pub struct Summary {
    adopted: usize,
    missing: usize,
    conflicts: usize,
    oversize: usize,
    symlinks: usize,
    hidden_dirs: usize,
    unreadable: usize,
    duplicate_ids: usize,
    misnamed_daily: usize,
    empty: usize,
    // The first few, with why, so the count can be acted on.
    unreadable_at: Vec<String>,
}

impl Summary {
    fn unread(&mut self, path: &Path, why: &str) {
        self.unreadable += 1;
        if self.unreadable_at.len() < 5 {
            self.unreadable_at
                .push(format!("{} ({why})", path.display()));
        }
    }

    /// Which entries could not be read and why; the report line has the count.
    pub fn unreadable_detail(&self) -> Option<String> {
        (!self.unreadable_at.is_empty()).then(|| self.unreadable_at.join("; "))
    }
}

fn why(error: &Error) -> String {
    match error {
        Error::Io(e) => format!("{:?}", e.kind()),
        _ => "not readable".into(),
    }
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} adopted, {} notes no longer in the folder, skipped {} conflicts, {} oversize, {} symlinks, {} dot-directories, {} unreadable, {} repeating another note's id, {} misplaced in daily/, {} empty",
            self.adopted, self.missing, self.conflicts, self.oversize, self.symlinks, self.hidden_dirs,
            self.unreadable, self.duplicate_ids, self.misnamed_daily, self.empty)
    }
}

#[derive(Default)]
struct Scan {
    daily: usize,
    notes: usize,
    summary: Summary,
    paths: HashSet<String>,
    // Folders the scan met and could not look inside, each with a trailing
    // slash: everything beneath one is present for all the scan knows.
    shut: Vec<String>,
    files: Vec<Note>,
}

impl Scan {
    /// Whether the scan met this path, or a folder above it that it could
    /// not look inside. Such a note is neither gone nor up for adoption.
    fn met(&self, path: &str) -> bool {
        self.paths.contains(path) || self.shut.iter().any(|dir| path.starts_with(dir.as_str()))
    }

    fn shut(&mut self, dir: &Path) {
        self.shut.push(format!("{}/", dir.to_string_lossy()));
    }
}

pub fn probe(dir: &Path) -> Result<String> {
    let scan = scan(dir, false)?;
    let mut line = format!("{} daily files, {} note files", scan.daily, scan.notes);
    // What the reader could not take is part of the answer to "is it set up".
    let s = &scan.summary;
    for (count, what) in [
        (s.unreadable, "unreadable"),
        (s.misnamed_daily, "misplaced in daily/"),
        (s.oversize, "oversize"),
        (s.symlinks, "symlinks"),
        (s.conflicts, "conflict copies"),
    ] {
        if count > 0 {
            line.push_str(&format!(", {count} {what}"));
        }
    }
    Ok(line)
}

// Each openat takes just one component, relative to an already open directory.
// NOFOLLOW on just the final file would leave a parent-symlink race during a pull.
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn open_root(dir: &Path) -> io::Result<File> {
    if dir.as_os_str().is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty dir"));
    }
    let mut fd = openat(CWD, ".", DIR_FLAGS, Mode::empty())?;
    for component in dir.components() {
        fd = openat(&fd, component.as_os_str(), DIR_FLAGS, Mode::empty())?;
    }
    Ok(fd.into())
}

/// A sync tool's conflict copy of a note: the marker is followed by a date
/// or hash, under either spelling (`Clay (conflict 2026-…).md`,
/// `Clay.md (conflict 2026-…)`). A note whose own title merely contains the
/// words is a note.
fn is_conflict_copy(name: &str) -> bool {
    let Some((before, after)) = name.split_once(" (conflict ") else {
        return false;
    };
    // The token up to the closing bracket is a date, a time and a hash in
    // some order: hex digits, spaces and dashes, with a digit somewhere.
    let token = after.split(')').next().unwrap_or_default();
    !token.is_empty()
        && token
            .chars()
            .all(|c| c.is_ascii_hexdigit() || matches!(c, ' ' | '-' | '.' | ':' | '_'))
        && token.contains(|c: char| c.is_ascii_digit())
        && (name.ends_with(").md") || (before.ends_with(".md") && name.ends_with(')')))
}

fn scan(dir: &Path, read: bool) -> Result<Scan> {
    let root = open_root(dir).map_err(|e| {
        Error::Other(format!(
            "cannot open {}: {e} (every part of the path must be a real directory; a symlink is refused, so give the resolved path)",
            dir.display()
        ))
    })?;
    let base = dir.canonicalize()?;
    let mut scan = Scan::default();
    if !scan.walk(&base, &root, Path::new(""), read)? {
        return Err(Error::Other(format!(
            "{} has neither daily/ nor notes/",
            dir.display()
        )));
    }
    Ok(scan)
}

impl Scan {
    // Only descend into daily/ and notes/ at the root. Never enumerate a
    // skipped directory, even for the counts printed by the probe.
    fn walk(&mut self, base: &Path, dir: &File, relative: &Path, read: bool) -> Result<bool> {
        let root = relative.as_os_str().is_empty();
        let daily = relative == Path::new("daily");
        let mut found = false;
        for entry in Dir::read_from(dir).map_err(io::Error::from)? {
            let entry = entry.map_err(io::Error::from)?;
            let Ok(name) = entry.file_name().to_str() else {
                // It can never be keyed, so the count is its only trace.
                // A note, or a folder whose notes would all go unseen.
                if !root {
                    let entry = relative.join(&*entry.file_name().to_string_lossy());
                    self.summary.unread(&entry, "name is not UTF-8");
                    // Like every other folder the scan could not look inside.
                    self.shut(&entry);
                }
                continue;
            };
            if name == "." || name == ".." {
                continue;
            }
            // The listing is a snapshot. A pull may have removed this entry
            // since; that is one entry's trouble, never the folder's.
            let stat = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(e) => {
                    // These two are the folder: one that was listed and then
                    // could not be looked at fails the sync, as one that
                    // cannot be opened does.
                    if root && matches!(name, "daily" | "notes") {
                        return Err(io::Error::from(e).into());
                    }
                    // A note or a folder of notes: either way it was listed
                    // and then could not be looked at.
                    if !root {
                        let e = Error::from(io::Error::from(e));
                        let entry = relative.join(name);
                        self.summary.unread(&entry, &why(&e));
                        // A note or a folder of notes; it is not known which.
                        self.paths.insert(entry.to_string_lossy().into_owned());
                        self.shut(&entry);
                    }
                    continue;
                }
            };
            let ty = FileType::from_raw_mode(stat.st_mode);
            if ty.is_symlink() && root && matches!(name, "daily" | "notes") {
                // Half the folder would stop importing with nothing said.
                return Err(Error::Other(format!(
                    "{name}/ is a symlink; the reader does not follow links, so make it a real directory"
                )));
            } else if ty.is_symlink() {
                self.summary.symlinks += 1;
            } else if ty.is_dir() {
                if name.starts_with('.') {
                    self.summary.hidden_dirs += 1;
                } else if daily {
                    // Days live directly in daily/; a folder there is not read.
                    self.summary.misnamed_daily += 1;
                } else if root && matches!(name, "daily" | "notes") {
                    // These two are the folder: failing to read one fails the sync.
                    let child =
                        openat(dir, name, DIR_FLAGS, Mode::empty()).map_err(io::Error::from)?;
                    self.walk(base, &child.into(), &relative.join(name), read)?;
                    found = true;
                } else if !root {
                    // A folder of notes that cannot be opened or listed, or
                    // that a pull just removed, is counted like a file.
                    let listed = openat(dir, name, DIR_FLAGS, Mode::empty())
                        .map_err(|e| Error::from(io::Error::from(e)))
                        .and_then(|child| {
                            self.walk(base, &child.into(), &relative.join(name), read)
                        });
                    if let Err(e) = listed {
                        self.summary.unread(&relative.join(name), &why(&e));
                        self.shut(&relative.join(name));
                    }
                }
            } else if !root && ty.is_file() && is_conflict_copy(name) {
                // A note's conflict copy, under either spelling a sync tool gives it.
                self.summary.conflicts += 1;
            } else if !root && ty.is_file() && name.ends_with(".md") {
                // A file that cannot be opened or read (its mode, a pull
                // that just removed it) is counted and the rest go on. It
                // still counts as present, so it is not also reported gone.
                let relative = relative.join(name);
                if let Err(e) = self.visit(base, dir, &relative, read) {
                    self.summary.unread(&relative, &why(&e));
                    self.paths.insert(relative.to_string_lossy().into_owned());
                }
            }
        }
        Ok(found)
    }

    fn visit(&mut self, base: &Path, dir: &File, relative: &Path, read: bool) -> Result<()> {
        let date = if relative.starts_with("daily") {
            let stem = relative
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if stem.len() != 10 || NaiveDate::parse_from_str(stem, "%Y-%m-%d").is_err() {
                self.summary.misnamed_daily += 1;
                return Ok(());
            }
            Some(stem)
        } else {
            None
        };
        let full = base.join(relative);
        let canonical = full.canonicalize()?;
        if !canonical.starts_with(base) || canonical != full {
            self.summary.symlinks += 1;
            return Ok(());
        }
        let file = openat(
            dir,
            relative.file_name().unwrap(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(io::Error::from)?;
        let metadata = file.metadata()?;
        let path = relative.to_string_lossy().into_owned();
        self.paths.insert(path.clone());
        if !metadata.is_file() {
            // It stopped being a regular file between the listing and the open.
            self.summary.unread(relative, "not a regular file");
            return Ok(());
        }
        if metadata.len() > LIMIT {
            self.summary.oversize += 1;
            return Ok(());
        }
        if read {
            // Bound the read even if a concurrent pull replaces or grows the file.
            let mut bytes = Vec::new();
            file.take(LIMIT + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > LIMIT {
                self.summary.oversize += 1;
                return Ok(());
            }
            // One file the reader cannot take must not stop every other note.
            let Ok(raw) = String::from_utf8(bytes) else {
                self.summary.unread(relative, "not UTF-8");
                return Ok(());
            };
            let note = Note::parse(path, date, raw);
            // An empty day (the app writes one when it is merely opened) or a
            // note that is only front matter says nothing: no episode.
            if note.body().trim().is_empty() {
                self.summary.empty += 1;
                return Ok(());
            }
            self.files.push(note);
        }
        if date.is_some() {
            self.daily += 1;
        } else {
            self.notes += 1;
        }
        Ok(())
    }
}

struct Note {
    path: String,
    key: String,
    date: Option<String>,
    raw: String,
    body: String,
    meta: Option<Value>,
}

// Convert YAML scalars, lists and string-keyed mappings to episode metadata.
// Keep identity strings verbatim (a ULID may consist entirely of digits).
// Reject aliases rather than expanding unbounded data from a small file.
fn yaml_value<'a>(
    event: Event<'a>,
    events: &mut impl Iterator<Item = Event<'a>>,
    depth: usize,
) -> Option<Value> {
    if depth > 64 {
        return None;
    }
    Some(match event {
        Event::MappingStart(..) => {
            let mut map = serde_json::Map::new();
            loop {
                let key = match events.next()? {
                    Event::MappingEnd => break,
                    Event::Scalar(key, ..) => key.into_owned(),
                    _ => return None,
                };
                let event = events.next()?;
                let value = if depth == 0 && key == "id" {
                    let Event::Scalar(id, ..) = event else {
                        return None;
                    };
                    Value::String(id.into_owned())
                } else {
                    yaml_value(event, events, depth + 1)?
                };
                if map.insert(key, value).is_some() {
                    return None;
                }
            }
            Value::Object(map)
        }
        Event::SequenceStart(..) => {
            let mut items = Vec::new();
            loop {
                let event = events.next()?;
                if matches!(event, Event::SequenceEnd) {
                    break;
                }
                items.push(yaml_value(event, events, depth + 1)?);
            }
            Value::Array(items)
        }
        Event::Scalar(text, ScalarStyle::Plain, ..) => match text.as_ref() {
            "true" | "True" | "TRUE" => Value::Bool(true),
            "false" | "False" | "FALSE" => Value::Bool(false),
            "" | "~" | "null" | "Null" | "NULL" => Value::Null,
            _ => text
                .parse()
                .map(Value::Number)
                .unwrap_or_else(|_| Value::String(text.into_owned())),
        },
        Event::Scalar(text, ..) => Value::String(text.into_owned()),
        _ => return None,
    })
}

fn metadata(yaml: &str) -> Option<serde_json::Map<String, Value>> {
    let mut events = Parser::new_from_str(yaml).map_while(|item| item.ok().map(|(e, _)| e));
    let Event::StreamStart = events.next()? else {
        return None;
    };
    match events.next()? {
        Event::StreamEnd => return Some(serde_json::Map::new()),
        Event::DocumentStart(..) => {}
        _ => return None,
    }
    let Value::Object(map) = yaml_value(events.next()?, &mut events, 0)? else {
        return None;
    };
    let Event::DocumentEnd = events.next()? else {
        return None;
    };
    let Event::StreamEnd = events.next()? else {
        return None;
    };
    Some(map)
}

fn front_matter(raw: &str) -> Option<(&str, usize)> {
    let mut lines = raw.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end() != "---" {
        return None;
    }
    let mut offset = first.len();
    for line in lines {
        if matches!(line.trim_end(), "---" | "...") {
            return Some((&raw[first.len()..offset], offset + line.len()));
        }
        offset += line.len();
    }
    None
}

impl Note {
    fn parse(path: String, date: Option<&str>, raw: String) -> Self {
        // A leading `---` block that is not a YAML mapping is the note's own
        // text (a rule, a quotation), so the whole file is the body. The
        // note then has no id of its own and is recognised by its path.
        let (mut meta, body_start) = front_matter(&raw)
            .and_then(|(yaml, offset)| Some((metadata(yaml)?, offset)))
            .unwrap_or_default();
        // The app keeps a note's title in its file name when the text has no
        // heading. The zip importer puts it back as a heading, and so does
        // this one, under the same test: `reflect-process`, title search and
        // alias linking all read the title from the body. Days have none.
        let text = &raw[body_start..];
        let body = if date.is_some() || text.trim().is_empty() || text.trim_start().starts_with('#')
        {
            text.to_owned()
        } else {
            let stem = Path::new(&path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            format!("# {stem}\n\n{text}")
        };
        let id = meta.remove("id");
        let key = date
            .or_else(|| {
                id.as_ref()
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
            })
            .map(str::to_owned)
            .unwrap_or_else(|| format!("path:{path}"));
        Self {
            path,
            key,
            date: date.map(str::to_owned),
            raw,
            body,
            meta: (!meta.is_empty()).then_some(Value::Object(meta)),
        }
    }

    fn body(&self) -> &str {
        &self.body
    }
}

fn title(body: &str, path: &str) -> String {
    let heading = body
        .lines()
        .find_map(|s| s.strip_prefix("# "))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let stem = Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    ids::canonicalize(heading.unwrap_or(stem))
}

// ULID is 128 bits in 26 Crockford base32 digits. Reject overflow and
// invalid randomness as well as malformed timestamp digits.
fn ulid_time(id: &str) -> Option<String> {
    if id.len() != 26 || id.as_bytes()[0] > b'7' {
        return None;
    }
    let mut millis = 0;
    for (i, byte) in id.bytes().enumerate() {
        let digit = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ"
            .iter()
            .position(|&b| b == byte.to_ascii_uppercase())?;
        if i < 10 {
            millis = millis * 32 + digit as i64;
        }
    }
    Some(
        DateTime::from_timestamp_millis(millis)?
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
    )
}

#[derive(Default)]
struct Existing {
    // A title may only be used once, and only if both sides are unique.
    candidates: HashMap<String, Vec<String>>,
    // The key of the episode last read from a path, when no file now carries
    // that key: the same file under a new key is the same note.
    by_path: HashMap<String, String>,
    times: HashMap<String, String>,
    deleted: HashSet<String>,
    deleted_daily: HashSet<String>,
}

impl Existing {
    fn load(conn: &Connection, scan: &Scan) -> Result<Self> {
        let files = &scan.files;
        let mut existing = Self::default();
        // A file the scan met and could not take (unreadable, not UTF-8,
        // oversize, empty for a moment during a pull, or beneath a folder
        // that would not open) still owns its episode: no other note may
        // adopt it.
        let read: HashSet<&String> = files.iter().map(|n| &n.path).collect();
        let keys: HashSet<&String> = files
            .iter()
            .filter(|n| n.date.is_none())
            .map(|n| &n.key)
            .collect();
        let mut deleted = conn.prepare("SELECT source, source_id FROM episode_tombstone WHERE source IN ('reflect.note','reflect.daily')")?;
        let mut rows = deleted.query([])?;
        while let Some(row) = rows.next()? {
            let key = row.get(1)?;
            if row.get::<_, String>(0)? == "reflect.daily" {
                existing.deleted_daily.insert(key);
            } else {
                existing.deleted.insert(key);
            }
        }
        let mut notes = conn.prepare("SELECT source_id, occurred_at, body, source_ref FROM episode WHERE source='reflect.note'")?;
        let mut rows = notes.query([])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            if !keys.contains(&key) && !existing.deleted.contains(&key) {
                let path = row.get::<_, Option<String>>(3)?;
                if path
                    .as_ref()
                    .is_some_and(|p| scan.met(p) && !read.contains(p))
                {
                    continue;
                }
                if let Some(path) = &path {
                    existing.by_path.insert(path.clone(), key.clone());
                }
                let fallback = path
                    .as_deref()
                    .unwrap_or_else(|| key.strip_prefix("path:").unwrap_or(&key));
                let name = title(&row.get::<_, String>(2)?, fallback);
                existing
                    .candidates
                    .entry(name)
                    .or_default()
                    .push(key.clone());
            }
            existing.times.insert(key, row.get(1)?);
        }
        let mut claimed = HashSet::new();
        for note in files
            .iter()
            .filter(|n| n.date.is_none() && !existing.times.contains_key(&n.key))
        {
            let name = title(note.body(), &note.path);
            if !claimed.insert(name.clone()) {
                existing.candidates.remove(&name);
            }
        }
        Ok(existing)
    }
}

pub fn sync(conn: &Connection, dir: &Path) -> Result<IngestReport> {
    let scan = scan(dir, true)?;
    crate::redact::in_savepoint(conn, "reflect_open", || import(conn, scan))
}

fn import(conn: &Connection, mut scan: Scan) -> Result<IngestReport> {
    // Directory order is arbitrary. Sort so that, of two files carrying one
    // id (a copied note), the same one is read on every sync; the other is
    // counted and left out.
    scan.files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut seen = HashSet::new();
    let mut summary = std::mem::take(&mut scan.summary);
    scan.files.retain(|n| {
        let fresh = n.date.is_some() || seen.insert(n.key.clone());
        if !fresh {
            summary.duplicate_ids += 1;
        }
        fresh
    });
    let existing = Existing::load(conn, &scan)?;
    let now = ids::now();
    let mut taken = HashSet::new();
    // A file's own path is the stronger claim on an episode, whatever order
    // the files are read in: a title match never takes one of these.
    let reserved: HashSet<String> = scan
        .files
        .iter()
        .filter(|n| n.date.is_none() && !existing.times.contains_key(&n.key))
        .filter_map(|n| existing.by_path.get(&n.path).cloned())
        .collect();
    let mut report = IngestReport::default();
    let mut daily_changes = 0;
    for note in std::mem::take(&mut scan.files) {
        let mut adopted = false;
        // Adopted and saying the same thing, spacing aside.
        let mut same_words = false;
        let mut ep = if let Some(date) = &note.date {
            // The zip importer prefixes dates. Reuse those rows and honor
            // either spelling of a deleted day.
            let legacy = format!("daily:{date}");
            if existing.deleted_daily.contains(date) || existing.deleted_daily.contains(&legacy) {
                report.tombstoned += 1;
                continue;
            }
            // One key for a day, the zip importer's: a day made here and the
            // same day in an old export are then one episode, and a deleted
            // day stays deleted whichever importer meets it next.
            let key = &legacy;
            reflect::ep(
                "reflect.daily",
                key,
                &format!("{date} 00:00:00"),
                note.body().to_owned(),
            )
        } else {
            if existing.deleted.contains(&note.key)
                || existing.deleted.contains(&format!("path:{}", note.path))
            {
                report.tombstoned += 1;
                continue;
            }
            let mut time = existing.times.get(&note.key).cloned();
            if time.is_none() {
                // The same file under a new key first, then a unique title.
                let name = title(note.body(), &note.path);
                let old = existing.by_path.get(&note.path).or_else(|| {
                    match existing.candidates.get(&name).map(Vec::as_slice) {
                        // Never one that another file's own path owns.
                        Some([old]) if !reserved.contains(old) => Some(old),
                        _ => None,
                    }
                });
                if let Some(old) = old.filter(|old| taken.insert((*old).clone())) {
                    let moved = conn.execute("UPDATE episode SET source_id=?1 WHERE source='reflect.note' AND source_id=?2",
                        params![note.key, old])?;
                    if moved == 1 {
                        time = existing.times.get(old).cloned();
                        adopted = true;
                        let before: String = conn.query_row(
                            "SELECT body FROM episode WHERE source='reflect.note' AND source_id=?1",
                            [&note.key],
                            |r| r.get(0),
                        )?;
                        same_words = before.split_whitespace().eq(note.body().split_whitespace());
                    }
                }
            }
            let time = time
                .or_else(|| ulid_time(&note.key))
                .unwrap_or_else(|| now.clone());
            reflect::ep("reflect.note", &note.key, &time, note.body().to_owned())
        };
        ep.meta = note.meta;
        ep.source_ref = Some(note.path);
        let (id, outcome) = episode::upsert_episode(conn, &ep)?;
        match outcome {
            IngestOutcome::Tombstoned => {
                report.tombstoned += 1;
                continue;
            }
            IngestOutcome::Unchanged => {
                // Hashing only the Markdown intentionally leaves vectors and
                // extraction valid for front-matter edits and renames.
                let changed = conn.execute(
                    "UPDATE episode SET meta=?2, source_ref=?3 WHERE id=?1 AND
                     (meta IS NOT ?2 OR source_ref IS NOT ?3 OR
                      NOT EXISTS (SELECT 1 FROM episode_raw WHERE episode_id=?1 AND content=?4))",
                    params![
                        id,
                        ep.meta.as_ref().map(Value::to_string),
                        ep.source_ref,
                        note.raw
                    ],
                )?;
                if changed == 0 && !adopted {
                    report.unchanged += 1;
                    continue;
                }
            }
            // An adopted note was already read by the extractor in its
            // exported form. Re-reading every one because the new app wrote
            // the same words with different spacing would refill the queue
            // with what it already holds. One edited since the export says
            // something new and is read again, here or never: after this
            // its hash matches.
            IngestOutcome::Updated if adopted && same_words => {}
            IngestOutcome::Updated => {
                conn.execute("DELETE FROM extract_state WHERE episode_id=?1", [id])?;
            }
            IngestOutcome::Inserted => {}
        }
        episode::store_raw(conn, id, &note.raw)?;
        report.captured += 1;
        if outcome != IngestOutcome::Unchanged {
            reflect::link_mentions(conn, id, &ep.body, &mut report)?;
        }
        if adopted {
            summary.adopted += 1;
        } else if outcome == IngestOutcome::Inserted {
            report.inserted += 1;
        } else {
            report.updated += 1;
        }
        if note.date.is_some() {
            daily_changes += 1;
        }
    }

    // Zip-only notes have no folder path and cannot have disappeared.
    let mut stmt = conn.prepare("SELECT source_ref FROM episode WHERE source IN ('reflect.note','reflect.daily') AND source_ref IS NOT NULL")?;
    for path in stmt.query_map([], |r| r.get::<_, String>(0))? {
        if !scan.met(&path?) {
            summary.missing += 1;
        }
    }
    let changes = report.inserted + report.updated + summary.adopted;
    for (source, count) in [
        ("reflect.daily", daily_changes),
        ("reflect.note", changes - daily_changes),
    ] {
        conn.execute(
            "INSERT INTO ingest_state (source, last_run_at, last_ok_at, items_seen)
             VALUES (?1, ?2, ?2, ?3) ON CONFLICT(source) DO UPDATE SET
             last_run_at=?2, last_ok_at=?2, items_seen=items_seen+?3, last_error=NULL",
            params![source, now, count],
        )?;
    }
    report.reflect_open = Some(summary);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ulid_requires_all_128_bits_to_be_valid() {
        assert_eq!(
            ulid_time("01jgfjjz000000000000000000").as_deref(),
            Some("2025-01-01 00:00:00")
        );
        for bad in [
            "kiln",
            "81JGFJJZ000000000000000000",
            "01JGFJJZ00000000000000000I",
            "01JGFJJZ00000000000000000",
        ] {
            assert_eq!(ulid_time(bad), None);
        }
    }

    #[test]
    fn quoted_identity_and_nested_metadata_leave_markdown_intact() {
        let raw = "---\nid: 'kiln'\nclay:\n  weight: 12\n---\n\n# Kiln\n---\n";
        let note = Note::parse("notes/Kiln.md".into(), None, raw.into());
        assert_eq!(note.key, "kiln");
        assert_eq!(note.body(), "\n# Kiln\n---\n");
        assert_eq!(
            note.meta.unwrap(),
            serde_json::json!({"clay": {"weight": 12}})
        );
        assert!(front_matter("---\nA horizontal rule\n").is_none());
    }

    #[test]
    fn zip_daily_is_reused_and_tombstoned_old_key_is_never_adopted() {
        let conn = crate::db::open_memory().unwrap();
        let root = tempfile::tempdir().unwrap();
        for (path, body) in [
            ("daily/2026-11-04.md", "# Firing"),
            ("notes/Kiln.md", "# Kiln"),
        ] {
            let file = root.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, body).unwrap();
        }
        let day = reflect::ep(
            "reflect.daily",
            "daily:2026-11-04",
            "2026-11-04 00:00:00",
            "# Old".into(),
        );
        let note = reflect::ep("reflect.note", "kiln", &ids::now(), "# Kiln".into());
        let day_id = episode::upsert_episode(&conn, &day).unwrap().0;
        let old_id = episode::upsert_episode(&conn, &note).unwrap().0;
        conn.execute(
            "INSERT INTO episode_tombstone(source,source_id) VALUES ('reflect.note','kiln')",
            [],
        )
        .unwrap();
        let r = sync(&conn, root.path()).unwrap();
        assert_eq!(r.reflect_open.unwrap().adopted, 0);
        assert_eq!(
            episode::get_episode(&conn, old_id)
                .unwrap()
                .unwrap()
                .source_id,
            "kiln"
        );
        assert_eq!(
            episode::get_episode(&conn, day_id).unwrap().unwrap().body,
            "# Firing"
        );
    }
}
