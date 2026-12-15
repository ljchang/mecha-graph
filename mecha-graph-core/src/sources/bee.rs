//! Bee source (§5.1): reads the `bee-sync` markdown corpus. Bee's native
//! fields (summaries, key takeaways, location) are mapped into the enrichment
//! envelope for free — no model call (§6). Names are bare/spoken, so Bee gets
//! no deterministic person links; the alias-scan linker (fed by calendar
//! attendee aliases) does that work.
//!
//! Bee audio is 'private' by default (§10): excluded from default retrieval.

use crate::enrich::Envelope;
use crate::episode::Episode;
use crate::error::{Error, Result};
use crate::sources::{ProposedLink, Source};
use std::path::{Path, PathBuf};

pub struct BeeSource {
    pub root: PathBuf,
}

impl BeeSource {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        BeeSource { root: root.into() }
    }

    pub fn default_root() -> PathBuf {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        PathBuf::from(home).join("bee-sync")
    }
}

#[derive(Debug, Default)]
pub struct ParsedBee {
    pub id: String,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub short_summary: String,
    pub summary: String,
    pub key_takeaways: Vec<String>,
    pub location: Option<String>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
}

/// Parse Bee's markdown conversation/daily format:
/// `# Conversation <id>` header, `- key: value` metadata, `## Section` bodies.
pub fn parse_bee_markdown(text: &str) -> Result<ParsedBee> {
    let mut out = ParsedBee::default();
    let mut section = String::new();
    let mut section_buf: Vec<&str> = Vec::new();

    let flush = |out: &mut ParsedBee, section: &str, buf: &[&str]| {
        let body = buf.join("\n").trim().to_string();
        match section {
            "Short Summary" => out.short_summary = body,
            "Summary" => out.summary = body,
            "Primary Location" => {
                // "- 1 Sample Ln, ..., Freedonia (12.34500, -67.89000)"
                for line in buf {
                    let line = line.trim().trim_start_matches("- ");
                    if line.starts_with("created_at:") {
                        continue;
                    }
                    if line.is_empty() {
                        continue;
                    }
                    if let Some(open) = line.rfind('(') {
                        let coords = line[open + 1..].trim_end_matches(')');
                        let parts: Vec<&str> = coords.split(',').map(|s| s.trim()).collect();
                        if parts.len() == 2 {
                            out.lat = parts[0].parse().ok();
                            out.lon = parts[1].parse().ok();
                        }
                        out.location = Some(line[..open].trim().to_string());
                    } else {
                        out.location = Some(line.to_string());
                    }
                    break;
                }
            }
            _ => {}
        }
    };

    for line in text.lines() {
        if let Some(h) = line.strip_prefix("# ") {
            // "# Conversation 1234567" | "# Daily Summary — 2025-07-17"
            if let Some(id) = h.strip_prefix("Conversation ") {
                out.id = id.trim().to_string();
            }
            continue;
        }
        if let Some(h) = line.strip_prefix("## ") {
            flush(&mut out, &section, &section_buf);
            section = h.trim().to_string();
            section_buf.clear();
            continue;
        }
        if section.is_empty() {
            // Metadata block.
            let line = line.trim().trim_start_matches("- ");
            if let Some(v) = line.strip_prefix("start_time: ") {
                out.start_time = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("end_time: ") {
                out.end_time = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("id: ") {
                if out.id.is_empty() {
                    out.id = v.trim().to_string();
                }
            } else if let Some(v) = line.strip_prefix("date_time: ") {
                if out.start_time.is_none() {
                    out.start_time = Some(v.trim().to_string());
                }
            }
        } else {
            section_buf.push(line);
        }
    }
    flush(&mut out, &section, &section_buf);

    // Key takeaways live inside the Summary section as bullets under
    // "### Key Takeaways" (or "# Key Takeaways" in daily files).
    let mut in_takeaways = false;
    for line in out.summary.clone().lines() {
        let t = line.trim();
        if t.trim_start_matches('#').trim() == "Key Takeaways" {
            in_takeaways = true;
            continue;
        }
        if in_takeaways {
            if t.starts_with('#') {
                in_takeaways = false;
            } else if let Some(item) = t.strip_prefix("*").or_else(|| t.strip_prefix("-")) {
                let item = item.trim().to_string();
                if !item.is_empty() {
                    out.key_takeaways.push(item);
                }
            }
        }
    }

    if out.id.is_empty() {
        return Err(Error::Parse("bee file has no id".into()));
    }
    Ok(out)
}

/// ISO8601 (`2026-01-05T09:12:04.100Z`) → SQLite datetime.
fn iso_to_sqlite(iso: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|dt| dt.naive_utc().format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|_| iso.replace('T', " ").chars().take(19).collect())
}

fn parse_file(path: &Path, source: &str) -> Result<Option<(Episode, Envelope)>> {
    let text = std::fs::read_to_string(path)?;
    let parsed = match parse_bee_markdown(&text) {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };

    let occurred_at = parsed
        .start_time
        .as_deref()
        .map(iso_to_sqlite)
        .unwrap_or_default();
    if occurred_at.is_empty() {
        return Ok(None);
    }

    // The graph holds distilled knowledge (§2, rule 3): summaries, not the
    // full transcription. source_ref points back at the raw file.
    let mut body = String::new();
    if !parsed.short_summary.is_empty() {
        body.push_str(&parsed.short_summary);
        body.push_str("\n\n");
    }
    body.push_str(&parsed.summary);
    if body.trim().is_empty() {
        return Ok(None);
    }

    let envelope = Envelope {
        summary: if parsed.short_summary.is_empty() {
            parsed.summary.chars().take(400).collect()
        } else {
            parsed.short_summary.clone()
        },
        key_points: parsed.key_takeaways.clone(),
        sensitivity: "private".into(),
        ..Default::default()
    };

    let episode = Episode {
        id: 0,
        uid: String::new(),
        source: source.to_string(),
        source_id: parsed.id.clone(),
        source_ref: Some(path.to_string_lossy().to_string()),
        body: body.trim().to_string(),
        occurred_at,
        occurred_end: parsed.end_time.as_deref().map(iso_to_sqlite),
        ingested_at: String::new(),
        lat: parsed.lat,
        lon: parsed.lon,
        location: parsed.location.clone(),
        sensitivity: "private".into(),
        scope_id: None,
        meta: None,
        // Full markdown incl. Transcriptions — the capture archive that makes
        // delete-after-ingest lossless.
        raw: Some(text.clone()),
    };
    Ok(Some((episode, envelope)))
}

impl BeeSource {
    fn collect(&self, subdir: &str, source: &str, since: Option<&str>) -> Result<Vec<Episode>> {
        let dir = self.root.join(subdir);
        let mut out = Vec::new();
        if !dir.exists() {
            return Ok(out);
        }
        // Layout: <root>/<subdir>/<YYYY-MM-DD>/<id>.md
        let mut day_dirs: Vec<PathBuf> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        day_dirs.sort();

        for day in day_dirs {
            // Cheap date-level cursor: skip whole days before `since`.
            if let (Some(s), Some(name)) = (since, day.file_name().and_then(|n| n.to_str())) {
                if name < &s[..10.min(s.len())] {
                    continue;
                }
            }
            let mut files: Vec<PathBuf> = std::fs::read_dir(&day)?
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "md"))
                .collect();
            files.sort();
            for f in files {
                if let Some((ep, _env)) = parse_file(&f, source)? {
                    out.push(ep);
                }
            }
        }
        Ok(out)
    }
}

impl Source for BeeSource {
    fn id(&self) -> &'static str {
        "bee"
    }

    fn fetch(&self, since: Option<&str>) -> Result<Vec<Episode>> {
        let mut eps = self.collect("conversations", "bee.conversation", since)?;
        eps.extend(self.collect("daily", "bee.daily", since)?);
        Ok(eps)
    }

    /// Bee identifies people by bare spoken names (★☆☆☆☆, §5.1) — nothing is
    /// deterministic here. Person linking happens via the alias-scan tier.
    fn deterministic_links(&self, _ep: &Episode) -> Vec<ProposedLink> {
        vec![]
    }

    /// Each conversation/daily is its own markdown file → safe to delete
    /// individually under capture_delete retention.
    fn per_episode_files(&self) -> bool {
        true
    }
}

// ─── Streaming mode: API → encrypted DB, no plaintext mirror ─────────────────

/// Streaming Bee ingest (`mode = "stream"`): pulls conversations + dailies
/// straight from the Bee CLI's JSON output into the (encrypted) DB. Plaintext
/// never touches disk; the full JSON record is archived to `episode_raw`.
/// Makes the `~/bee-sync` markdown mirror optional entirely.
pub fn fetch_stream(since: Option<&str>) -> Result<Vec<Episode>> {
    let mut out = Vec::new();
    out.extend(stream_list("conversations", since)?);
    out.extend(stream_list("daily", since)?);
    Ok(out)
}

fn epoch_ms_to_sqlite(v: &serde_json::Value) -> Option<String> {
    // Bee emits epoch-ms numbers or ISO strings depending on endpoint.
    if let Some(ms) = v.as_i64() {
        return chrono::DateTime::from_timestamp(ms / 1000, 0)
            .map(|dt| dt.naive_utc().format("%Y-%m-%d %H:%M:%S").to_string());
    }
    v.as_str().map(iso_to_sqlite)
}

fn stream_list(endpoint: &str, since: Option<&str>) -> Result<Vec<Episode>> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    // Pages are newest-first; stop once a whole page is older than `since`.
    'pages: for _page in 0..200 {
        let mut cmd = std::process::Command::new("bee");
        cmd.args([endpoint, "list", "--limit", "100", "--json"]);
        if let Some(c) = &cursor {
            cmd.args(["--cursor", c]);
        }
        let output = cmd
            .output()
            .map_err(|e| Error::Other(format!("bee CLI not runnable: {e}")))?;
        if !output.status.success() {
            return Err(Error::Other(format!(
                "bee {endpoint} list failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        let body: serde_json::Value = serde_json::from_slice(&output.stdout)
            .map_err(|e| Error::Parse(format!("bee {endpoint} json: {e}")))?;
        let items = body
            .get("conversations")
            .or_else(|| body.get("daily_summaries"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if items.is_empty() {
            break;
        }

        let mut all_old = true;
        for item in &items {
            let (source, occurred_at, occurred_end, body_text, lat, lon, location) =
                if endpoint == "conversations" {
                    let occurred = item.get("start_time").and_then(epoch_ms_to_sqlite);
                    let end = item.get("end_time").and_then(epoch_ms_to_sqlite);
                    let short = item["short_summary"].as_str().unwrap_or_default();
                    let summary = item["summary"].as_str().unwrap_or_default();
                    let loc = item.get("primary_location");
                    (
                        "bee.conversation",
                        occurred,
                        end,
                        format!("{short}\n\n{summary}").trim().to_string(),
                        loc.and_then(|l| l["latitude"].as_f64()),
                        loc.and_then(|l| l["longitude"].as_f64()),
                        loc.and_then(|l| l["address"].as_str())
                            .map(|s| s.to_string()),
                    )
                } else {
                    let occurred = item.get("date_time").and_then(epoch_ms_to_sqlite);
                    let short = item["short_summary"].as_str().unwrap_or_default();
                    let summary = item["summary"].as_str().unwrap_or_default();
                    (
                        "bee.daily",
                        occurred,
                        None,
                        format!("{short}\n\n{summary}").trim().to_string(),
                        None,
                        None,
                        None,
                    )
                };

            let Some(occurred_at) = occurred_at else {
                continue;
            };
            let id = item["id"]
                .as_i64()
                .map(|i| i.to_string())
                .or_else(|| item["id"].as_str().map(|s| s.to_string()));
            let Some(id) = id else { continue };
            if body_text.is_empty() {
                continue;
            }

            if let Some(s) = since {
                if occurred_at.as_str() <= s {
                    continue;
                }
            }
            all_old = false;

            out.push(Episode {
                id: 0,
                uid: String::new(),
                source: source.into(),
                source_id: id,
                source_ref: None, // no file — the archive IS the raw
                body: body_text,
                occurred_at,
                occurred_end,
                ingested_at: String::new(),
                lat,
                lon,
                location,
                sensitivity: "private".into(),
                scope_id: None,
                meta: None,
                // Full API record, verbatim, into the encrypted archive.
                raw: Some(item.to_string()),
            });
        }

        if all_old && since.is_some() {
            break 'pages; // everything on this page predates the cursor
        }
        cursor = body["next_cursor"].as_str().map(|s| s.to_string());
        if cursor.is_none() {
            break;
        }
    }
    Ok(out)
}

/// Pull "Key Takeaways" bullets out of a Bee summary (markdown headings).
fn extract_takeaways(summary: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_takeaways = false;
    for line in summary.lines() {
        let t = line.trim();
        if t.trim_start_matches('#').trim() == "Key Takeaways" {
            in_takeaways = true;
            continue;
        }
        if in_takeaways {
            if t.starts_with('#') {
                in_takeaways = false;
            } else if let Some(item) = t.strip_prefix('*').or_else(|| t.strip_prefix('-')) {
                let item = item.trim().to_string();
                if !item.is_empty() {
                    out.push(item);
                }
            }
        }
    }
    out
}

/// Enrichment for stream-mode episodes: map the archived JSON record into the
/// envelope. (Stream episodes have no source_ref; their raw is the API JSON.)
pub fn enrich_from_stream(conn: &rusqlite::Connection) -> Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT e.id FROM episode e
         WHERE e.source IN ('bee.conversation','bee.daily')
           AND e.source_ref IS NULL
           AND e.id NOT IN (SELECT episode_id FROM episode_enrichment)",
    )?;
    let ids: Vec<i64> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;

    let mut n = 0;
    for episode_id in ids {
        let Some(raw) = crate::episode::get_raw(conn, episode_id)? else {
            continue;
        };
        let Ok(item) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let short = item["short_summary"].as_str().unwrap_or_default();
        let summary = item["summary"].as_str().unwrap_or_default();
        let envelope = Envelope {
            summary: if short.is_empty() {
                summary.chars().take(400).collect()
            } else {
                short.to_string()
            },
            key_points: extract_takeaways(summary),
            sensitivity: "private".into(),
            ..Default::default()
        };
        crate::enrich::store_enrichment(conn, episode_id, &envelope, "bee-native")?;
        n += 1;
    }
    Ok(n)
}

/// Adapter so the streaming path runs through the standard ingest driver.
pub struct BeeStreamSource;

impl Source for BeeStreamSource {
    fn id(&self) -> &'static str {
        "bee"
    }
    fn fetch(&self, since: Option<&str>) -> Result<Vec<Episode>> {
        fetch_stream(since)
    }
    fn deterministic_links(&self, _ep: &Episode) -> Vec<ProposedLink> {
        vec![]
    }
}

/// Free enrichment for Bee episodes already in the DB: map native fields into
/// the envelope without any model call (§6).
///
/// Reads the source file when present, and falls back to the `episode_raw`
/// capture archive when it has been deleted (capture_delete retention) — so
/// re-enrichment keeps working after the plaintext files are gone.
pub fn enrich_from_native(conn: &rusqlite::Connection, root: &Path) -> Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT e.id, e.source_ref FROM episode e
         WHERE e.source IN ('bee.conversation','bee.daily')
           AND e.source_ref IS NOT NULL
           AND e.id NOT IN (SELECT episode_id FROM episode_enrichment)",
    )?;
    let rows: Vec<(i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;

    let mut n = 0;
    for (episode_id, source_ref) in rows {
        let path = PathBuf::from(&source_ref);
        let path = if path.is_absolute() {
            path
        } else {
            root.join(path)
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => Some(t),
            Err(_) => crate::episode::get_raw(conn, episode_id)?, // archive fallback
        };
        let Some(text) = text else { continue };
        if let Ok(parsed) = parse_bee_markdown(&text) {
            let envelope = Envelope {
                summary: if parsed.short_summary.is_empty() {
                    parsed.summary.chars().take(400).collect()
                } else {
                    parsed.short_summary.clone()
                },
                key_points: parsed.key_takeaways.clone(),
                sensitivity: "private".into(),
                ..Default::default()
            };
            crate::enrich::store_enrichment(conn, episode_id, &envelope, "bee-native")?;
            n += 1;
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"# Conversation 1234567

- start_time: 2026-01-05T09:12:04.100Z
- end_time: 2026-01-05T09:20:11.900Z
- device_type: apple_watch
- state: COMPLETED

## Short Summary

Steady progress in the vegetable garden

## Summary

Here's a summary:

### Key Takeaways
*   The tomato seedlings are hardening off well.
*   Raised beds are outperforming the border plot.

### Detail
You spent time planning the spring planting.

## Primary Location

- 1 Sample Ln, Port Exemplar, Cascadia County, 00001, Freedonia (12.34500, -67.89000)
- created_at: 2026-01-05T09:20:12.500Z
"#;

    #[test]
    fn test_parse_bee_markdown() {
        let p = parse_bee_markdown(SAMPLE).unwrap();
        assert_eq!(p.id, "1234567");
        assert_eq!(p.start_time.as_deref(), Some("2026-01-05T09:12:04.100Z"));
        assert_eq!(p.short_summary, "Steady progress in the vegetable garden");
        assert_eq!(p.key_takeaways.len(), 2);
        assert!((p.lat.unwrap() - 12.34500).abs() < 1e-6);
        assert!((p.lon.unwrap() - -67.89000).abs() < 1e-6);
        assert!(p.location.unwrap().starts_with("1 Sample Ln"));
    }

    #[test]
    fn test_iso_to_sqlite() {
        assert_eq!(
            iso_to_sqlite("2026-01-05T09:12:04.100Z"),
            "2026-01-05 09:12:04"
        );
    }

    #[test]
    fn test_capture_delete_archives_then_deletes_and_reenriches() {
        use crate::sources::{ingest_with, Retention};
        let conn = crate::db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let day = dir.path().join("conversations").join("2025-07-23");
        std::fs::create_dir_all(&day).unwrap();
        let file = day.join("1234567.md");
        std::fs::write(&file, SAMPLE).unwrap();

        let src = BeeSource::new(dir.path());
        let report = ingest_with(&conn, &src, None, Retention::CaptureDelete).unwrap();
        assert_eq!(report.inserted, 1);
        assert_eq!(report.captured, 1);
        assert_eq!(report.deleted_files, 1);
        assert!(!file.exists(), "plaintext source file must be gone");

        // The archive holds the FULL original file, inside the DB.
        let raw = crate::episode::get_raw(&conn, 1)
            .unwrap()
            .expect("raw archived");
        assert_eq!(raw, SAMPLE);

        // Re-enrichment still works with the file deleted (archive fallback) —
        // the user's requirement: we can update after ingesting.
        conn.execute("DELETE FROM episode_enrichment", []).unwrap();
        let n = enrich_from_native(&conn, dir.path()).unwrap();
        assert_eq!(n, 1, "re-enrichment from episode_raw after file deletion");
        let env = crate::enrich::get_enrichment(&conn, 1).unwrap().unwrap();
        assert_eq!(env.summary, "Steady progress in the vegetable garden");
        assert_eq!(env.key_points.len(), 2);
    }
}
