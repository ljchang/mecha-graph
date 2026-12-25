//! Weekly review as a query, not a ritual (§8.4), plus boot-injection
//! MEMORY.md generation (§8.3).

use crate::error::{Error, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

/// Task lifecycle (task_detail.status). Order is the display/cycle order:
/// actionable first, terminal last.
pub const TASK_STATUSES: &[&str] = &[
    "working",
    "next",
    "inbox",
    "scheduled",
    "waiting",
    "done",
    "dropped",
];
pub const TASK_SHAPES: &[&str] = &[
    "list-item",
    "reach-someone",
    "assemble-and-draft",
    "look-up",
    "decide",
    "wait-for",
    "owner-only",
    "unknown",
];
pub const TASK_LANES: &[&str] = &["yours", "mecha", "shared"];

#[derive(Debug, Clone, Serialize)]
pub struct TaskItem {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub evidence_off: bool,
    pub node_id: String,
    pub name: String,
    pub status: String,
    pub notes: Option<String>,
    pub now: bool,
    pub shape: Option<String>,
    pub lane: Option<String>,
    pub task_type: String,
    pub due_at: Option<String>,
    pub defer_until: Option<String>,
    pub context_tag: Option<String>,
    pub completed_at: Option<String>,
    /// Parent project name (task_detail.parent_id), if any.
    pub project: Option<String>,
    /// The parent project's node id — the same `task_detail.parent_id`
    /// `project` is the name of. Carried beside the name because a name is
    /// prose (it has spaces, and two nodes can share one) and a consumer
    /// that records *which* project a task served needs the pointer the
    /// board minted: mecha's goal record cites `project:<node id>` and
    /// refuses an id with whitespace in it, so the name alone could never be
    /// cited. Absent exactly when `project` is.
    pub project_id: Option<String>,
    pub project_listed: bool,
    pub project_rank: Option<i64>,
    pub project_position: Option<usize>,
    pub last_activity_at: String,
    pub parked_at: Option<String>,
    pub parked_by: Option<String>,
    pub project_layout: Option<String>,
    /// Who this waits on (live `waiting_on` fact), if anyone.
    pub waiting_on: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_on_evidence: Option<crate::trust::LabeledEvidence>,
    /// Who held it before — names from `waiting_on` facts that have been
    /// closed in valid time, newest first.
    ///
    /// Without this a task on somebody's card through a *closed* claim
    /// renders with `waiting_on: null` and `about: []`, so nothing on it says
    /// why it is there. That is the case the entity filter exists for: on any
    /// graph that predates `about`, a closed `waiting_on` is the only reason
    /// a finished task appears under anyone. A row whose presence has no
    /// visible cause reads like a bug in the filter.
    pub previously_waiting_on: Vec<String>,
    pub previously_waiting_on_evidence: Vec<crate::trust::LabeledEvidence>,
    /// The model's `when` when it could not be read as a date, verbatim.
    ///
    /// The task exists and has no due date; this says why, on the task, where
    /// whoever accepted it will see it. It was an `eprintln!`, which the TUI's
    /// alternate screen swallows — and the TUI is the surface that accepts
    /// commitments.
    pub unreadable_when: Option<String>,
    /// The agent conversation that worked this task, if one has.
    ///
    /// An **attribute, not an edge**, and the distinction was argued rather
    /// than defaulted to. The obvious alternative is a fact pointing at the
    /// session's episode — but an episode is evidence of what happened, so it
    /// exists only after the run *and* only if the distiller judged the run
    /// worth remembering, which it deliberately does not for "smoke tests,
    /// one-line lookups, greetings, aborted or purely mechanical runs". Those
    /// are exactly the runs a person most wants to click back into, so an
    /// edge-based link would be missing precisely where it is needed.
    ///
    /// It is also the more general of the two: the episode's idempotence key
    /// *is* the session id, so holding this finds the episode too, whenever
    /// one appears. The edge remains available later as an addition — it
    /// answers a different question (traversal and provenance) and so cannot
    /// disagree with this one.
    pub session: Option<String>,
    /// The entities this task is *about* — a permanent association, and what
    /// makes a *completed* task still findable under the person it concerned.
    ///
    /// Deliberately a different predicate from [`TaskItem::waiting_on`],
    /// because the two have different lifetimes and one field cannot carry
    /// both. `waiting_on` is a live claim about who holds the ball *now*, so
    /// closing the task closes the fact — it stopped being true in the world.
    /// `about` is what the task concerned, which finishing it does not
    /// change. Collapsing them into one predicate forces a choice between a
    /// person's card carrying stale "waiting on" claims forever and their
    /// finished work becoming unfindable. Keeping them apart is what lets
    /// both be right.
    pub about: Vec<TaskAbout>,
    /// When the task was captured (`nodes.created_at`) — the "added" sort a
    /// board offers beside the due date. Already what the board's own order
    /// falls back to; carried so a consumer can sort by it.
    pub created_at: Option<String>,
    /// The owner's manual place for this task among the others, when they
    /// have dragged it: lower sorts first. A **property, not a column**, the
    /// same way `session` is: it is presentation the owner sets, read by
    /// nothing in the graph, and a migration for it would be a schema change
    /// for one consumer's view. Written only by the owner's lane
    /// ([`set_task_position`], the `task-position` CLI verb), never through
    /// `kg_task_update` — a model has no business rearranging someone's list.
    pub position: Option<f64>,
    /// What the task was captured *from* — the email that asked, the
    /// stranger's request, the conversation it fell out of. See
    /// [`set_task_captured_from`] for the shape and why it is a pointer.
    ///
    /// Absent when there is none, and that is the honest answer rather than a
    /// gap: a task typed into the board was captured *here*, so a
    /// `{"kind": "manual"}` placeholder would be a link that goes nowhere. A
    /// surface shows the way back only when there is one. Same rule as
    /// [`TaskItem::session`], one field over.
    pub captured_from: Option<serde_json::Value>,
}

/// One entity a task is filed under. Acceptance and evidence are independent.
/// Direct MCP links have `unreviewed: false` and start unverified.
///
/// `unreviewed` exists because the title scan files associations at tier
/// `shadow`, and "inference is served, never asserted" is only kept if the
/// label survives to the surface. It did not: `task_json` carried a bare
/// name, and the `facts` block on the same response deliberately excludes
/// these predicates, so a scanned guess and a human's assertion rendered
/// identically with no tier anywhere in the payload. A reader cannot check
/// what it is not told.
#[derive(Debug, Clone, Serialize)]
pub struct TaskAbout {
    #[serde(flatten)]
    pub evidence: crate::trust::FactEvidence,
    pub name: String,
    /// True while the association sits at any tier other than `reviewed`.
    /// Fail-closed, matching `Fact::is_shadow`: a tier this build has never
    /// heard of reads as unvetted rather than as fine.
    pub unreviewed: bool,
}

/// MCP task tools have no caller-supplied proposer. Their links are agent
/// assertions even when the task itself was captured by the owner.
pub const TASK_AGENT: &str = "agent:task";

/// The predicates that associate a task with an entity, for the purposes of
/// "show me this person's tasks".
///
/// All three are real edges (`object_id` set), so all three traverse. They
/// differ in what they claim, and the entity filter deliberately unions them
/// rather than making a caller pick: someone asking "what is open and closed
/// for Nadia" does not mean "…but only the ones where she holds the ball".
pub const TASK_ENTITY_PREDICATES: &[&str] = &["about", "waiting_on", "assigned_to"];

/// The subset whose *history* counts, not just its live rows.
///
/// The filter has to treat a closed `waiting_on` and a closed `about`
/// differently, because the same mechanism (`valid_to`) is written by two
/// operations that mean opposite things:
///
/// - `set_task_status` closes `waiting_on` **automatically**, because
///   finishing the work ends the obligation. The task was still theirs, so
///   history has to count or a finished task vanishes from the person it was
///   finished for.
/// - `remove_task_about` closes `about` **because a human said so** — this
///   is not filed here. Counting that history would make an explicit unfile
///   a no-op that still reported success.
///
/// So closure is temporal for one and editorial for the other, and only the
/// temporal kind is history worth honouring. `assigned_to` sits with `about`:
/// nothing closes it on its own, so a closed one was somebody's decision.
const HISTORICAL_TASK_PREDICATES: &[&str] = &["waiting_on"];

/// Names inside a `group_concat` are joined on ASCII unit separator rather
/// than a comma, because a node name may contain a comma and splitting on
/// one would quietly saw a person in half.
const NAME_SEP: char = '\u{1f}';
/// And name from tier inside one entry, on record separator — same reason,
/// one level down.
const FIELD_SEP: char = '\u{1e}';

/// All tasks, actionable statuses first then by due date. `include_closed`
/// adds done/dropped (newest completions first within their group).
pub fn list_tasks(conn: &Connection, include_closed: bool) -> Result<Vec<TaskItem>> {
    task_board(conn, include_closed, None, None, None)
}

/// One task, rendered exactly as the board renders it.
///
/// The two MCP echoes were reading the WHOLE board to keep a single row —
/// and this branch gave that query two more correlated subqueries per row,
/// so the cost of one `kg_task_create` had come to scale with the size of
/// the board. Sharing one renderer is right; sharing it by materialising
/// everything is not.
pub fn get_task(conn: &Connection, node_id: &str) -> Result<Option<TaskItem>> {
    Ok(
        list_tasks_filtered(conn, true, None, Some(node_id), None, None, true)?
            .into_iter()
            .next(),
    )
}

/// Every task associated with one entity, open and closed, newest completion
/// first within each status group. `entity` is a node **id** — resolve a name
/// through [`crate::graph::resolve_entity`] first, so an unknown name is an
/// error the caller can report rather than an empty board that reads like
/// "this person has no tasks".
pub fn tasks_for_entity(
    conn: &Connection,
    entity_id: &str,
    include_closed: bool,
) -> Result<Vec<TaskItem>> {
    task_board(conn, include_closed, Some(entity_id), None, None)
}

/// An explicit status list narrows the board. Older clients can keep
/// asking for exactly the statuses they know.
pub fn task_board(
    conn: &Connection,
    include_closed: bool,
    entity_id: Option<&str>,
    statuses: Option<&[String]>,
    now: Option<bool>,
) -> Result<Vec<TaskItem>> {
    task_board_with_parked(conn, include_closed, entity_id, statuses, now, false)
}

pub fn task_board_with_parked(
    conn: &Connection,
    include_closed: bool,
    entity_id: Option<&str>,
    statuses: Option<&[String]>,
    now: Option<bool>,
    include_parked: bool,
) -> Result<Vec<TaskItem>> {
    for status in statuses.unwrap_or_default() {
        validate_status(status)?;
    }
    list_tasks_filtered(
        conn,
        include_closed,
        entity_id,
        None,
        statuses,
        now,
        include_parked,
    )
}

/// The one task query, with the entity filter as a parameter rather than a
/// second SQL string.
///
/// Written as `?2 IS NULL OR …` so the filtered and unfiltered boards are
/// *literally the same statement*. Two queries would drift: the board grew a
/// `defer_until` column and an ordering rule the hard way, and a parallel
/// entity query would have had to grow them again, from memory, correctly.
fn list_tasks_filtered(
    conn: &Connection,
    include_closed: bool,
    entity_id: Option<&str>,
    only_task: Option<&str>,
    statuses: Option<&[String]>,
    now: Option<bool>,
    include_parked: bool,
) -> Result<Vec<TaskItem>> {
    // The predicate list is interpolated rather than bound because SQLite has
    // no array parameter. It is a private `const` of string literals, never
    // caller input, so there is nothing here for a caller to inject.
    let quoted = |set: &[&str]| {
        set.iter()
            .map(|p| format!("'{p}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let predicates = quoted(TASK_ENTITY_PREDICATES);
    let historical = quoted(HISTORICAL_TASK_PREDICATES);
    let order = TASK_STATUSES
        .iter()
        .enumerate()
        .map(|(i, status)| format!("WHEN '{status}' THEN {i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let statuses = statuses.map(serde_json::to_string).transpose()?;
    let sql = format!(
        "SELECT n.id, n.name, td.status, td.task_type, td.due_at, td.defer_until,
                td.context_tag, td.completed_at,
                json_extract(n.properties, '$.session'),
                json_extract(n.properties, '$.captured_from'),
                json_extract(n.properties, '$.unreadable_when'),
                p.name,
                (SELECT f.id || char(30) || f.tier || char(30) || pn.name FROM fact_current f JOIN nodes pn ON pn.id = f.object_id
                 WHERE f.subject_id = n.id AND f.predicate = 'waiting_on' LIMIT 1),
                -- Name and tier together, so the reviewed flag cannot be lost
                -- between the two columns that would otherwise carry them.
                (SELECT group_concat(af.id || char(30) || af.tier || char(30) || an.name, char(31))
                 FROM fact_current af
                 JOIN nodes an ON an.id = af.object_id
                 WHERE af.subject_id = n.id AND af.predicate = 'about'),
                -- Closed-but-true `waiting_on`, which is why a finished task
                -- is on somebody's card at all. `invalidated_at IS NULL`
                -- keeps a retracted claim out: that one was corrected, and
                -- naming the person it was corrected away from would put
                -- them back on the card the retraction removed them from.
                -- The ORDER BY has to be INSIDE a subquery, not beside the
                -- aggregate: an ORDER BY next to `group_concat` orders the
                -- one result row, which is a no-op, so the newest-first the
                -- doc promises was not happening and only a second closed
                -- claim would have shown it.
                (SELECT group_concat(name, char(31)) FROM (
                   SELECT pf.id || char(30) || pf.tier || char(30) || pn.name AS name, MAX(pf.valid_to) AS last_held
                   FROM fact pf
                   JOIN nodes pn ON pn.id = pf.object_id
                   WHERE pf.subject_id = n.id AND pf.predicate = 'waiting_on'
                     AND pf.polarity = 'positive'
                     AND pf.valid_to IS NOT NULL AND pf.invalidated_at IS NULL
                   -- One entry per person, not per closed row: a task handed
                   -- back and forth listed the same holder repeatedly, and
                   -- this reads as a list of people rather than of events.
                   GROUP BY pn.id
                   ORDER BY last_held DESC)),
                -- The parent's id beside its name (which is column 11):
                -- appended last, at column 15, so no earlier index moves —
                -- and from the SAME join as the name, never the raw column,
                -- so the two are absent together: a `parent_id` whose node
                -- row is gone (a store restored with foreign keys off) is
                -- handed out by neither, where the raw column minted a
                -- pointer to nothing for a consumer to cite (found on
                -- review). The survey reads the raw column and reports it.
                p.id,
                -- Appended after column 15, so no earlier index moves.
                n.created_at,
                -- A number only: json_extract hands a JSON boolean back as
                -- 1 or 0, which would read as a real, early placement.
                CASE WHEN json_type(n.properties, '$.position') IN ('integer', 'real')
                     THEN json_extract(n.properties, '$.position') END,
                td.notes, td.now, td.shape, td.lane,
                pd.listed_at IS NOT NULL, pd.rank, pd.layout,
                a.last_activity_at, td.parked_at, td.parked_by
         FROM nodes n JOIN task_detail td ON td.node_id = n.id
         JOIN task_activity a ON a.node_id=td.node_id
         LEFT JOIN nodes p ON p.id = td.parent_id
         LEFT JOIN project_detail pd ON pd.node_id = p.id AND pd.listed_at IS NOT NULL
         WHERE (?1 OR td.status NOT IN ('done','dropped'))
           AND (?3 IS NULL OR n.id = ?3)
           AND (?4 IS NULL OR td.status IN (SELECT value FROM json_each(?4)))
           AND (?5 IS NULL OR td.now = ?5)
           AND (?6 OR td.parked_at IS NULL)
           AND (?2 IS NULL
                OR td.parent_id = ?2
                -- `fact`, not `fact_current`, and the difference is the whole
                -- feature. `fact_current` hides anything with `valid_to` set,
                -- which is exactly what closing a task writes onto its
                -- `waiting_on` — so filtering on it would make a finished
                -- task vanish from the person it was finished for, at the
                -- moment it was finished. That is the capability this query
                -- exists to provide, deleted by the close that enables it.
                --
                -- ...but only for the predicates whose closure is TEMPORAL.
                -- `valid_to` is written by two operations that mean opposite
                -- things: completing a task closes `waiting_on` on its own
                -- (the work ended; it was still theirs), while
                -- `remove_task_about` closes `about` because a human said it
                -- is not filed here. Honouring history for both made an
                -- explicit unfile a no-op that still answered `updated`. So
                -- an editorial close must hide the row and a temporal one
                -- must not, and the predicate is what tells them apart.
                --
                -- `invalidated_at IS NULL` applies to every predicate, and is
                -- a third case again: `valid_to` means the association ENDED,
                -- `invalidated_at` means it was NEVER TRUE, and a refuted
                -- association must not go on filing the task under someone a
                -- human already said it did not belong to.
                --
                -- And `polarity = 'positive'`, which is what `fact_current`
                -- was doing and the easiest thing to lose on the way out of
                -- it. V013 names GTD as a consumer and says a negative edge
                -- in traversal would be a bug: a correction that denies an
                -- association with no replacement supersedes the positive and
                -- writes a live NEGATIVE in its place, so without this the
                -- denial itself is what keeps the task filed under the person
                -- it was denied for.
                OR EXISTS (SELECT 1 FROM fact ef
                           WHERE ef.subject_id = n.id AND ef.object_id = ?2
                             AND ef.invalidated_at IS NULL
                             AND ef.polarity = 'positive'
                             AND ef.predicate IN ({predicates})
                             AND (ef.valid_to IS NULL
                                  OR ef.predicate IN ({historical}))))
         ORDER BY CASE td.status {order} ELSE 99 END,
                  td.due_at IS NULL, td.due_at ASC,
                  td.completed_at DESC, n.created_at ASC"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    // Carry ids inside each packed field so same-named links cannot
    // exchange evidence. Resolve the board in a single batch.
    let mut links = Vec::new();
    let filters = params![
        include_closed,
        entity_id,
        only_task,
        statuses,
        now,
        include_parked
    ];
    let mut tasks = stmt
        .query_map(filters, |r| {
            let mut unpack = |s: &str| {
                let (id, name) = s.split_once(FIELD_SEP).unwrap_or(("", s));
                let (tier, name) = name.split_once(FIELD_SEP).unwrap_or(("", name));
                links.push((id.parse::<i64>().unwrap_or_default(), tier.to_owned()));
                (name.to_owned(), tier != "reviewed")
            };
            let waiting_on = r.get::<_, Option<String>>(12)?.map(|v| unpack(&v).0);
            let about = r
                .get::<_, Option<String>>(13)?
                .iter()
                .flat_map(|s| s.split(NAME_SEP))
                .map(|entry| {
                    let (name, unreviewed) = unpack(entry);
                    TaskAbout {
                        name,
                        unreviewed,
                        evidence: Default::default(),
                    }
                })
                .collect();
            let previously_waiting_on = r
                .get::<_, Option<String>>(14)?
                .iter()
                .flat_map(|s| s.split(NAME_SEP))
                .map(|v| unpack(v).0)
                .collect();
            Ok(TaskItem {
                evidence_off: false,
                node_id: r.get(0)?,
                name: r.get(1)?,
                status: r.get(2)?,
                task_type: r.get(3)?,
                due_at: r.get(4)?,
                defer_until: r.get(5)?,
                context_tag: r.get(6)?,
                completed_at: r.get(7)?,
                session: r.get(8)?,
                // `json_extract` hands back an object as a TEXT of JSON, so
                // it is re-parsed here rather than passed on as a string —
                // a caller handed `"{\"kind\":\"mail\"}"` would have to
                // parse it itself, and one of them would forget.
                captured_from: r
                    .get::<_, Option<String>>(9)?
                    .and_then(|raw| serde_json::from_str(&raw).ok()),
                unreadable_when: r.get(10)?,
                project: r.get(11)?,
                waiting_on,
                waiting_on_evidence: None,
                about,
                previously_waiting_on,
                previously_waiting_on_evidence: Vec::new(),
                project_id: r.get(15)?,
                project_listed: r.get(22)?,
                project_rank: r.get(23)?,
                project_position: None,
                last_activity_at: r.get(25)?,
                parked_at: r.get(26)?,
                parked_by: r
                    .get::<_, Option<String>>(27)?
                    .map(|s| closed_actor(Some(&s)).to_owned()),
                project_layout: r
                    .get::<_, Option<String>>(24)?
                    .map(|s| read_task_word(s, crate::projects::LAYOUTS)),
                created_at: r.get(16)?,
                // A number or NULL by construction (the `CASE` in the query
                // makes a hand-edited non-number NULL, i.e. unplaced), so a
                // type error here is a real one and fails the row.
                position: r.get(17)?,
                notes: r.get(18)?,
                now: r.get(19)?,
                shape: r
                    .get::<_, Option<String>>(20)?
                    .map(|s| read_task_word(s, TASK_SHAPES)),
                lane: r
                    .get::<_, Option<String>>(21)?
                    .map(|s| read_task_word(s, TASK_LANES)),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if tasks.iter().any(|t| t.project_listed) {
        let positions: std::collections::HashMap<_, _> = crate::projects::list(conn)?
            .into_iter()
            .map(|p| (p.node_id, p.position))
            .collect();
        for t in &mut tasks {
            t.project_position = t
                .project_id
                .as_ref()
                .and_then(|id| positions.get(id).copied());
        }
    }
    let ids: Vec<_> = links.iter().map(|(id, _)| *id).collect();
    let evidence = crate::trust::evidence_for(conn, &ids, crate::trust::Quotes::PublicAndPersonal);
    let mut ordered = links
        .into_iter()
        .map(|(id, tier)| evidence.labeled(id, tier));
    for t in &mut tasks {
        t.evidence_off = evidence.evidence_off
            && (t.waiting_on.is_some()
                || !t.about.is_empty()
                || !t.previously_waiting_on.is_empty());
        if t.waiting_on.is_some() {
            t.waiting_on_evidence = ordered.next();
        }
        for a in &mut t.about {
            a.evidence = ordered.next().unwrap_or_default().evidence;
        }
        t.previously_waiting_on_evidence = ordered
            .by_ref()
            .take(t.previously_waiting_on.len())
            .collect();
    }
    Ok(tasks)
}

/// One date column holding something that is not a date.
#[derive(Debug, Clone, Serialize)]
pub struct BadDate {
    /// `task_detail.due_at`, `task_detail.defer_until`, or `fact.valid_from`.
    pub column: String,
    /// The task node id, or the fact uid.
    pub row: String,
    /// What is actually stored — the point of the report.
    pub value: String,
    /// The task name or fact statement, so a reader can tell what it is.
    pub label: String,
}

#[derive(Debug, Default, Serialize)]
pub struct DateRepairReport {
    pub found: Vec<BadDate>,
    /// Rows actually nulled. Zero on a dry run, however many were found.
    pub repaired: usize,
}

/// Find (and optionally clear) date columns holding text that is not a date.
///
/// The damage `accept_commitment` did before it learned to parse: a model's
/// `when` went verbatim into `task_detail.due_at` and into the `valid_from`
/// of the two facts the acceptance asserts. A literal `"null"` there sorts
/// as a date, never reads as overdue, and quietly answers the wrong side of
/// every `--as-of` query.
///
/// **Reporting is the default and `apply` is opt-in**, the same way
/// `relink_alias_mentions` is: this nulls columns, and a pass that can erase
/// dates should not be able to do it to somebody who ran it expecting a
/// survey.
///
/// A date here is anything starting `YYYY-` — every writer in this codebase
/// produces either `YYYY-MM-DD` or SQLite's `datetime('now')`, so the prefix
/// separates real values from prose without having to parse the tail. NULL is
/// not malformed; it is the honest "no date", and is left alone.
pub fn repair_unparseable_dates(conn: &Connection, apply: bool) -> Result<DateRepairReport> {
    let mut report = DateRepairReport::default();
    // GLOB rather than LIKE: '[0-9]' is a character class in GLOB, and
    // matching four literal digits is the whole test.
    const IS_DATEISH: &str = "GLOB '[0-9][0-9][0-9][0-9]-*'";

    for column in ["due_at", "defer_until"] {
        let sql = format!(
            "SELECT td.node_id, td.{column}, n.name FROM task_detail td
             JOIN nodes n ON n.id = td.node_id
             WHERE td.{column} IS NOT NULL AND NOT (td.{column} {IS_DATEISH})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows: Vec<BadDate> = stmt
            .query_map([], |r| {
                Ok(BadDate {
                    column: format!("task_detail.{column}"),
                    row: r.get(0)?,
                    value: r.get(1)?,
                    label: r.get(2)?,
                })
            })?
            .collect::<std::result::Result<_, _>>()?;
        drop(stmt);
        if apply && !rows.is_empty() {
            report.repaired += conn.execute(
                &format!(
                    "UPDATE task_detail SET {column} = NULL
                      WHERE {column} IS NOT NULL AND NOT ({column} {IS_DATEISH})"
                ),
                [],
            )?;
        }
        report.found.extend(rows);
    }

    let mut stmt = conn.prepare(&format!(
        "SELECT uid, valid_from, statement FROM fact
          WHERE valid_from IS NOT NULL AND NOT (valid_from {IS_DATEISH})"
    ))?;
    let facts: Vec<BadDate> = stmt
        .query_map([], |r| {
            Ok(BadDate {
                column: "fact.valid_from".into(),
                row: r.get(0)?,
                value: r.get(1)?,
                label: r.get(2)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    drop(stmt);
    if apply && !facts.is_empty() {
        report.repaired += conn.execute(
            &format!(
                "UPDATE fact SET valid_from = NULL
                  WHERE valid_from IS NOT NULL AND NOT (valid_from {IS_DATEISH})"
            ),
            [],
        )?;
    }
    report.found.extend(facts);
    Ok(report)
}

/// A commitment fact whose `valid_from` holds the task's deadline instead of
/// the moment the commitment was made.
#[derive(Debug, Clone, Serialize)]
pub struct ConflatedDate {
    pub fact_uid: String,
    pub statement: String,
    /// What is stored now — the due date.
    pub valid_from: String,
    /// What it should be: the episode's `occurred_at`.
    pub occurred_at: String,
}

/// Find (and optionally correct) commitment facts that took a **due date** as
/// their **valid time**.
///
/// The two answer different questions and `accept_commitment` used to pass one
/// as the other: `when` says when the work is owed, `valid_from` says when the
/// belief started holding. "X is waiting on Nadia" became true when the
/// commitment was made — the episode's `occurred_at` — not on the deadline.
///
/// `facts_as_of` filters `valid_from <= as_of`, so a commitment accepted in
/// September and due in December is a belief no as-of query answers until
/// December: invisible for exactly the months somebody might have wanted
/// reminding. A past deadline back-dates it to before anyone held it.
///
/// Only rows whose episode is still present can be corrected, because the
/// episode is where the right answer lives. Reports by default, like its
/// neighbour — this rewrites bi-temporal history, which is not something to
/// do to a person who ran a survey.
pub fn repair_commitment_valid_from(
    conn: &Connection,
    apply: bool,
) -> Result<(Vec<ConflatedDate>, usize)> {
    let mut stmt = conn.prepare(
        "SELECT f.uid, f.statement, f.valid_from, e.occurred_at
           FROM fact f JOIN episode e ON e.id = f.episode_id
          WHERE f.extractor = 'llm:commitment'
            AND f.valid_from IS NOT NULL
            AND e.occurred_at IS NOT NULL
            -- `date(…) IS NULL` catches an UNREADABLE valid_from as well as a
            -- merely wrong one, and both have the same right answer here: the
            -- episode's time. Without it the two repairs raced — the null-out
            -- pass would clear a commitment fact holding \"null\", and clearing
            -- it removed the only evidence that this pass could have restored
            -- it from, permanently, because a NULL `valid_from` is
            -- indistinguishable from one that was always absent.
            AND (date(f.valid_from) IS NULL
                 OR date(f.valid_from) <> date(e.occurred_at))",
    )?;
    let rows: Vec<ConflatedDate> = stmt
        .query_map([], |r| {
            Ok(ConflatedDate {
                fact_uid: r.get(0)?,
                statement: r.get(1)?,
                valid_from: r.get(2)?,
                occurred_at: r.get(3)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    drop(stmt);

    let mut fixed = 0usize;
    if apply {
        for row in &rows {
            fixed += conn.execute(
                "UPDATE fact SET valid_from = ?2 WHERE uid = ?1",
                params![row.fact_uid, row.occurred_at],
            )?;
        }
    }
    Ok((rows, fixed))
}

/// Parse a human due-date: `YYYY-MM-DD`, `today`, `tomorrow`, or `+Nd`.
/// Returns None for empty input; Err for anything unparseable (better to
/// bounce the form than silently store garbage in task_detail.due_at).
pub fn parse_due(input: &str) -> Result<Option<String>> {
    let s = input.trim().to_lowercase();
    if s.is_empty() {
        return Ok(None);
    }
    // A timestamp keeps its date half rather than being refused, on **both**
    // separators. `T` is RFC 3339; the space is SQLite's, and it is the shape
    // this graph writes everywhere — `ids::now_ts()`, every source's
    // `occurred_at`, and `commitment_valid_from` in this very PR. Accepting
    // one and not the other made `kg_upsert` reject the format the store
    // itself produces, so an agent copying an episode's `occurred_at` into
    // `valid_from` lost the whole fact to a hard error — while
    // `repair_unparseable_dates` went on certifying that exact value as a
    // good date. A writer and its repair disagreeing about what a date is is
    // worse than either rule alone.
    //
    // The extraction prompt still asks for `YYYY-MM-DD`, so this is not the
    // shape to design around; losing the time is a real narrowing, and
    // `due_at` is a date column every other writer fills with a day.
    let s = match s.split_once(['t', ' ']) {
        Some((date, rest))
            if date.len() == 10 && rest.chars().next().is_some_and(|c| c.is_ascii_digit()) =>
        {
            date.to_string()
        }
        _ => s,
    };
    let today = chrono::Utc::now().date_naive();
    let date = if s == "today" {
        today
    } else if s == "tomorrow" {
        today + chrono::Days::new(1)
    } else if let Some(days) = s.strip_prefix('+').and_then(|r| r.strip_suffix('d')) {
        let n: u64 = days
            .parse()
            .map_err(|_| Error::Other(format!("bad relative date '{input}' — use +Nd")))?;
        today + chrono::Days::new(n)
    } else {
        chrono::NaiveDate::parse_from_str(&s, "%Y-%m-%d").map_err(|_| {
            Error::Other(format!(
                "bad date '{input}' — YYYY-MM-DD, today, tomorrow, or +Nd"
            ))
        })?
    };
    Ok(Some(date.format("%Y-%m-%d").to_string()))
}

/// Create a task by hand (TUI `a` / manual capture). `project` resolves
/// against the graph by name, alias or node id; unknown names are an error
/// rather than an implicit node — typo protection — an ambiguous name is
/// refused rather than guessed, and a node whose type is in
/// [`NEVER_A_PARENT`] is not a parent.
pub fn create_task(
    conn: &Connection,
    name: &str,
    due: Option<&str>,
    project_name: Option<&str>,
    context_tag: Option<&str>,
) -> Result<String> {
    create_task_by(conn, name, due, project_name, context_tag, &Who::default())
}

/// [`create_task`], with who the caller says made it ([`Who`]) written on
/// the log line for its creation.
pub fn create_task_by(
    conn: &Connection,
    name: &str,
    due: Option<&str>,
    project_name: Option<&str>,
    context_tag: Option<&str>,
    who: &Who,
) -> Result<String> {
    create_task_with_fields(
        conn,
        name,
        due,
        project_name,
        context_tag,
        TaskFields::default(),
        who,
    )
}

/// Omitted fields keep their values. An empty note clears the text.
#[derive(Clone, Default, PartialEq)]
pub struct TaskFields<'a> {
    pub status: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub now: Option<bool>,
    pub shape: Option<String>,
    pub lane: Option<String>,
}

impl TaskFields<'_> {
    pub fn validate(&self) -> Result<()> {
        if let Some(status) = self.status {
            validate_status(status)?;
        }
        for (field, value, words) in [
            ("shape", self.shape.as_deref(), TASK_SHAPES),
            ("lane", self.lane.as_deref(), TASK_LANES),
        ] {
            let Some(word) = value else { continue };
            // `unknown` is what a reader is shown for a stored word this
            // build cannot name, so a caller may send it back. Whether it
            // is an echo or a choice is the writer's to tell
            // (`write_task_details`).
            if !words.contains(&word) && word != EVENT_UNKNOWN {
                return Err(Error::Other(format!(
                    "unknown task {field} '{word}' (one of {})",
                    words.join("|")
                )));
            }
        }
        Ok(())
    }
}

pub fn create_task_with_fields(
    conn: &Connection,
    name: &str,
    due: Option<&str>,
    project_name: Option<&str>,
    context_tag: Option<&str>,
    fields: TaskFields<'_>,
    who: &Who,
) -> Result<String> {
    who.validate()?;
    fields.validate()?;
    let status = fields.status.unwrap_or("inbox");
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::Other("task needs a name".into()));
    }
    let parent_id = match project_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => Some(resolve_parent(conn, p)?.id),
        None => None,
    };
    let task_id = format!("task-{}", &crate::ids::new_uid()[..8]);
    let mut task = crate::graph::Node::new(&task_id, "task", name);
    task.source = "manual".into();
    // One savepoint for the node, its board row and the log line: a task
    // the log never saw created would read as one whose history is lost.
    crate::redact::in_savepoint(conn, "create_task", || {
        crate::graph::upsert_node(conn, &task)?;
        conn.execute(
            "INSERT INTO task_detail (node_id, status, task_type, due_at, context_tag, parent_id, completed_at)
             VALUES (?1, ?5, 'action', ?2, ?3, ?4,
                     CASE WHEN ?5 IN ('done','dropped') THEN datetime('now') END)",
            params![
                task_id,
                due,
                context_tag.filter(|s| !s.trim().is_empty()),
                parent_id,
                status
            ],
        )?;
        record_task_created(conn, &task_id, status, who)?;
        record_project_change(conn, &task_id, None, parent_id.as_deref(), who)?;
        // A new child can follow a listing within the same second.
        if parent_id.is_some() {
            conn.execute("INSERT INTO task_activity(node_id) VALUES(?1)", [&task_id])?;
        }
        write_task_details(conn, &task_id, fields, who)?;
        Ok(task_id)
    })
}

/// A combined edit must roll back together if any log line fails.
pub fn update_task_fields(
    conn: &Connection,
    node_id: &str,
    fields: TaskFields<'_>,
    who: &Who,
) -> Result<()> {
    who.validate()?;
    fields.validate()?;
    crate::redact::in_savepoint(conn, "update_task_fields", || {
        if let Some(status) = fields.status {
            set_task_status_by(conn, node_id, status, who)?;
        } else {
            require_task(conn, node_id)?;
        }
        let raised = fields.now == Some(true);
        write_task_details(conn, node_id, fields, who)?;
        if raised {
            bring_back_if_parked(conn, node_id, who)?;
        }
        Ok(())
    })
}

// Both callers hold a savepoint. Compare notes in SQL so neither the old
// nor the new text ever has to pass through the event writer.
fn write_task_details(
    conn: &Connection,
    node_id: &str,
    fields: TaskFields<'_>,
    who: &Who,
) -> Result<()> {
    if let Some(notes) = fields.notes {
        let notes = (!notes.is_empty()).then_some(notes);
        if conn.execute(
            "UPDATE task_detail SET notes = ?2 WHERE node_id = ?1 AND notes IS NOT ?2",
            params![node_id, notes],
        )? > 0
        {
            record_task_event(conn, node_id, EVENT_NOTES, None, "changed", who)?;
        }
    }
    if let Some(now) = fields.now {
        if conn.execute(
            "UPDATE task_detail SET now = ?2 WHERE node_id = ?1 AND now != ?2",
            params![node_id, now],
        )? > 0
        {
            let (from, to) = if now {
                ("false", "true")
            } else {
                ("true", "false")
            };
            record_task_event(conn, node_id, EVENT_NOW, Some(from), to, who)?;
        }
    }
    if fields.shape.is_some() || fields.lane.is_some() {
        // Compare the stored words before the board maps unfamiliar ones to "unknown".
        let (shape, lane): (Option<String>, Option<String>) = conn.query_row(
            "SELECT shape, lane FROM task_detail WHERE node_id = ?1",
            [node_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        for (kind, from, to, sql) in [
            (
                EVENT_SHAPE,
                shape,
                fields.shape,
                "UPDATE task_detail SET shape = ?2 WHERE node_id = ?1",
            ),
            (
                EVENT_LANE,
                lane,
                fields.lane,
                "UPDATE task_detail SET lane = ?2 WHERE node_id = ?1",
            ),
        ] {
            let Some(to) = to.as_deref() else { continue };
            let words = if kind == EVENT_SHAPE {
                TASK_SHAPES
            } else {
                TASK_LANES
            };
            // A row read from the board shows `unknown` for a word a newer
            // build stored. Sent back unchanged, it must not replace that
            // word, or an older build erases what it cannot read.
            if to == EVENT_UNKNOWN && from.as_deref().is_some_and(|w| !words.contains(&w)) {
                continue;
            }
            if !words.contains(&to) {
                return Err(Error::Other(format!(
                    "unknown task {kind} '{to}' (one of {})",
                    words.join("|")
                )));
            }
            if from.as_deref() != Some(to) {
                conn.execute(sql, [node_id, to])?;
                record_task_event(conn, node_id, kind, from.as_deref(), to, who)?;
            }
        }
    }
    Ok(())
}

/// Node types that are never a task's parent. Not a whitelist: `project`,
/// `goal`, `area`, `topic`, `org` and the rest are containers a task can
/// sit under, and the set is open at that end. What is closed is the other
/// end — a node that is itself a unit of work, a person, a place the work
/// happens at, or a record of something that happened is not a container,
/// and filing a task under one renders it on the board as a project and
/// hands a consumer `project_id` to cite (found on review, three times: a
/// task's own id sits beside its `project_id` on every row, a person's name
/// resolves like any other, and so does a building's). `org` stays a
/// container on purpose: a task filed under a department reads as filed
/// under one. `repair_unfit_parents` is the same rule over rows written
/// before it existed. Bound to every writer of `parent_id` and to the two
/// deliberate writers of a type, not only the resolver: `set_task_parent_id`
/// re-checks the id it is handed, `graph::retype_node` refuses to turn a
/// parent into one of these while tasks sit under it, and
/// `graph::merge_nodes` detaches rather than re-points when the kept node
/// is one (found on review — a guard at resolve time alone left two
/// mutators that re-create the state after the fact). Not bound:
/// `graph::upsert_node`'s type update for an unlisted node, so one retyped
/// into a container and then re-ingested by a source that derives the same
/// id (a calendar event) becomes an event again over its tasks with no call
/// refused; `repair-parents` is what catches that, after the fact. `CONTAINER_TYPES` is the other half, and a test holds the
/// two to be a partition of `graph::NODE_TYPES`, so a fourteenth type
/// cannot become a parent by omission.
pub const NEVER_A_PARENT: &[&str] = &[
    "task",
    "person",
    // The counterpart of `person`, and closed for the same reason: an
    // `agent` is something that acts, not something work sits under — it
    // is here so a task can *wait on* it. It ships in every graph
    // (migration `agent_node`), so `project: "mecha"` resolves on tier one
    // without anybody having created a node (found on review).
    "agent",
    "place",
    "event",
    "event_series",
    "document",
    "artifact",
];

/// The node types a task may sit under. Not consulted by the guard —
/// `NEVER_A_PARENT` is — but held against it: the two must partition the
/// closed type set, so adding a type forces a decision here rather than a
/// silent admission. V036's `a listed project must remain a container` trigger
/// spells the same list out: a new type needs a migration that recreates it.
pub const CONTAINER_TYPES: &[&str] = &["org", "project", "goal", "area", "topic"];

/// Whether `node_id` has a row on the board — a `task_detail` row — which
/// is what makes it a task regardless of what `nodes.node_type` says.
pub fn is_task(conn: &Connection, node_id: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM task_detail WHERE node_id = ?1",
        params![node_id],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// How many tasks are filed under `node_id`.
pub fn tasks_under(conn: &Connection, node_id: &str) -> Result<usize> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM task_detail WHERE parent_id = ?1",
        params![node_id],
        |r| r.get(0),
    )?;
    Ok(n as usize)
}

/// Detach every task filed under `parent_id`, leaving on each task node a
/// record of where it was (appended to `properties.detached_parents`: the
/// parent's id, name and type, and why) — because a filing that was legal under an
/// older rule is indistinguishable from a slip once it is gone, and the
/// only other record of it would be somebody's terminal (found on review).
/// Returns how many were detached.
pub fn detach_tasks_under(conn: &Connection, parent_id: &str, reason: &str) -> Result<usize> {
    detach_tasks_under_by(conn, parent_id, reason, &Who::default())
}

pub(crate) fn detach_tasks_under_by(
    conn: &Connection,
    parent_id: &str,
    reason: &str,
    who: &Who,
) -> Result<usize> {
    // A parent row that is gone (a store attached with foreign keys off
    // can carry a `parent_id` whose node is not there) must still lose
    // its children, or the pass meant to remove the unfit parent would
    // report success and leave it (found on review).
    // A parent whose row is gone still gets a record — the id is in hand,
    // the name reads `(missing)` and the type `missing`, as the survey
    // reports the same case (found on review: the one detachment that left no record was
    // the one hardest to reconstruct).
    // A savepoint of its own, so the record and the detach land together
    // or not at all: written outside one, the record would land first and
    // a failed detach would leave `detached_parents` entries for filings
    // still in place — a record worse than none (found on review). A
    // savepoint rather than a transaction because `merge_nodes` calls this
    // inside its own, and SQLite refuses a transaction within one. The
    // record targets the rows still under the parent, so it goes first.
    conn.execute_batch("SAVEPOINT detach_tasks_under")?;
    let result = (|| -> Result<usize> {
        let record = match crate::graph::get_node(conn, parent_id)? {
            Some(parent) => detached_record(&parent.id, &parent.name, &parent.node_type, reason),
            None => detached_record(parent_id, "(missing)", MISSING_PARENT, reason),
        };
        conn.execute(
            &format!(
                "UPDATE nodes SET properties = {}
                 WHERE id IN (SELECT node_id FROM task_detail WHERE parent_id = ?1)",
                APPEND_DETACHED
            ),
            params![parent_id, record],
        )?;
        conn.execute(
            "UPDATE nodes SET properties = json_remove(properties, '$.detached_parents[0]')
             WHERE id IN (SELECT node_id FROM task_detail WHERE parent_id = ?1)
               AND json_array_length(properties, '$.detached_parents') > ?2",
            params![parent_id, DETACHMENT_HISTORY as i64],
        )?;
        move_children(conn, parent_id, None, who)
    })();
    match result {
        Ok(n) => {
            conn.execute_batch("RELEASE detach_tasks_under")?;
            Ok(n)
        }
        Err(e) => {
            // The rollback's own error must not replace the one that caused
            // it (found on review).
            let _ =
                conn.execute_batch("ROLLBACK TO detach_tasks_under; RELEASE detach_tasks_under");
            Err(e)
        }
    }
}

// Run inside the merge or detachment savepoint. RETURNING identifies
// exactly the rows whose parent changed, including closed tasks.
pub(crate) fn move_children(
    conn: &Connection,
    old: &str,
    new: Option<&str>,
    who: &Who,
) -> Result<usize> {
    let who = &who.by_product();
    let mut stmt =
        conn.prepare("UPDATE task_detail SET parent_id=?2 WHERE parent_id=?1 RETURNING node_id")?;
    let mut rows = stmt.query(params![old, new])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        record_project_change(conn, &row.get::<_, String>(0)?, Some(old), new, who)?;
        count += 1;
    }
    Ok(count)
}

/// How many detachment records a task node keeps. `kg_task_update` puts
/// re-filing in an agent's hands, and every move appends one record, so
/// without a cap the list — printed whole by `task-project`, walked by
/// every survey — grew with the agent's habits (found on review). The
/// oldest goes first; twenty moves of history is more than a review reads.
pub const DETACHMENT_HISTORY: usize = 20;

/// The SQL that drops the oldest record once the list is over the cap —
/// run after every append, so the length never exceeds it by more than
/// the one just added.
const TRIM_DETACHED: &str =
    "UPDATE nodes SET properties = json_remove(properties, '$.detached_parents[0]') \
     WHERE id = ?1 AND json_array_length(properties, '$.detached_parents') > ?2";

/// The SQL that appends one record to a task node's `detached_parents`
/// list — a list, not a slot, because a task detached twice (surveyed
/// under a person, re-filed, then its new parent merged into one) would
/// otherwise keep only the second record and lose the filing that
/// motivated the survey (found on review). `?2` is the record.
const APPEND_DETACHED: &str = "json_set(COALESCE(properties, '{}'), '$.detached_parents', \
     json_insert(COALESCE(json_extract(COALESCE(properties, '{}'), '$.detached_parents'), '[]'), \
     '$[#]', json(?2)))";

/// Append to one task node the record of the parent it is losing —
/// `detach_tasks_under`'s record for a single row, for a caller that
/// removes the row itself (`retype_node`'s conversion).
pub fn record_detachment(
    conn: &Connection,
    task_id: &str,
    parent_id: &str,
    reason: &str,
) -> Result<()> {
    let record = match crate::graph::get_node(conn, parent_id)? {
        Some(parent) => detached_record(&parent.id, &parent.name, &parent.node_type, reason),
        None => detached_record(parent_id, "(missing)", MISSING_PARENT, reason),
    };
    conn.execute(
        &format!(
            "UPDATE nodes SET properties = {} WHERE id = ?1",
            APPEND_DETACHED
        ),
        params![task_id, record],
    )?;
    conn.execute(TRIM_DETACHED, params![task_id, DETACHMENT_HISTORY as i64])?;
    Ok(())
}

fn detached_record(id: &str, name: &str, node_type: &str, reason: &str) -> String {
    serde_json::json!({
        "id": id, "name": name, "type": node_type,
        "reason": reason, "at": crate::ids::now(),
    })
    .to_string()
}

/// Re-file a task under another project, or under none (`""`). The one
/// correction path for a parent — and there has to be one, because the
/// board hands the parent out as `project_id` for another repo's goal record
/// to cite, so a parent chosen wrong at capture (a fuzzy match on `R01`
/// that meant the supplement) used to be permanent for that task id, and
/// dropping the task and re-creating it minted a second id the consumer may
/// also have cited (found on review). Resolves exactly as `create_task`
/// does, so the two cannot disagree about what a parent may be. Returns the
/// parent's id, `None` when cleared.
pub fn set_task_project(conn: &Connection, node_id: &str, project: &str) -> Result<Option<String>> {
    set_task_project_by(conn, node_id, project, &Who::default())
}

pub fn set_task_project_by(
    conn: &Connection,
    node_id: &str,
    project: &str,
    who: &Who,
) -> Result<Option<String>> {
    who.validate()?;
    crate::redact::in_savepoint(conn, "set_task_project", || {
        require_task(conn, node_id)?;
        let parent_id = resolve_project_for(conn, node_id, project)?;
        if parent_id.is_none() {
            mark_detachment_reviewed(conn, node_id)?;
        }
        let current: Option<String> = conn.query_row(
            "SELECT parent_id FROM task_detail WHERE node_id = ?1",
            params![node_id],
            |r| r.get(0),
        )?;
        if parent_id.is_some() && parent_id == current {
            // The direct interface's own gesture: re-filing under the parent
            // the task already has is "this filing was meant".
            vouch_for_parent(conn, node_id)?;
        }
        set_task_parent_id_by(conn, node_id, parent_id.as_deref(), who)?;
        Ok(parent_id)
    })
}

/// The operator's vouch for the parent a task already has: written only
/// when that parent is a plausible old filing — a place, an event, a
/// series — with its node present and no task row, and naming that parent
/// so it lapses with a move or a retype. `true` when written. Called by the
/// direct interface alone (`task-project <task> <its parent's id>`); the
/// MCP update never infers it, because an agent's read-modify-write echoes
/// the row it read and a mark inferred from that retired survey rows no
/// human had looked at (found on review).
pub fn vouch_for_parent(conn: &Connection, node_id: &str) -> Result<bool> {
    let current: Option<String> = conn.query_row(
        "SELECT parent_id FROM task_detail WHERE node_id = ?1",
        params![node_id],
        |r| r.get(0),
    )?;
    let plausible_now = match current.as_deref() {
        Some(cur) => {
            crate::graph::get_node(conn, cur)?
                .is_some_and(|p| PLAUSIBLE_OLD_PARENTS.contains(&p.node_type.as_str()))
                && !is_task(conn, cur)?
        }
        None => false,
    };
    if !plausible_now {
        // A declined vouch takes any mark with it: one written while the
        // parent qualified is stale once it does not — the parent's row
        // gone, its type rewritten under it — and a stale mark left in
        // place answered `vouch_stands` for a row the survey listed (found
        // on review).
        conn.execute(
            "UPDATE nodes SET properties = json_remove(properties, '$.parent_reviewed')
             WHERE id = ?1 AND json_extract(properties, '$.parent_reviewed') IS NOT NULL",
            params![node_id],
        )?;
        return Ok(false);
    }
    let cur = current.expect("checked above");
    conn.execute(
        "UPDATE nodes SET properties = json_set(COALESCE(properties, '{}'), '$.parent_reviewed', ?2) WHERE id = ?1",
        params![node_id, cur],
    )?;
    Ok(true)
}

/// Whether the task's current parent carries the operator's vouch *and
/// the survey honours it*: the `parent_reviewed` mark naming that parent,
/// the parent's node present, its type a plausible old filing, and no task
/// row under it — the survey's exclusion predicate, whole. What a caller
/// reports after a vouch attempt, since the writer refuses one for a slip
/// silently and a report that says "filed under Wren" reads as if it took
/// (found on review). The mark alone was not enough: a mark written while
/// the parent qualified outlives the parent's row, and a second vouch
/// attempt then read the stale mark and said "off the survey" about a row
/// the survey listed (found on review).
pub fn vouch_stands(conn: &Connection, node_id: &str) -> Result<bool> {
    let plausible = PLAUSIBLE_OLD_PARENTS
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let n: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM task_detail td
             JOIN nodes n ON n.id = td.node_id
             JOIN nodes p ON p.id = td.parent_id
             WHERE td.node_id = ?1
               AND json_extract(n.properties, '$.parent_reviewed') = td.parent_id
               AND p.node_type IN ({plausible})
               AND NOT EXISTS (SELECT 1 FROM task_detail pt WHERE pt.node_id = td.parent_id)"
        ),
        params![node_id],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// Clearing a parent that is already clear is the operator — or the agent,
/// over `kg_task_update` — saying "no project is right" about a
/// detachment: the last record is marked reviewed, so the task leaves the
/// pending list while the record stays. A no-op on a task with a parent
/// or with no record. Public because the MCP update writes the parent
/// through `set_task_parent_id` after its pre-flight and needs the same
/// mark, or the pile was drainable from the terminal alone (found on
/// review).
pub fn mark_detachment_reviewed(conn: &Connection, node_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE nodes SET properties = json_set(properties, '$.detached_parents[#-1].reviewed', json('true'))
         WHERE id = ?1
           AND json_extract(properties, '$.detached_parents') IS NOT NULL
           AND (SELECT parent_id FROM task_detail WHERE node_id = ?1) IS NULL",
        params![node_id],
    )?;
    Ok(())
}

/// A task whose parent is a node type that is never a parent — written
/// before `NEVER_A_PARENT` guarded the write, or by a writer this crate
/// does not own.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UnfitParent {
    pub task_id: String,
    pub task_name: String,
    pub parent_id: String,
    pub parent_name: String,
    pub parent_type: String,
    /// A filing that was legal before the guard and may have been meant —
    /// under a recurring seminar, a building — as opposed to a slip (a
    /// person, the agent, another task). Both are detached on `apply`;
    /// this is so the survey tells them apart before that.
    pub plausible: bool,
    /// Whether `--apply` detached this row. `false` on a survey, and on the
    /// one row an apply can miss — re-filed between the survey's read and
    /// the write (`AND parent_id = ?2`) — so the printed list and the count
    /// cannot disagree without saying which row (found on review).
    pub detached: bool,
    /// Whether an apply *with the flags this call was given* would detach
    /// this row: a slip always, a plausible filing only with
    /// `include_plausible`. Carried on the survey too, so the JSON a script
    /// reads off a terminal reflects the flag it passed — the prose branch
    /// alone did, and JSON is the default off a terminal (found on review).
    pub would_detach: bool,
}

/// The parent type the survey reports for a `parent_id` whose node row is
/// gone — a store attached with foreign keys off can carry one. The board
/// hands it out as neither `project` nor `project_id` (both come from the
/// join to `nodes`), so nothing cites it; the survey reads the raw column
/// and is where it is seen (found on review). Not a node type; a word the
/// survey owns.
pub const MISSING_PARENT: &str = "missing";

/// The types of `NEVER_A_PARENT` that were reachable parents before the
/// guard and read as deliberate filings rather than slips: a building, a
/// recurring seminar, one specific meeting ("bring the printed slides",
/// filed under Thursday's review). A person, the agent, another task, a
/// document or an artifact read as slips — nobody files work *under* a
/// PDF (found on review: `event` had been left out by omission).
const PLAUSIBLE_OLD_PARENTS: &[&str] = &["place", "event", "event_series"];

/// A task that was detached — by this survey's `--apply`, a merge onto a
/// non-container, or a conversion — and has not been re-filed since: it
/// carries a `detached_parents` record and no parent. Reported so the
/// filings the survey exists to let a human review stay reviewable as a
/// set after a merge has already detached them silently (found on review:
/// the per-row record was queryable by nobody).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DetachedPending {
    pub task_id: String,
    pub task_name: String,
    /// The most recent record: the parent it was last under, and why.
    pub parent_id: String,
    pub parent_name: String,
    pub reason: String,
    pub at: String,
}

#[derive(Debug, Default, Serialize)]
pub struct ParentRepairReport {
    /// The flags this report was computed under, echoed so a survey and
    /// the apply it previews are the same document — both of them, since a
    /// survey and an apply whose every row was re-filed between the read
    /// and the write were byte-for-byte the same JSON (found on review).
    pub applied: bool,
    pub include_plausible: bool,
    pub found: Vec<UnfitParent>,
    /// Rows actually detached. Zero on a dry run, however many were found.
    pub detached: usize,
    /// Tasks detached earlier — by an apply or a merge — and not re-filed
    /// since: nothing to apply, something to review. A conversion's
    /// detachment is not here: the converted node has no task row and is
    /// not waiting to be re-filed; `task-project <node>` reads its record
    /// (found on review — the doc had said "or a conversion").
    pub pending: Vec<DetachedPending>,
}

/// The survey's *slips* as one count, for `stats::health` — which
/// refreshes on every TUI stats pane and wants the alert, not the rows,
/// and not the JSON walk `detached_pending` does over every task node
/// (found on review). Slips only: a filing the survey marks plausible
/// (a place, an event, a series) is one `--apply` keeps by design, so
/// counting it here made an alert the command it names could never clear
/// (found on review — the standing pile, one surface over). The survey
/// still lists the plausible ones.
pub fn unfit_parent_count(conn: &Connection) -> Result<i64> {
    let placeholders = NEVER_A_PARENT
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let plausible = PLAUSIBLE_OLD_PARENTS
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let n: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM task_detail td
             LEFT JOIN nodes p ON p.id = td.parent_id
             WHERE td.parent_id IS NOT NULL
               AND (p.id IS NULL
                    OR p.node_type IN ({placeholders})
                    OR EXISTS (SELECT 1 FROM task_detail pt WHERE pt.node_id = td.parent_id))
               AND CASE WHEN EXISTS (SELECT 1 FROM task_detail pt WHERE pt.node_id = td.parent_id)
                        THEN 'task' ELSE COALESCE(p.node_type, '') END NOT IN ({plausible})"
        ),
        [],
        |r| r.get(0),
    )?;
    Ok(n)
}

/// Open tasks with a detachment record and no parent, whose last record
/// has not been marked reviewed. An inner join on the task's own node, on
/// purpose: the record lives on that node, so a task row whose node is
/// gone has no record to surface here — the survey and the count keep
/// that orphan visible while it still has a parent, and this list is
/// about what comes after (found on review: a LEFT JOIN read as if it
/// handled the case) — a finished task is not waiting to be
/// re-filed, and forty pre-guard filings under people would otherwise be
/// forty nightly rows drained one terminal command at a time (found on
/// review) — `task-project <task> ""` on a task already under
/// nothing is that mark, the operator's "no project is right", and without
/// it this list was a standing pile the nightly printed forever (found on
/// review; the shape `invalidate-phantoms` was added to end).
pub fn detached_pending(conn: &Connection) -> Result<Vec<DetachedPending>> {
    let mut stmt = conn.prepare(
        "SELECT td.node_id, n.name,
                json_extract(n.properties, '$.detached_parents[#-1].id'),
                json_extract(n.properties, '$.detached_parents[#-1].name'),
                json_extract(n.properties, '$.detached_parents[#-1].reason'),
                json_extract(n.properties, '$.detached_parents[#-1].at')
         FROM task_detail td
         JOIN nodes n ON n.id = td.node_id
         WHERE td.parent_id IS NULL
           AND td.status NOT IN ('done', 'dropped')
           AND json_extract(n.properties, '$.detached_parents') IS NOT NULL
           AND COALESCE(json_extract(n.properties, '$.detached_parents[#-1].reviewed'), 0) = 0
         ORDER BY td.node_id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(DetachedPending {
                task_id: r.get(0)?,
                task_name: r.get(1)?,
                parent_id: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                parent_name: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                reason: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                at: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(rows)
}

/// Find (and optionally detach) tasks filed under a node that is never a
/// parent. `NEVER_A_PARENT` runs on every new write; this is the same rule
/// over the rows already there, because the board hands every row's parent
/// out as `project_id` and a consumer records it — so a task captured under
/// a person's name before the guard existed would go on minting exactly the
/// pointer the guard exists to prevent (found on review). **Reporting is
/// the default and `apply` is opt-in**, `repair_unparseable_dates`'s shape:
/// detaching loses where a task was filed, and a pass that can do that
/// should not do it to somebody who ran it expecting a survey. Detached,
/// not re-filed: nothing here can know which container was meant.
pub fn repair_unfit_parents(conn: &Connection, apply: bool) -> Result<ParentRepairReport> {
    repair_unfit_parents_with(conn, apply, false)
}

/// The survey, with `--apply` acting on what the survey tells apart: a
/// plausible old filing is listed and **kept** unless `include_plausible`,
/// so the classification the survey computes is the one thing an operator
/// can act on rather than a prompt with no answer (found on review).
pub fn repair_unfit_parents_with(
    conn: &Connection,
    apply: bool,
    include_plausible: bool,
) -> Result<ParentRepairReport> {
    let placeholders = NEVER_A_PARENT
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let plausible = PLAUSIBLE_OLD_PARENTS
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(", ");
    // The type lists are private `const`s of string literals interpolated
    // because SQLite has no array parameter — never caller input.
    let sql = format!(
        // LEFT JOIN, so a parent whose node row is gone is found rather than
        // dropped — `detach_tasks_under` defends the same case, and a survey
        // blind to it would print "nothing to fix" over a board still
        // handing the orphan out as `project_id`.
        "SELECT td.node_id, n.name, td.parent_id, p.name,
                -- the row is the fact: a parent that is itself on the board is
                -- reported as the task it is, whatever its declared type
                CASE WHEN EXISTS (SELECT 1 FROM task_detail pt WHERE pt.node_id = td.parent_id)
                     THEN 'task' ELSE p.node_type END
         FROM task_detail td
         LEFT JOIN nodes n ON n.id = td.node_id
         LEFT JOIN nodes p ON p.id = td.parent_id
         WHERE td.parent_id IS NOT NULL
           AND (p.id IS NULL
                OR p.node_type IN ({placeholders})
                OR EXISTS (SELECT 1 FROM task_detail pt WHERE pt.node_id = td.parent_id))
           -- a plausible filing the operator has vouched for is off the list;
           -- a slip stays whoever vouches for it
           -- COALESCE, because a parent whose row is gone has a NULL type and
           -- a NULL conjunct drops the row from the survey while the count
           -- still holds it — the standing pile again (found on review)
           AND NOT (COALESCE(json_extract(n.properties, '$.parent_reviewed') = td.parent_id, 0)
                    AND COALESCE(p.node_type, '') IN ({plausible})
                    AND NOT EXISTS (SELECT 1 FROM task_detail pt WHERE pt.node_id = td.parent_id))
         ORDER BY td.node_id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let found: Vec<UnfitParent> = stmt
        .query_map([], |r| {
            let parent_type: String = r
                .get::<_, Option<String>>(4)?
                .unwrap_or_else(|| MISSING_PARENT.to_string());
            Ok(UnfitParent {
                task_id: r.get(0)?,
                task_name: r
                    .get::<_, Option<String>>(1)?
                    .unwrap_or_else(|| "(missing)".to_string()),
                parent_id: r.get(2)?,
                parent_name: r
                    .get::<_, Option<String>>(3)?
                    .unwrap_or_else(|| "(missing)".to_string()),
                plausible: PLAUSIBLE_OLD_PARENTS.contains(&parent_type.as_str()),
                parent_type,
                detached: false,
                would_detach: false,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    let mut report = ParentRepairReport {
        applied: apply,
        include_plausible,
        found,
        detached: 0,
        pending: Vec::new(),
    };
    for u in &mut report.found {
        u.would_detach = !u.plausible || include_plausible;
    }
    if apply {
        // One transaction for the pass, and per row the detach first and
        // the record only when it landed: a row re-filed between the survey
        // and the apply (`AND parent_id = ?2` misses) must not gain a record
        // of a detachment that did not happen, and a pass that fails half
        // way must not leave some rows detached and others not (found on
        // review). The record of where each task was goes on the task node
        // — the store remembers, not the terminal.
        let tx = conn.unchecked_transaction()?;
        for u in &mut report.found {
            if u.plausible && !include_plausible {
                continue;
            }
            let detached = tx.execute(
                "UPDATE task_detail SET parent_id = NULL WHERE node_id = ?1 AND parent_id = ?2",
                params![u.task_id, u.parent_id],
            )?;
            if detached == 1 {
                record_project_change(
                    &tx,
                    &u.task_id,
                    Some(&u.parent_id),
                    None,
                    &Who {
                        actor: Some("harness"),
                        surface: Some("repair-parents"),
                    },
                )?;
                tx.execute(
                    "UPDATE nodes SET properties = json_remove(properties, '$.parent_reviewed') WHERE id = ?1",
                    params![u.task_id],
                )?;
                let record = detached_record(
                    &u.parent_id,
                    &u.parent_name,
                    &u.parent_type,
                    "repair_unfit_parents",
                );
                tx.execute(
                    &format!(
                        "UPDATE nodes SET properties = {} WHERE id = ?1",
                        APPEND_DETACHED
                    ),
                    params![u.task_id, record],
                )?;
                tx.execute(TRIM_DETACHED, params![u.task_id, DETACHMENT_HISTORY as i64])?;
            }
            u.detached = detached == 1;
            report.detached += detached;
        }
        tx.commit()?;
    }
    // Read after the apply, so what this pass just detached is on the
    // list too.
    report.pending = detached_pending(conn)?;
    Ok(report)
}

/// The project a task is filed under, from a name, alias or node id.
///
/// The id first, then the name (see the body for why the order is the
/// reverse of `resolve_about`'s). The board hands out `project_id` beside the name, and a pointer a server
/// hands out must be one it accepts back — a consumer filing a task under
/// the project it just read would otherwise be refused for citing the id it
/// was told to cite. **Ambiguity is surfaced, never resolved by sort
/// order**, `validate_about_target`'s rule: `resolve_entity` takes the
/// first of several matches by access count, so two projects sharing a
/// name meant whichever was busier, silently — and since the echo now
/// mints `project_id` from that guess and another repo's goal record cites
/// it, the guess became a durable pointer (found on review). Now that the
/// id path exists, "name the id instead" is advice the caller can follow.
pub fn resolve_parent(conn: &Connection, what: &str) -> Result<ParentCandidate> {
    // The id first, exactly: the round-trip this feature sells — a pointer
    // the server hands out is one it accepts back — holds only if an
    // argument that *is* a node id resolves to that node, and this graph
    // does contain nodes whose name is another node's id
    // (`repair_node_id_payloads` exists for them). Names-first would file
    // under the placeholder on an exact canonical match with no ambiguity
    // to tell the two apart (found on review). A name that collides with
    // an existing id loses to the id, by this rule.
    let node = if let Some(node) = crate::graph::get_node(conn, what)? {
        ParentCandidate::from(node)
    } else {
        // Only nodes that could be a parent are candidates, and the query is
        // the parent's own — not `resolve_entity_all`, whose fuzzy tier
        // stops at five rows: filtering its window to containers counted
        // containers *in the window*, so a second project matching the
        // name could sit outside it and the parent was picked by sort order
        // after all, or four task titles could fill it and hide the one
        // container (found on review). Exact name or alias first, the
        // substring only when neither matches; no limit on either, so
        // `len() > 1` is a genuine ambiguity between two containers.
        let mut matches = parent_candidates(conn, what, false)?;
        if matches.is_empty() {
            matches = parent_candidates(conn, what, true)?;
        }
        match matches.len() {
            1 => matches.into_iter().next().expect("one match"),
            0 => {
                return Err(Error::Other(format!(
                    "no container node matches project '{what}' (a node of a type that is never a \
                     parent — {} — or a task by row, is not one)",
                    NEVER_A_PARENT.join(", ")
                )))
            }
            n => {
                // The count is exact; the enumeration is advice, and an
                // unbounded one is kilobytes of tool error on the refusal a
                // consumer most needs to read (found on review).
                const SHOWN: usize = 10;
                let mut names: Vec<String> = matches
                    .iter()
                    .take(SHOWN)
                    .map(|n| format!("{} ({})", n.name, n.id))
                    .collect();
                if n > SHOWN {
                    names.push(format!(
                        "…and {} more — narrow the name or name the id",
                        n - SHOWN
                    ));
                }
                return Err(Error::Other(format!(
                    "'{what}' matches {n} nodes — name the id instead, since a task's parent is \
                     durable and echoed as `project_id`: {}",
                    names.join(", ")
                )));
            }
        }
    };
    if NEVER_A_PARENT.contains(&node.node_type.as_str()) {
        return Err(Error::Other(format!(
            "'{}' is of type {}, not a container — a task's parent may be any node type but \
             these: {}; name a project, goal, area, topic or org, by name or node id",
            node.name,
            node.node_type,
            NEVER_A_PARENT.join(", ")
        )));
    }
    // The row is the fact: a node on the board is a task whatever its type
    // says (a store from before the guards, or `upsert_node`'s type
    // rewrite), and a task is never a parent (found on review).
    if is_task(conn, &node.id)? {
        return Err(Error::Other(format!(
            "'{}' is a task on the board, whatever its type says — not a parent",
            node.name
        )));
    }
    Ok(node)
}

/// What a parent lookup needs of a node — the three columns, without the
/// alias load `get_node` pays: a substring that matches a thousand
/// containers must not run two thousand statements to print ten names and
/// a count (found on review).
#[derive(Debug, Clone)]
pub struct ParentCandidate {
    pub id: String,
    pub name: String,
    pub node_type: String,
}

impl From<crate::graph::Node> for ParentCandidate {
    fn from(n: crate::graph::Node) -> Self {
        ParentCandidate {
            id: n.id,
            name: n.name,
            node_type: n.node_type,
        }
    }
}

/// Container nodes a parent name reaches: by exact canonical name or alias,
/// or — `fuzzy` — by substring of the canonical name. Every row that could
/// be a parent and no other (the type not in `NEVER_A_PARENT`, no task
/// row), and **no limit**, so a count over the result is a count over the
/// matching set.
fn parent_candidates(conn: &Connection, what: &str, fuzzy: bool) -> Result<Vec<ParentCandidate>> {
    let canonical = crate::ids::canonicalize(what);
    if canonical.is_empty() {
        return Ok(Vec::new());
    }
    let never = NEVER_A_PARENT
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(", ");
    // The substring tier escapes the caller's `%` and `_`, as
    // `suggest_entities` does: left live, one unintended container reachable
    // only through a wildcard would be filed under with nothing refused
    // (found on review). The exact tier reaches a node by canonical name,
    // alias, or identifier — the third being how a project keyed by a path
    // or a URL is named at all (found on review).
    let (predicate, needle) = if fuzzy {
        let escaped = canonical
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        (
            "n.canonical_name LIKE ?1 ESCAPE '\\'",
            format!("%{escaped}%"),
        )
    } else {
        (
            "(n.canonical_name = ?1 \
              OR n.id IN (SELECT node_id FROM node_alias WHERE alias = ?1) \
              OR n.id IN (SELECT node_id FROM node_identifier WHERE value = ?1))",
            canonical,
        )
    };
    // The type list is a private `const` of string literals interpolated
    // because SQLite has no array parameter — never caller input.
    let sql = format!(
        "SELECT n.id, n.name, n.node_type FROM nodes n
         WHERE {predicate}
           AND n.node_type NOT IN ({never})
           AND n.id NOT IN (SELECT node_id FROM task_detail)
         ORDER BY n.id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let out = stmt
        .query_map(params![needle], |r| {
            Ok(ParentCandidate {
                id: r.get(0)?,
                name: r.get(1)?,
                node_type: r.get(2)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(out)
}

/// `resolve_project_arg`, with one exception a task's own parent earns:
/// the parent the task already has — named by its id, never by name, since
/// a name would skip the ambiguity refusal every other path gives it —
/// resolves to itself even when the rule would refuse it as a parent now (a place,
/// a series, from before the guard), because re-filing under the parent
/// you already have is the "this filing was meant" gesture and nothing
/// else could say it (found on review — the resolver refused the vouch).
/// A slip stays a slip: the mark it earns is honoured by the survey only
/// for a plausible type.
pub fn resolve_project_for(
    conn: &Connection,
    node_id: &str,
    project: &str,
) -> Result<Option<String>> {
    let current: Option<String> = conn.query_row(
        "SELECT parent_id FROM task_detail WHERE node_id = ?1",
        params![node_id],
        |r| r.get(0),
    )?;
    if let Some(cur) = current.as_deref() {
        // By id only: a name would skip the ambiguity refusal every other
        // path gives it (found on review), and the survey prints the id
        // beside the name for exactly this call.
        if project.trim() == cur {
            return Ok(Some(cur.to_string()));
        }
    }
    resolve_project_arg(conn, project)
}

/// The parent a `project` argument resolves to, or `None` for `""` —
/// resolution alone, so a caller that writes several fields can refuse
/// before its first write (`kg_task_update`'s rule: a refused call changed
/// nothing) and write the id afterwards with [`set_task_parent_id`].
pub fn resolve_project_arg(conn: &Connection, project: &str) -> Result<Option<String>> {
    match project.trim() {
        "" => Ok(None),
        p => Ok(Some(resolve_parent(conn, p)?.id)),
    }
}

/// The log keeps owner corrections across renames. Resolve redirects on
/// both sides so merging a project or task cannot erase a correction.
pub fn check_automatic_project(conn: &Connection, task: &str, project: &str) -> Result<()> {
    let blocked: bool = conn.query_row(
        "SELECT EXISTS (
           SELECT 1 FROM task_event e
           LEFT JOIN node_redirect old ON old.old_id=e.from_project_id
           LEFT JOIN node_redirect new ON new.old_id=e.to_project_id
           WHERE (e.task_id=?1 OR e.task_id IN (SELECT old_id FROM node_redirect WHERE new_id=?1))
             AND e.kind='project' AND e.actor='owner' AND e.to_status IN ('changed','cleared')
             AND coalesce(old.new_id,e.from_project_id)=?2
             AND coalesce(new.new_id,e.to_project_id) IS NOT ?2
             AND NOT EXISTS (SELECT 1 FROM task_detail WHERE node_id=?1 AND parent_id=?2)
         )",
        params![task, project],
        |r| r.get(0),
    )?;
    if blocked {
        return Err(Error::Other(format!(
            "the owner removed project {project} from task {task}"
        )));
    }
    Ok(())
}

/// Write an already-resolved parent id, or clear it. The write half of
/// [`set_task_project`]; takes an id `resolve_project_arg` produced, never
/// a name — and re-checks it anyway: a writer weaker than its guard is the
/// shape `validate_about_target` was written to fix, and the next caller
/// is the one this is for (found on review). An id that is no node, or a
/// node of a type that is never a parent, is refused before the write.
pub fn set_task_parent_id(conn: &Connection, node_id: &str, parent_id: Option<&str>) -> Result<()> {
    set_task_parent_id_by(conn, node_id, parent_id, &Who::default())
}

pub fn set_task_parent_id_by(
    conn: &Connection,
    node_id: &str,
    parent_id: Option<&str>,
    who: &Who,
) -> Result<()> {
    who.validate()?;
    crate::redact::in_savepoint(conn, "set_task_parent_id", || {
        require_task(conn, node_id)?;
        // An echo leaves the filing alone. Only task-project can vouch for it.
        let current: Option<String> = conn.query_row(
            "SELECT parent_id FROM task_detail WHERE node_id = ?1",
            params![node_id],
            |r| r.get(0),
        )?;
        if current.as_deref() == parent_id {
            return Ok(());
        }
        if let Some(pid) = parent_id {
            // A run is a model too, and an unnamed caller is not the owner.
            if who.actor != Some("owner") {
                check_automatic_project(conn, node_id, pid)?;
            }
            let Some(parent) = crate::graph::get_node(conn, pid)? else {
                return Err(Error::Other(format!(
                    "no node with id {pid} to file a task under"
                )));
            };
            if NEVER_A_PARENT.contains(&parent.node_type.as_str()) || is_task(conn, pid)? {
                return Err(Error::Other(format!(
                "'{}' is of type {}, not a container, or is itself a task on the board — not a \
                 parent: {}",
                parent.name,
                parent.node_type,
                NEVER_A_PARENT.join(", ")
            )));
            }
        }
        // Deliberate moves count as reviewed so repair won't flag them again.
        if let Some(old) = current.as_deref() {
            conn.execute(
                "UPDATE nodes SET properties = json_remove(properties, '$.parent_reviewed') WHERE id = ?1",
                params![node_id],
            )?;
            record_detachment(conn, node_id, old, "re-filed")?;
            conn.execute(
                "UPDATE nodes SET properties = json_set(properties, '$.detached_parents[#-1].reviewed', json('true'))
                 WHERE id = ?1",
                params![node_id],
            )?;
        }
        conn.execute(
            "UPDATE task_detail SET parent_id = ?2 WHERE node_id = ?1",
            params![node_id, parent_id],
        )?;
        record_project_change(conn, node_id, current.as_deref(), parent_id, who)
    })
}

/// Edit scheduling fields on an existing task (TUI `e`). `Some("")` clears a
/// field; `None` leaves it untouched.
pub fn update_task_schedule(
    conn: &Connection,
    node_id: &str,
    due: Option<Option<&str>>,
    defer: Option<Option<&str>>,
    context_tag: Option<Option<&str>>,
) -> Result<()> {
    let n = conn.execute(
        "UPDATE task_detail SET
            due_at      = CASE WHEN ?2 THEN ?3 ELSE due_at END,
            defer_until = CASE WHEN ?4 THEN ?5 ELSE defer_until END,
            context_tag = CASE WHEN ?6 THEN ?7 ELSE context_tag END
         WHERE node_id = ?1",
        params![
            node_id,
            due.is_some(),
            due.flatten(),
            defer.is_some(),
            defer.flatten(),
            context_tag.is_some(),
            context_tag.flatten(),
        ],
    )?;
    if n == 0 {
        return Err(Error::Other(format!("{node_id} is not a task")));
    }
    if matches!(due, Some(Some(_))) || matches!(defer, Some(Some(_))) {
        bring_back_if_parked(conn, node_id, &Who::default())?;
    }
    // Setting a real due date retires the note explaining why there was not
    // one. Nothing cleared it, so a task could render a deadline beside a
    // complaint that it has none — a stale explanation is worse than no
    // explanation, because it describes a state the row is no longer in.
    if matches!(due, Some(Some(_))) {
        conn.execute(
            "UPDATE nodes SET properties = json_remove(properties, '$.unreadable_when')
              WHERE id = ?1 AND properties IS NOT NULL",
            params![node_id],
        )?;
    }
    Ok(())
}

/// Record which agent conversation worked a task, or clear it with `""`.
///
/// Written by the harness, never derived: mecha knows its own session id at
/// run start and this is where it puts it, so "open the conversation" is one
/// read rather than a traversal through a node that may not exist. See
/// [`TaskItem::session`] for why this is an attribute and not an edge.
pub fn set_task_session(conn: &Connection, node_id: &str, session: &str) -> Result<()> {
    let mut node = match crate::graph::get_node(conn, node_id)? {
        Some(n) => n,
        None => return Err(Error::Other(format!("{node_id} is not a node"))),
    };
    // The row is the fact, as every other mutator reads it: a node with a
    // task row is a task whatever its type says, and refusing on the type
    // here was the one writer left that could refuse after a status had
    // landed (found on review).
    if !is_task(conn, node_id)? {
        return Err(Error::Other(format!("{node_id} is not a task")));
    }
    let session = session.trim();
    if session.is_empty() {
        if let serde_json::Value::Object(ref mut map) = node.properties {
            map.remove("session");
        }
    } else {
        node.set_property("session", serde_json::json!(session));
    }
    crate::graph::upsert_node(conn, &node)?;
    Ok(())
}

/// Place a task in the owner's manual order, or take it out with `None`.
///
/// The owner's lane only (the `task-position` CLI verb, which mecha's web
/// board calls on a drag): it is not on `kg_task_update`, so no model can
/// rearrange the list. A position must be a finite number — a NaN would sort
/// nowhere and an infinity would pin a task past every later drag.
pub fn set_task_position(conn: &Connection, node_id: &str, position: Option<f64>) -> Result<()> {
    if let Some(p) = position {
        if !p.is_finite() {
            return Err(Error::Other(format!(
                "position must be a finite number, not {p}"
            )));
        }
    }
    let mut node = match crate::graph::get_node(conn, node_id)? {
        Some(n) => n,
        None => return Err(Error::Other(format!("{node_id} is not a node"))),
    };
    if !is_task(conn, node_id)? {
        return Err(Error::Other(format!("{node_id} is not a task")));
    }
    match position {
        None => {
            if let serde_json::Value::Object(ref mut map) = node.properties {
                map.remove("position");
            }
        }
        Some(p) => node.set_property("position", serde_json::json!(p)),
    }
    crate::graph::upsert_node(conn, &node)?;
    Ok(())
}

/// The kinds of thing a task can be captured from, and the whole set of them.
///
/// **Closed on purpose**, the same rule that makes the mail surface's triage
/// actions an enum: a free-form kind is one a surface cannot open, so the
/// board would grow rows offering a way back that dead-ends. Adding a kind is
/// a line here *plus* a reader that can follow it, and the two have to arrive
/// together — which is why `slack` is absent despite being an obvious source.
/// Nothing on this side can render a Slack thread, so accepting the kind would
/// buy a row with a button that opens nothing, which is worse than the plain
/// absence this whole field exists to fix.
pub const CAPTURE_KINDS: &[&str] = &["mail", "frontdoor", "session"];

/// The keys a capture pointer may carry. Everything else is refused.
const CAPTURE_KEYS: &[&str] = &["kind", "id", "account", "label", "at"];

/// A label is a subject line somebody else wrote. Capped at the door rather
/// than refused, on the image rule: the caller with a pathological one still
/// has a real task to capture, and losing it over a long subject is the worse
/// failure. Whole graphemes are not worth the dependency here — this is a
/// recognisable handle in a list, not a document.
const LABEL_MAX: usize = 200;

/// Record what a task was captured from, or clear it with `None`.
///
/// The shape is a small typed pointer and deliberately nothing more:
///
/// ```json
/// {"kind": "mail", "account": "ostrander", "id": "<thread_id>",
///  "label": "SAS 2027 award nominations", "at": "2026-08-11T14:02:00Z"}
/// ```
///
/// **A pointer, never a copy, and the key list is what enforces it.** The
/// obvious convenience is to store the email's body alongside — one read, no
/// provider round-trip, works offline. It is the wrong trade twice over: the
/// graph would become a store of other people's words that everything reading
/// it treats as belief, and the copy would go stale against the thread it
/// names, so a person clicking through to "the original" would be shown
/// something the original no longer says. Refusing unknown keys makes that a
/// property of the store instead of a convention somebody remembers — a
/// caller that tries to put a `body` here is told no.
///
/// `label` is **prose somebody else chose** and is stored as a handle for a
/// human reading a list, exactly as the mail triage record's `subject` is. It
/// is not evidence about anything and must not be reasoned about.
///
/// Written by whatever captured the task, never derived — the harness that
/// read the mail knows the thread id at the moment it creates the task, and
/// reconstructing it afterwards by matching subject lines is a guess. Same
/// argument as [`set_task_session`], one field over.
pub fn set_task_captured_from(
    conn: &Connection,
    node_id: &str,
    captured_from: Option<&serde_json::Value>,
) -> Result<()> {
    let mut node = match crate::graph::get_node(conn, node_id)? {
        Some(n) => n,
        None => return Err(Error::Other(format!("{node_id} is not a node"))),
    };
    // The row is the fact, as every other mutator reads it: refusing on
    // the type here was the last writer that could refuse after a status
    // had landed (found on review).
    if !is_task(conn, node_id)? {
        return Err(Error::Other(format!("{node_id} is not a task")));
    }
    match captured_from {
        None => {
            if let serde_json::Value::Object(ref mut map) = node.properties {
                map.remove("captured_from");
            }
        }
        Some(value) => {
            node.set_property("captured_from", validate_captured_from(value)?);
        }
    }
    crate::graph::upsert_node(conn, &node)?;
    Ok(())
}

/// Bounce a malformed pointer rather than storing it — `parse_due`'s rule,
/// and it matters more here: a stored pointer nothing can follow looks
/// exactly like provenance right up until somebody clicks it.
/// Public so a caller that writes several things can refuse *before* its
/// first write: `kg_task_create` used to insert the task and then refuse
/// the pointer, leaving a task the error said was never created — and a
/// consumer that retries on "nothing was created" then stages a duplicate
/// (found on review).
pub fn validate_captured_from(value: &serde_json::Value) -> Result<serde_json::Value> {
    let object = value
        .as_object()
        .ok_or_else(|| Error::Other("captured_from must be an object".into()))?;
    if let Some(key) = object.keys().find(|k| !CAPTURE_KEYS.contains(&k.as_str())) {
        return Err(Error::Other(format!(
            "captured_from has no '{key}' field — it holds a pointer ({}), never a copy of \
             what it points at",
            CAPTURE_KEYS.join(", ")
        )));
    }
    let mut out = serde_json::Map::new();
    for key in CAPTURE_KEYS {
        let Some(raw) = object.get(*key) else {
            continue;
        };
        let text = raw
            .as_str()
            .ok_or_else(|| Error::Other(format!("captured_from.{key} must be a string")))?
            .trim();
        if text.is_empty() {
            continue;
        }
        let text = if *key == "label" && text.chars().count() > LABEL_MAX {
            let cut: String = text.chars().take(LABEL_MAX - 1).collect();
            format!("{cut}…")
        } else {
            text.to_string()
        };
        out.insert((*key).to_string(), serde_json::json!(text));
    }
    let kind = out
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| Error::Other("captured_from needs a `kind`".into()))?;
    if !CAPTURE_KINDS.contains(&kind) {
        return Err(Error::Other(format!(
            "captured_from.kind '{kind}' is not one of: {}",
            CAPTURE_KINDS.join(", ")
        )));
    }
    // Without an id there is nothing to open, and a kind alone would render a
    // "read the original" affordance over no original at all.
    if !out.contains_key("id") {
        return Err(Error::Other(format!(
            "captured_from needs an `id` — which {kind} it came from"
        )));
    }
    // Thread ids are account-scoped, so a mail pointer without its account
    // names a thread in whichever mailbox the reader happens to ask first.
    if kind == "mail" && !out.contains_key("account") {
        return Err(Error::Other(
            "captured_from.kind 'mail' needs an `account` — thread ids are account-scoped".into(),
        ));
    }
    Ok(serde_json::Value::Object(out))
}

/// The stand-in for whoever this graph is about, usable wherever a
/// `waiting_on` name is taken.
///
/// A literal rather than a lookup at the call site, because the callers that
/// need it are harnesses handing work back to a person, and a person's name is
/// exactly the thing a harness should not be carrying around.
pub const OWNER: &str = "@owner";

/// Who a `waiting_on` names, or `None` for `""`: the resolution half of
/// [`set_task_waiting_on`], public so `kg_task_update` can refuse before
/// its first write — resolved after the status landed, a typo returned an
/// error on a call that had already closed the task and retired the live
/// claim it was trying to set (found on review).
pub fn resolve_waiting_on(conn: &Connection, who: &str) -> Result<Option<crate::graph::Node>> {
    let who = who.trim();
    Ok(if who.is_empty() {
        None
    } else if who == OWNER {
        // **The one name a caller cannot be expected to know.** A harness
        // handing a task back says "this is yours now", and making it look up
        // the owner's actual name first would mean shipping that name into
        // config on every machine — and getting it wrong the day it changes.
        // The graph already records who it is about (`owner_node`, an explicit
        // mark rather than a heuristic), so this asks it.
        match crate::graph::owner_node(conn)? {
            Some(n) => Some(n),
            None => {
                return Err(Error::Other(
                    "this graph has no owner set, so `@owner` names nobody — \
                     `mecha-graph owner <node>` marks one"
                        .into(),
                ))
            }
        }
    } else {
        match crate::graph::resolve_entity(conn, who)? {
            Some(n) => Some(n),
            None => {
                return Err(Error::Other(format!(
                    "no node matches '{who}' — waiting_on must name someone the graph already knows"
                )))
            }
        }
    })
}

/// Point a task's `waiting_on` at a node, or clear it with `""`.
///
/// `@owner` ([`OWNER`]) resolves to whoever the graph is about.
///
/// **The delegation half of the board.** OmniFocus's insight is that
/// delegation is a status which suppresses an item from "what can I do now"
/// while keeping it reviewable, and `waiting` + `waiting_on` already is that —
/// this gives it an object the harness can set, so a task handed to the agent
/// is visibly held by the agent rather than merely "waiting" for reasons the
/// board cannot state.
///
/// Two rules carried from elsewhere in this file. The name must **resolve to
/// a node that already exists**, exactly as `create_task` requires of a
/// project: an implicit node on a typo is how a graph fills with junk, and
/// here it would also mean "waiting on Nadai" silently becoming a real
/// person. And the previous belief is **invalidated, never deleted** — one
/// live fact per (subject, predicate, object) is the schema's rule, and who
/// used to have the ball is exactly the history a bi-temporal store is for.
///
/// Pass `manual` for the owner's direct input and [`TASK_AGENT`] for MCP.
/// Returns the resolved name, or `None` when the field was cleared.
pub fn set_task_waiting_on(
    conn: &Connection,
    node_id: &str,
    who: &str,
    method: &str,
) -> Result<Option<String>> {
    require_task(conn, node_id)?;

    // **Resolve before retiring anything.** Retiring first and resolving after
    // means a typo does not merely fail — it *clears* who actually had the
    // ball, so `waiting_on: "Nadai"` silently turns "Nadia owes me this" into
    // "nobody owes me this" and the error message says nothing about what was
    // lost. Found by the test written for the typo protection, which is a
    // fair description of how that protection was incomplete.
    let target = resolve_waiting_on(conn, who)?;

    // Now that the answer is known, retire the old belief. Clearing and
    // re-pointing are the same operation from here, so neither can leave two
    // live claims about who owes this.
    //
    // A **valid-time close**, not an invalidation, and this changed with the
    // entity filter. Handing a task from one person to another does not mean
    // the first never had it — they did, and then it moved. Invalidating said
    // the opposite, so a reassigned task disappeared from the first person
    // entirely while the same task merely *finished* under them was kept: two
    // ways of ceasing to owe something, recorded as if one of them had never
    // happened. `polarity = 'positive'` for the same reason as the other two
    // closes: a live negative is a recorded denial, and reassignment is not
    // this function's licence to retract it.
    // **Clearing is editorial; re-pointing is temporal.** A hand-off closes
    // in valid time — they held it, then it moved — while `waiting_on: ""`
    // retracts, because it is the only correction gesture this predicate has
    // and `about_remove` cannot reach it.
    //
    // The clear deliberately reaches rows that are already CLOSED, not just
    // live ones, and that is the difference between a correction and a
    // half-correction. The common way to fix a mis-set name is to name the
    // right person — `waiting_on: "Wren"` when the row says Nadia — which is
    // a re-point, so Nadia's row ends up closed-positive. `waiting_on` reads
    // through `valid_to`, so she keeps the task on her card forever, and a
    // later clear scoped to live rows would not touch hers. An editorial
    // close is editorial whenever you notice it.
    //
    // The cost, stated rather than discovered: "they held it, then nobody
    // did" is recorded as if they never held it, and a clear after a genuine
    // hand-off chain retracts the whole chain rather than the last link. Both
    // are rarer than a mis-set name, and a wrong claim about a real person
    // that no command can remove is the worse failure.
    // **Re-stating the current holder is a no-op, not a hand-off.** Closing
    // and re-asserting the same claim would make that person their own
    // predecessor: `previously_waiting_on` means "who held it before", and it
    // reads closed-but-true rows, so the current holder would appear in their
    // own history — once more on every repeat. Idempotence matters here
    // because the natural way to confirm an obligation is to state it again,
    // and a re-sync or a retried tool call does exactly that.
    //
    // Not a problem under the old code, which invalidated on re-point: those
    // rows were invisible to both the history arm of the filter and to
    // `previously_waiting_on`. Moving to a valid-time close is what made
    // churn visible, and this is its other half.
    if let Some(t) = &target {
        // Parked, a wait would be on no default board or review.
        bring_back_if_parked(conn, node_id, &Who::default())?;
        let already: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM fact_current
              WHERE subject_id = ?1 AND predicate = 'waiting_on' AND object_id = ?2",
            params![node_id, t.id],
            |r| r.get(0),
        )?;
        if already {
            return Ok(Some(t.name.clone()));
        }
    }
    let how = if target.is_none() {
        Retire::NeverTrue
    } else {
        Retire::Ended
    };
    retire_task_facts(conn, node_id, "waiting_on", how)?;

    let Some(target) = target else {
        return Ok(None);
    };
    let task_name: String = conn.query_row(
        "SELECT name FROM nodes WHERE id = ?1",
        params![node_id],
        |r| r.get(0),
    )?;
    let uid = crate::fact::assert_fact(
        conn,
        node_id,
        "waiting_on",
        Some(&target.id),
        None,
        &format!("{task_name} is waiting on {}", target.name),
        None,
        None,
        1.0,
        method,
    )?;

    // **A finished task cannot acquire a live obligation, whoever asks.**
    //
    // Ordering `status` last in `kg_task_update` closed the one-call form of
    // this and left the two-call form open: `{status: "done"}` in one turn,
    // `{waiting_on: "Nadia"}` in the next, and nothing runs afterwards to
    // close it — `set_task_status` is the only thing that does, and it has
    // already been. From then on every entity-anchored read of that person
    // carries a ball they handed back, which is the exact sentence
    // `set_task_status`'s doc uses for why the close exists. Guarding the
    // caller was fixing the symptom; the invariant belongs on the writer,
    // where no call shape can route around it.
    //
    // Closed rather than refused, because the intent is legitimate and worth
    // keeping: "Nadia had owed this" is true, and recording it as history
    // gives `previously_waiting_on` and the entity filter something real.
    // Only the *live* claim is impossible. Valid time ends now and starts
    // wherever it started, so this is an obligation that ended, not one that
    // never was.
    let closed: bool = conn.query_row(
        "SELECT status IN ('done','dropped') FROM task_detail WHERE node_id = ?1",
        params![node_id],
        |r| r.get(0),
    )?;
    if closed {
        crate::fact::close_valid_time(conn, &uid, None)?;
    }
    Ok(Some(target.name))
}

/// Resolve an `about` target, honouring the [`OWNER`] sentinel.
///
/// One definition, used by add, remove and every guard in front of them —
/// so a caller cannot be told a name is fine by one and rejected by the
/// other. `@owner` on a graph with no owner set is an error rather than a
/// miss, because the two mean different things to the caller.
pub fn resolve_about(conn: &Connection, what: &str) -> Result<Option<crate::graph::Node>> {
    let what = what.trim();
    if what == OWNER {
        return Ok(Some(crate::graph::owner_node(conn)?.ok_or_else(|| {
            Error::Other(
                "this graph has no owner set, so `@owner` names nobody — \
                 `mecha-graph owner <node>` marks one"
                    .into(),
            )
        })?));
    }
    // A node id resolves too, and it has to: the ambiguity refusal below
    // tells the caller to name an id instead, and advice a function cannot
    // honour is worse than no advice. Names first here — where
    // `resolve_parent` tries the id first, because a parent's id is what
    // the board hands out and must come back to the same node even when
    // another node's *name* is that id (`repair_node_id_payloads` exists
    // for those). An `about` is normally given by name, so this order
    // stands; the two differ on that one string, and this comment says so
    // rather than claiming the collision does not happen.
    if let Some(node) = crate::graph::resolve_entity(conn, what)? {
        return Ok(Some(node));
    }
    crate::graph::get_node(conn, what)
}

/// Every rule an `about` target must satisfy, in **one** place.
///
/// This is what a pre-flight guard has to call. A guard that only checked
/// resolvability while the writer also refused ambiguity and task targets was
/// weaker than the thing it guarded, which is worse than no guard: the check
/// passed, `create_task` ran, and *then* the writer refused — leaving a task
/// with no association and an error carrying no id, so the caller retried and
/// made a second one. The whole point of checking first is that the answer
/// binds the write that follows.
///
/// - **Ambiguity is surfaced, never resolved by sort order.** `about` is
///   permanent by design, so this is where a wrong guess becomes
///   unrecoverable, and `resolve_entity` takes `.next()` — two people called
///   Wren meant whichever sorted first, with a byte-identical echo either
///   way. ARCHITECTURE §2: an ambiguous name never auto-links.
/// - **A task is not something another task is about.** The title scan
///   excludes task nodes and `alias_pairs` warns every new caller to do the
///   same; only the manual path did not.
pub fn validate_about_target(conn: &Connection, what: &str) -> Result<crate::graph::Node> {
    let what = what.trim();
    if what.is_empty() {
        return Err(Error::Other("about needs a name".into()));
    }
    if what != OWNER {
        let matches = crate::graph::resolve_entity_all(conn, what)?;
        if matches.len() > 1 {
            let names: Vec<String> = matches
                .iter()
                .map(|n| format!("{} ({})", n.name, n.id))
                .collect();
            return Err(Error::Other(format!(
                "'{what}' matches {} nodes — name the id instead, since an \
                 `about` is permanent: {}",
                matches.len(),
                names.join(", ")
            )));
        }
    }
    let target = resolve_about(conn, what)?.ok_or_else(|| {
        Error::Other(format!(
            "no node matches '{what}' — about must name something the graph already knows"
        ))
    })?;
    if target.node_type == "task" {
        return Err(Error::Other(format!(
            "'{}' is a task — `about` files a task under a person, project or \
             topic, not under another task",
            target.name
        )));
    }
    Ok(target)
}

/// Associate a task with an entity it concerns, as a live `about` fact.
///
/// Multi-valued, unlike [`set_task_waiting_on`]: a task can be about several
/// people and topics at once, and there is no single answer to retire when a
/// second one arrives. So this *adds*; [`remove_task_about`] is the inverse.
///
/// Same resolution rule as `waiting_on`, for the same reason: the name must
/// already be a node. Minting one here would let a typo create a plausible
/// looking person nobody ever meant, and a task filed under them is worse
/// than a task filed under nobody — it reads as an answer.
///
/// Idempotent. The live-fact unique index already forbids a duplicate
/// (subject, predicate, object), so re-adding the same association returns
/// the existing name rather than failing; a caller re-running a scan should
/// not have to care.
///
/// Pass `manual` for the owner's direct input and [`TASK_AGENT`] for MCP.
pub fn add_task_about(
    conn: &Connection,
    node_id: &str,
    what: &str,
    method: &str,
) -> Result<String> {
    require_task(conn, node_id)?;
    let what = what.trim();
    if what.is_empty() {
        return Err(Error::Other("about needs a name".into()));
    }
    let target = validate_about_target(conn, what)?;
    let task_name: String = conn.query_row(
        "SELECT name FROM nodes WHERE id = ?1",
        params![node_id],
        |r| r.get(0),
    )?;
    crate::fact::assert_fact(
        conn,
        node_id,
        "about",
        Some(&target.id),
        None,
        &format!("{task_name} is about {}", target.name),
        None,
        None,
        1.0,
        method,
    )?;
    Ok(target.name)
}

/// Drop a task's association with an entity. Returns whether one was there.
///
/// A **valid-time close**, not an invalidation: "this task is no longer
/// filed under Nadia" says the association ended, not that it was never
/// true, and the history behind it stays readable. `invalidated_at` is for
/// beliefs that were wrong — see `fact::invalidate_never_true`.
///
/// An unresolvable name is an **error**, the same as it is when adding one.
/// Returning `Ok(false)` for it conflates "there was nothing to remove" with
/// "I could not tell what you meant", and the caller most likely to hit it
/// is one that mistyped a name it intended to remove — which then reports
/// success for a removal that never happened.
pub fn remove_task_about(conn: &Connection, node_id: &str, what: &str) -> Result<bool> {
    require_task(conn, node_id)?;
    let target = resolve_about(conn, what)?.ok_or_else(|| {
        Error::Other(format!(
            "no node matches '{}' — nothing was removed",
            what.trim()
        ))
    })?;
    let n = conn.execute(
        // `polarity = 'positive'`: this closes the *claim* that the task is
        // about someone. A live negative is the record that it was denied,
        // which is a different statement and not this function's to retire —
        // closing it would erase the rejection memory that stops the denial
        // being re-proposed.
        "UPDATE fact SET valid_to = datetime('now')
          WHERE subject_id = ?1 AND predicate = 'about' AND object_id = ?2
            AND polarity = 'positive'
            AND valid_to IS NULL AND invalidated_at IS NULL",
        params![node_id, target.id],
    )?;
    Ok(n > 0)
}

/// What one pass of [`propose_task_entities`] did.
#[derive(Debug, Default, Serialize)]
pub struct TaskScanReport {
    /// Open tasks examined. Every one of them, associated or not — the
    /// per-pair guard decides what to propose, so a task already filed under
    /// a project is still read in case a second entity now matches.
    pub scanned: usize,
    /// Associations that would be (or were) minted live at tier `shadow`.
    /// Counted identically on a survey and an apply, so the dry run's number
    /// is the one the apply produces.
    pub minted: usize,
    /// Strong matches already asserted; the scan is re-runnable.
    pub already: usize,
    /// Weak matches (a bare first name) refused for want of corroboration.
    pub refused_weak: usize,
    /// The `limit` stopped the pass before it ran out of matches, so
    /// `minted` is a floor rather than the total.
    pub capped: bool,
}

/// Scan task titles for entities the graph already knows, and mint the
/// matches as **shadow** `about` facts (review-on-use).
///
/// Why shadow and not direct: a task the owner typed is an instruction, but
/// "this title contains a word that is also a person's name" is an
/// inference, and inference does not get to land as settled fact. Shadow is
/// the tier that already means exactly this — live and retrievable, labeled
/// unreviewed, rank-discounted, earning a human verdict the first time a
/// query actually serves it. So the board is useful today without anything
/// pretending to be more certain than it is.
///
/// **Strong matches only.** `alias_verdict` lets a weak match (a bare first
/// name) through when other strong matches in the same episode corroborate
/// it. A task title is one line — there is no corroborating context to be
/// had, and the 2026-08-24 repair is what happens when a bare first name is
/// trusted without it. Here a weak match is always refused, and counted so
/// the refusal is visible rather than silent.
///
/// Tasks are excluded as *targets*: their names live in `nodes` like any
/// other, so without this every task links to every task sharing a word.
/// `apply = false` surveys without writing; `limit` caps how many
/// associations one pass will mint (0 = no cap).
///
/// Both borrowed from the two neighbours that already had them —
/// [`repair_unparseable_dates`]'s opt-in and `convert_pending_to_shadow`'s
/// bound. Without either, one invocation mints every matching pair on the
/// graph as a live shadow fact and reports the counts afterwards, which is
/// the wrong order for a command whose output a human is meant to judge.
pub fn propose_task_entities(
    conn: &Connection,
    apply: bool,
    limit: usize,
) -> Result<TaskScanReport> {
    let mut report = TaskScanReport::default();
    let pairs = crate::episode::alias_pairs(conn)?;
    // One entry per (task, TARGET NODE), not per matching name. `alias_pairs`
    // groups by name, so a node answering to several of them contributes a
    // row each; a title containing two of one node's names was minted once —
    // the pair guard sees the second — but counted twice, so the survey
    // promised more than the apply delivered.
    let mut seen_targets: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();

    // Every OPEN task, including ones that already carry an association.
    //
    // An earlier cut excluded any task with an `about` row, which looked like
    // cheap work-avoidance and was actually a second bug: association is
    // per-PAIR, so a task already filed under a project could never afterwards
    // be filed under a person whose node appeared later. It also made
    // `TaskScanReport.already` structurally unreachable — the counter could
    // only be incremented by tasks the query had just excluded, so a nightly
    // would report `0 already live` forever while skipping every one of them.
    // The per-pair guard below is the real gate; this query only decides
    // which tasks are worth reading.
    //
    // done/dropped stay out: filing fresh unreviewed claims onto archived work
    // spends a human's review budget on things nobody will act on. Closed
    // tasks that are already associated remain findable — this declines to
    // invent new claims about them, not to remember old ones.
    // `ORDER BY` because a capped survey and the apply after it must walk the
    // tasks in the same order, or the preview describes a different five.
    let mut stmt = conn.prepare(
        "SELECT n.id, n.name FROM nodes n JOIN task_detail td ON td.node_id = n.id
          WHERE td.status NOT IN ('done','dropped')
          ORDER BY n.created_at ASC, n.id ASC",
    )?;
    let tasks: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);

    let mut scanned_fully = 0usize;
    for (task_id, task_name) in tasks {
        report.scanned += 1;
        let lower = task_name.to_lowercase();
        for (name, node_id, weak) in &pairs {
            if node_id == &task_id || !crate::episode::appears_in(&lower, name) {
                continue;
            }
            // Node type BEFORE weakness: a task is not a candidate target at
            // all, so a weak alias pointing at one is not a refusal, it is a
            // non-event. Counting it inflates `refused_weak` with matches
            // that were never on offer, and that number is meant to be read.
            let node_type: String = conn.query_row(
                "SELECT node_type FROM nodes WHERE id = ?1",
                params![node_id],
                |r| r.get(0),
            )?;
            if node_type == "task" {
                continue;
            }
            // Deduped before counting, for the same reason the node-type
            // check was hoisted above this: a node reachable through several
            // weak aliases is ONE refusal, not one per spelling, and this
            // number is meant to be read.
            if !seen_targets.insert((task_id.clone(), node_id.clone())) {
                continue;
            }
            if *weak {
                report.refused_weak += 1;
                continue;
            }
            let target_name: String = conn.query_row(
                "SELECT name FROM nodes WHERE id = ?1",
                params![node_id],
                |r| r.get(0),
            )?;
            // **Rejection memory.** `fact`, not `fact_current`, and that is
            // what makes a human verdict survive the next scan. A refuted
            // association carries `invalidated_at`; a removed one carries
            // `valid_to`; neither is live, so a `fact_current` test sees an
            // absence and proposes it again. On a nightly that means every
            // association a person ever rejected is re-minted forever, and
            // each re-refutation feeds the class ledger a fresh verdict on
            // a question already answered.
            //
            // This path cannot lean on `precheck`, where rejection memory
            // normally lives, because `mint_shadow_candidate` goes straight
            // from `propose_fact` to a live shadow fact. `link_knn` (removed
            // 2026-12-14) had this exact bug for a month — so the guard is: has this
            // pair EVER been asserted, in any state?
            let seen: bool = conn.query_row(
                "SELECT COUNT(*) > 0 FROM fact
                  WHERE subject_id = ?1 AND predicate = 'about' AND object_id = ?2",
                params![task_id, node_id],
                |r| r.get(0),
            )?;
            if seen {
                report.already += 1;
                continue;
            }
            // The cap is checked on BOTH paths, above the apply guard, or the
            // survey counts every match while the apply files `limit` of them
            // and the preview a human is meant to judge disagrees with the
            // run. Counted whether or not it is written, so the dry number is
            // the number the apply produces.
            if limit > 0 && report.minted == limit {
                report.capped = true;
                // `scanned` counts tasks READ, and the early return happens
                // partway through one — so without this the report says it
                // scanned three tasks when it read three and stopped inside
                // the third. A count that stops mid-item is off by one in the
                // direction that looks like less work was done.
                report.scanned = scanned_fully;
                return Ok(report);
            }
            report.minted += 1;
            if !apply {
                continue;
            }
            let proposed = crate::fact::ProposedFact {
                subject: task_name.clone(),
                predicate: "about".into(),
                object: Some(target_name.clone()),
                object_value: None,
                statement: format!("{task_name} is about {target_name}"),
                valid_from: None,
                confidence: Some(0.6),
                tags: None,
                // Set, because this producer derived the pair FROM nodes —
                // it never guessed at a name. That is what keeps two
                // genuinely distinct same-named people from folding into
                // one another at accept time.
                subject_node: Some(task_id.clone()),
                object_node: Some(node_id.clone()),
            };
            let cid = crate::fact::propose_fact(conn, &proposed, "linker:task-title", None)?;
            crate::fact::mint_shadow_candidate(conn, cid)?;
        }
        scanned_fully += 1;
    }
    Ok(report)
}

/// The entities a task is currently about, as `(node_id, name)`.
pub fn task_about(conn: &Connection, node_id: &str) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT an.id, an.name FROM fact_current af
         JOIN nodes an ON an.id = af.object_id
         WHERE af.subject_id = ?1 AND af.predicate = 'about'
         ORDER BY an.name",
    )?;
    let rows = stmt
        .query_map(params![node_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(rows)
}

/// How a task's association stops applying.
#[derive(Debug, Clone, Copy)]
enum Retire {
    /// True then, false now — the work finished, or the ball moved on.
    Ended,
    /// It should not have been said. Retracts.
    NeverTrue,
}

/// Retire a task's live facts for one predicate, **through the shared
/// primitives** rather than with SQL of our own.
///
/// Four hand-written `UPDATE fact SET …` statements had accumulated here,
/// and one of them was wrong in a way that only the primitive knows about:
/// `facts_as_of` filters on valid time ALONE and never reads
/// `invalidated_at`, so setting that column by itself retracts a claim from
/// every live surface while leaving it answering every as-of date before
/// now. `invalidate_never_true` exists because of that, and collapses valid
/// time to a zero-length window as well. Re-deriving a primitive's SQL is
/// how you get its `WHERE` clause and miss its reasoning.
fn retire_task_facts(
    conn: &Connection,
    node_id: &str,
    predicate: &str,
    how: Retire,
) -> Result<usize> {
    // Positive only, on every path: a live negative is a recorded denial,
    // and none of these operations is a licence to retract one.
    //
    // **Scope follows the verb.** `Ended` means "stop what is currently
    // true", so it takes only live rows. `NeverTrue` is a correction, and a
    // correction has to reach rows that a hand-off already closed — the
    // common way to fix a wrong name is to name the right person, which
    // leaves the wrong one closed-but-positive and still on their card. An
    // earlier cut wrote that second case as inline SQL beside this helper,
    // which left `NeverTrue` unconstructed (rustc said so) and re-derived
    // the exact thing the doc above warns against.
    let live_only = matches!(how, Retire::Ended);
    let mut stmt = conn.prepare(
        "SELECT uid FROM fact
          WHERE subject_id = ?1 AND predicate = ?2 AND polarity = 'positive'
            AND invalidated_at IS NULL
            AND (?3 = 0 OR valid_to IS NULL)",
    )?;
    let uids: Vec<String> = stmt
        .query_map(params![node_id, predicate, live_only as i64], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    drop(stmt);
    for uid in &uids {
        match how {
            Retire::Ended => crate::fact::close_valid_time(conn, uid, None)?,
            Retire::NeverTrue => crate::fact::invalidate_never_true(conn, uid)?,
        }
    }
    Ok(uids.len())
}

/// Guard shared by every task mutator: the id must actually be a task.
///
/// Factored out of [`set_task_waiting_on`], which had it inline. Two copies
/// of "is this a task" is one copy away from a mutator that forgets to ask
/// and writes a `waiting_on` onto a person node.
fn require_task(conn: &Connection, node_id: &str) -> Result<()> {
    let is_task: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM task_detail WHERE node_id = ?1",
        params![node_id],
        |r| r.get(0),
    )?;
    if !is_task {
        return Err(Error::Other(format!("{node_id} is not a task")));
    }
    Ok(())
}

/// The one check `set_task_status` makes before it writes, on its own so
/// the MCP update's pre-flight can make it before the first write — a
/// status the writer would refuse came back without the "nothing was
/// changed" clause every other refusal carries, though nothing had been
/// written (found on review).
pub fn validate_status(status: &str) -> Result<()> {
    if !TASK_STATUSES.contains(&status) {
        return Err(Error::Other(format!(
            "unknown task status '{status}' (one of {})",
            TASK_STATUSES.join("|")
        )));
    }
    Ok(())
}
/// Move a task through its lifecycle. Sets/clears `completed_at` so 'done'
/// carries a timestamp and reopening clears it.
///
/// **Closing a task closes its `waiting_on`**, and that is a valid-time
/// close, not an invalidation: nobody owes a finished task, so the claim
/// stopped being true — it was not wrong. Without this the fact stays live
/// forever and every future read of that person says they still hold a ball
/// they handed back months ago; `facts_for_node` is bidirectional, so it is
/// their card that carries it, not the task's.
///
/// The task stays findable under that person afterwards, because the entity
/// filter unions `about` with `waiting_on` and reads `fact` history rather
/// than only what is live. That union is the whole reason this close is
/// safe: retiring the live claim does not retire the association.
///
/// Reopening deliberately does **not** resurrect it. Who owes a reopened
/// task is a new question with a new answer, and guessing the old one is how
/// a person silently re-acquires an obligation nobody gave them.
pub fn set_task_status(conn: &Connection, node_id: &str, status: &str) -> Result<()> {
    set_task_status_by(conn, node_id, status, &Who::default())
}

/// [`set_task_status`], with who the caller says made the move ([`Who`])
/// written on its log line.
///
/// **Every status change is logged here, in the same savepoint as the
/// change** (`task_event`, see [`TaskEvent`]): this is the one writer of
/// `task_detail.status`, so a line written here cannot be skipped by a
/// surface, and a move whose line cannot be written does not happen. A call
/// that leaves the status where it was writes no line.
///
/// A task in Someday moves only for the owner, and comes back as it does.
/// Anyone else is refused: a moved task still parked is on no default board.
pub fn set_task_status_by(conn: &Connection, node_id: &str, status: &str, who: &Who) -> Result<()> {
    validate_status(status)?;
    who.validate()?;
    conn.execute_batch("SAVEPOINT set_task_status")?;
    let result = (|| -> Result<()> {
        let was: Option<String> = conn
            .query_row(
                "SELECT status FROM task_detail WHERE node_id = ?1",
                params![node_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(was) = was else {
            return Err(Error::Other(format!("{node_id} is not a task")));
        };
        if was != status && who.actor != Some("owner") {
            let parked: bool = conn.query_row(
                "SELECT parked_at IS NOT NULL FROM task_detail WHERE node_id = ?1",
                params![node_id],
                |r| r.get(0),
            )?;
            if parked {
                return Err(Error::Other(
                    "bring this task back from Someday before changing status".into(),
                ));
            }
        }
        conn.execute(
            "UPDATE task_detail SET status = ?2,
                    completed_at = CASE WHEN ?2 IN ('done','dropped')
                                        THEN COALESCE(completed_at, datetime('now'))
                                        ELSE NULL END
             WHERE node_id = ?1",
            params![node_id, status],
        )?;
        if was != status {
            record_task_event(conn, node_id, EVENT_STATUS, Some(&was), status, who)?;
            if who.actor == Some("owner") {
                bring_back_if_parked(conn, node_id, who)?;
            }
        }
        if matches!(status, "done" | "dropped") {
            retire_task_facts(
                conn,
                // Positive only, same reason as `remove_task_about`: a live
                // negative `waiting_on` is a recorded denial that nobody owes
                // this, and finishing the task does not make that denial stop
                // being true.
                node_id,
                "waiting_on",
                Retire::Ended,
            )?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            conn.execute_batch("RELEASE set_task_status")?;
            Ok(())
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO set_task_status; RELEASE set_task_status");
            Err(e)
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ParkCandidate {
    pub node_id: String,
    pub last_activity_at: String,
}

/// Read only. The harness checks its runs and asks before sending the
/// observed activity back to park_task.
pub fn park_candidates(conn: &Connection, days: u32, now: &str) -> Result<Vec<ParkCandidate>> {
    if chrono::NaiveDate::parse_from_str(now, "%Y-%m-%d").is_err()
        && chrono::NaiveDateTime::parse_from_str(now, "%Y-%m-%d %H:%M:%S%.f").is_err()
        && chrono::NaiveDateTime::parse_from_str(now, "%Y-%m-%dT%H:%M:%S%.f").is_err()
        && chrono::DateTime::parse_from_rfc3339(now).is_err()
    {
        return Err(Error::Other(
            "supply an ISO date or timestamp for --now".into(),
        ));
    }
    let mut stmt = conn.prepare(
        "SELECT t.node_id, a.last_activity_at
         FROM task_detail t JOIN nodes n ON n.id=t.node_id
         JOIN task_activity a ON a.node_id=t.node_id
         WHERE t.parked_at IS NULL AND t.status NOT IN ('done','dropped','waiting')
           AND julianday(a.last_activity_at) <= julianday(?1)-?2
           AND (t.due_at IS NULL OR julianday(t.due_at)<=julianday(?1))
           AND (t.defer_until IS NULL OR julianday(t.defer_until)<=julianday(?1))
           AND t.now=0
           AND coalesce(json_type(n.properties,'$.position'),'') NOT IN ('integer','real')
           AND NOT EXISTS (SELECT 1 FROM fact_current f WHERE f.subject_id=t.node_id AND f.predicate='waiting_on')
         ORDER BY a.last_activity_at, t.node_id")?;
    let rows = stmt.query_map(params![now, days], |r| {
        Ok(ParkCandidate {
            node_id: r.get(0)?,
            last_activity_at: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Compare and mark in one write. A stale sweep cannot hide a newer edit.
/// A waiting task is refused here as well as in the preview: the board hands
/// out the same stamp, and parking would hide what someone owes the owner.
pub fn park_task(conn: &Connection, task: &str, last_activity_at: &str, who: &Who) -> Result<()> {
    who.validate()?;
    crate::redact::in_savepoint(conn, "park_task", || {
        let who = Who {
            actor: Some(closed_actor(who.actor)),
            surface: who.surface,
        };
        let changed = conn.execute(
            "UPDATE task_detail SET parked_at=strftime('%Y-%m-%d %H:%M:%f','now'), parked_by=?3
             WHERE node_id=?1 AND parked_at IS NULL AND status NOT IN ('done','dropped','waiting')
               AND NOT EXISTS (SELECT 1 FROM fact_current f WHERE f.subject_id=?1 AND f.predicate='waiting_on')
               AND (SELECT last_activity_at FROM task_activity WHERE node_id=?1)=?2",
            params![task, last_activity_at, who.actor],
        )?;
        if changed == 0 {
            return Err(Error::Other(format!(
                "{task} changed, is parked, is waiting or is no longer open"
            )));
        }
        record_task_event(conn, task, EVENT_SOMEDAY, Some("active"), "parked", &who)
    })
}

pub fn bring_back_task(conn: &Connection, task: &str, who: &Who) -> Result<()> {
    who.validate()?;
    crate::redact::in_savepoint(conn, "bring_back_task", || {
        require_task(conn, task)?;
        bring_back_if_parked(conn, task, who)
    })
}

/// Whatever keeps a task out of Someday also brings it back: an owner's
/// status change, a wait, a date, or the now flag.
fn bring_back_if_parked(conn: &Connection, task: &str, who: &Who) -> Result<()> {
    let changed = conn.execute(
        "UPDATE task_detail SET parked_at=NULL, parked_by=NULL
        WHERE node_id=?1 AND parked_at IS NOT NULL",
        [task],
    )?;
    if changed != 0 {
        let who = Who {
            actor: Some(closed_actor(who.actor)),
            surface: who.surface,
        };
        record_task_event(conn, task, EVENT_SOMEDAY, Some("parked"), "active", &who)?;
    }
    Ok(())
}

/// A task was created: the first line of its log.
pub const EVENT_CREATED: &str = "created";
/// A task's status moved from one word to another.
pub const EVENT_STATUS: &str = "status";
pub const EVENT_NOTES: &str = "notes";
pub const EVENT_NOW: &str = "now";
pub const EVENT_SHAPE: &str = "shape";
pub const EVENT_SOMEDAY: &str = "someday";
pub const EVENT_PROJECT: &str = "project";
pub const EVENT_LANE: &str = "lane";
pub const EVENT_UNKNOWN: &str = "unknown";

pub(crate) fn read_task_word(word: String, words: &[&str]) -> String {
    if words.contains(&word.as_str()) {
        word
    } else {
        EVENT_UNKNOWN.to_owned()
    }
}

/// The longest word [`Who`] carries.
pub const WHO_WORD_MAX: usize = 40;

/// Who a caller says changed a task, and through which door.
///
/// **A claim, never proof.** Both words are stored as given. A caller that
/// reaches this through the MCP tools can say anything, so no reader may
/// take `actor` as evidence that the owner acted; it is what the caller
/// said, on `kg_upsert`'s rule for a source label. `None` is "the caller did
/// not say", and is stored as NULL, never as a word.
///
/// Each word is short and plain (lowercase letters, digits, `-`, `_`, `:`),
/// so the log holds labels and cannot be used to carry text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Who<'a> {
    pub actor: Option<&'a str>,
    pub surface: Option<&'a str>,
}

impl<'a> Who<'a> {
    /// For a filing that moved because a node was merged or retyped. The
    /// owner chose the merge, not to take a label off a task, and
    /// [`check_automatic_project`] reads an owner's line as exactly that.
    pub(crate) fn by_product(&self) -> Self {
        Who {
            actor: Some("harness"),
            surface: self.surface,
        }
    }

    /// A change made through `surface`, by nobody the caller named.
    pub fn through(surface: &'a str) -> Self {
        Who {
            actor: None,
            surface: Some(surface),
        }
    }

    /// Refuse a word that is empty, too long or not plain.
    pub fn validate(&self) -> Result<()> {
        for (name, word) in [("actor", self.actor), ("surface", self.surface)] {
            let Some(word) = word else { continue };
            let plain = !word.is_empty()
                && word.len() <= WHO_WORD_MAX
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_:".contains(&b));
            if !plain {
                return Err(Error::Other(format!(
                    "`{name}` must be one plain word of at most {WHO_WORD_MAX} characters \
                     (lowercase letters, digits, '-', '_', ':')"
                )));
            }
        }
        Ok(())
    }
}

/// One line of a task's log. Notes leave only a change marker.
///
/// Holds ids, short labels and a time, and nothing a task says. A task that
/// stops being a task (a retype, a deleted node) keeps its lines and gets no
/// closing one: a log whose last line is open and whose task has no board
/// row is that case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskEvent {
    pub id: i64,
    pub task_id: String,
    /// An unrecognized event from a newer writer reads as [`EVENT_UNKNOWN`].
    pub kind: String,
    /// Previous value, when applicable.
    pub from: Option<String>,
    /// New value, note change marker or project action.
    pub to: String,
    /// UTC, `YYYY-MM-DD HH:MM:SS`, as the board's other stamps are.
    pub at: String,
    /// The caller's claim, see [`Who`].
    pub actor: Option<String>,
    pub surface: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_fields: Option<Vec<String>>,
}

const WORK_KINDS: &[&str] = &[
    "offer_made",
    "offer_shown",
    "offer_taken",
    "offer_declined",
    "offer_expired",
    "brief_proposed",
    "brief_approved",
    "ask_raised",
    "ask_answered",
];
const BRIEF_FIELDS: &[&str] = &[
    "deliverable",
    "goes_to",
    "preview",
    "steps",
    "people_to_ask",
    "done_when",
];

/// A single observation. The time is the time of the act, even on retry.
/// The writer checks the vocabulary and the fields each kind may carry.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkEvent {
    pub event_id: String,
    pub item_id: String,
    pub at: chrono::DateTime<chrono::Utc>,
    pub kind: String,
    pub shape: Option<String>,
    pub ask_id: Option<String>,
    pub changed_fields: Option<Vec<String>>,
}

/// Short on purpose, as [`WHO_WORD_MAX`] is: a long id in base64url's own
/// alphabet would carry text into a log that holds none. A node id
/// (`task-<uuid>`, 41) and a UUID (36) both fit.
const OPAQUE_ID_MAX: usize = 64;

fn opaque_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= OPAQUE_ID_MAX
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

/// Append only. A lost acknowledgement can be retried, but a collision
/// with a different observation must never be acknowledged.
///
/// `who` is what the caller said, as on every line. It is not part of the
/// observation, so a retry that names itself differently is still a retry.
/// The log keeps whole seconds, and two times inside one second are one.
pub fn record_work_event(conn: &Connection, task: &str, event: &WorkEvent, who: Who) -> Result<()> {
    who.validate()?;
    let kind = event.kind.as_str();
    if !WORK_KINDS.contains(&kind)
        || !opaque_id(task)
        || !opaque_id(&event.event_id)
        || !opaque_id(&event.item_id)
        || event.ask_id.is_some() != matches!(kind, "ask_raised" | "ask_answered")
        || event.ask_id.as_deref().is_some_and(|id| !opaque_id(id))
        || event.shape.is_some() != (kind == "offer_made")
        || event
            .shape
            .as_deref()
            // `unknown` is a reading too: looked at, and could not tell.
            .is_some_and(|s| !TASK_SHAPES.contains(&s))
        || event.changed_fields.is_some() != (kind == "brief_approved")
        || event.changed_fields.as_ref().is_some_and(|fields| {
            fields.len() > BRIEF_FIELDS.len()
                || fields
                    .iter()
                    .enumerate()
                    .any(|(i, f)| !BRIEF_FIELDS.contains(&f.as_str()) || fields[..i].contains(f))
        })
    {
        return Err(Error::Other(
            "invalid work event ids, kind, shape or changed fields".into(),
        ));
    }
    // The one time in this log a caller claims, since a retry may come long
    // after the act. Five minutes allow for a clock that runs fast. A later
    // claim is refused.
    if event.at > chrono::Utc::now() + chrono::Duration::minutes(5) {
        return Err(Error::Other("a work event cannot be in the future".into()));
    }
    let at = event.at.format("%Y-%m-%d %H:%M:%S").to_string();
    let fields = event
        .changed_fields
        .as_ref()
        .map(|fields| {
            // A set: its order is the caller's serializer talking. Stored
            // sorted, or an honest retry would read as another observation.
            let mut fields: Vec<&str> = fields.iter().map(String::as_str).collect();
            fields.sort_unstable();
            serde_json::to_string(&fields)
        })
        .transpose()?;
    let to = event.shape.as_deref().unwrap_or("recorded");
    let args = params![
        task,
        kind,
        to,
        at,
        event.event_id,
        event.item_id,
        event.ask_id,
        fields
    ];
    let inserted = conn.execute(
        "INSERT INTO task_event (task_id, kind, to_status, at, event_id, item_id, ask_id, changed_fields, actor, surface)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10
         WHERE EXISTS (SELECT 1 FROM task_detail WHERE node_id = ?1)
         ON CONFLICT(event_id) DO NOTHING",
        params![
            task,
            kind,
            to,
            at,
            event.event_id,
            event.item_id,
            event.ask_id,
            fields,
            who.actor,
            who.surface
        ],
    )?;
    if inserted == 0
        && !conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM task_event WHERE task_id=?1 AND kind=?2 AND to_status=?3
          AND at=?4 AND event_id=?5 AND item_id=?6 AND ask_id IS ?7 AND changed_fields IS ?8)",
            args,
            |r| r.get::<_, bool>(0),
        )?
    {
        // Two answers, since a client drops the one and must mend the other.
        return Err(Error::Other(if is_task(conn, task)? {
            "this work event id already names a different event".into()
        } else {
            format!("{task} is not a task, so it takes no work event")
        }));
    }
    Ok(())
}

fn closed_actor(actor: Option<&str>) -> &str {
    match actor {
        Some(word @ ("owner" | "run" | "harness" | "model")) => word,
        _ => EVENT_UNKNOWN,
    }
}

// Record ids separately from the action word. Renames and merges must
// never rewrite what was applied or turn a name into log text.
pub(crate) fn record_project_change(
    conn: &Connection,
    task: &str,
    from: Option<&str>,
    to: Option<&str>,
    who: &Who,
) -> Result<()> {
    if from == to {
        return Ok(());
    }
    who.validate()?;
    let action = if from.is_none() {
        "applied"
    } else if to.is_none() {
        "cleared"
    } else {
        "changed"
    };
    conn.execute(
        "INSERT INTO task_event(task_id,kind,to_status,from_project_id,to_project_id,actor,surface)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            task,
            EVENT_PROJECT,
            action,
            from,
            to,
            closed_actor(who.actor),
            who.surface
        ],
    )?;
    Ok(())
}

fn record_task_event(
    conn: &Connection,
    task_id: &str,
    kind: &str,
    from: Option<&str>,
    to: &str,
    who: &Who,
) -> Result<()> {
    conn.execute(
        "INSERT INTO task_event (task_id, kind, from_status, to_status, actor, surface)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![task_id, kind, from, to, who.actor, who.surface],
    )?;
    Ok(())
}

/// Log a task's creation in `status`. For the writers that insert a board
/// row themselves; [`create_task_by`] calls it.
pub fn record_task_created(
    conn: &Connection,
    task_id: &str,
    status: &str,
    who: &Who,
) -> Result<()> {
    who.validate()?;
    record_task_event(conn, task_id, EVENT_CREATED, None, status, who)
}

/// The log in the order it was recorded: one task's lines, or every task's.
/// A work event's `at` is when the act happened, which a late retry can put
/// before the line above it.
pub fn task_events(conn: &Connection, task_id: Option<&str>) -> Result<Vec<TaskEvent>> {
    let mut stmt = conn.prepare(
        "SELECT * FROM task_event
          WHERE ?1 IS NULL OR task_id = ?1
          ORDER BY id",
    )?;
    let rows = stmt.query_map(params![task_id], |r| {
        // Also read older logs during migration. Only an absent column
        // means "old log", never a conversion or database error.
        let optional = |name: &str| match r.get::<_, Option<String>>(name) {
            Err(rusqlite::Error::InvalidColumnName(_)) => Ok(None),
            other => other,
        };
        let kind: String = r.get("kind")?;
        let words: &[&str] = match kind.as_str() {
            EVENT_CREATED | EVENT_STATUS => TASK_STATUSES,
            EVENT_NOTES => &["changed"],
            EVENT_NOW => &["false", "true"],
            EVENT_SHAPE | "offer_made" => TASK_SHAPES,
            EVENT_LANE => TASK_LANES,
            EVENT_PROJECT => &["applied", "changed", "cleared"],
            EVENT_SOMEDAY => &["active", "parked"],
            k if WORK_KINDS.contains(&k) => &["recorded"],
            _ => &[],
        };
        let mut actor: Option<String> = r.get("actor")?;
        if matches!(kind.as_str(), EVENT_PROJECT | EVENT_SOMEDAY) {
            actor = Some(closed_actor(actor.as_deref()).to_owned());
        }
        Ok(TaskEvent {
            id: r.get("id")?,
            task_id: r.get("task_id")?,
            kind: if words.is_empty() {
                EVENT_UNKNOWN.to_owned()
            } else {
                kind
            },
            from: r
                .get::<_, Option<String>>("from_status")?
                .map(|s| read_task_word(s, words)),
            to: read_task_word(r.get("to_status")?, words),
            at: r.get("at")?,
            from_project_id: optional("from_project_id")?,
            to_project_id: optional("to_project_id")?,
            actor,
            surface: r.get("surface")?,
            event_id: optional("event_id")?,
            item_id: optional("item_id")?,
            ask_id: optional("ask_id")?,
            changed_fields: optional("changed_fields")?.map(|raw| {
                serde_json::from_str::<Vec<String>>(&raw)
                    .unwrap_or_else(|_| vec![EVENT_UNKNOWN.into()])
                    .into_iter()
                    .map(|f| read_task_word(f, BRIEF_FIELDS))
                    .collect()
            }),
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

#[derive(Debug, Serialize)]
pub struct GtdReview {
    /// Active projects with no episode activity in 14 days.
    pub stalled_projects: Vec<(String, String, Option<String>)>, // (id, name, last_activity)
    /// Waiting-on items with who and how long.
    pub waiting_on: Vec<(String, String, Option<String>)>, // (task, person, due)
    /// Tasks sitting in inbox (no next action decided).
    pub inbox_tasks: Vec<(String, String)>, // (id, name)
    /// Goals with no active project pursuing them.
    pub goals_without_project: Vec<(String, String)>,
}

pub fn weekly_review(conn: &Connection) -> Result<GtdReview> {
    // Stalled: active project whose most recent mention-episode is old/absent.
    let mut stmt = conn.prepare(
        "SELECT n.id, n.name,
                (SELECT MAX(e.occurred_at) FROM episode e
                 JOIN mention m ON m.episode_id = e.id WHERE m.node_id = n.id) AS last_act
         FROM nodes n
         LEFT JOIN project_detail pd ON pd.node_id = n.id
         WHERE n.node_type = 'project'
           AND COALESCE(pd.status, 'active') = 'active'
           AND COALESCE(
                 (SELECT MAX(e.occurred_at) FROM episode e
                  JOIN mention m ON m.episode_id = e.id WHERE m.node_id = n.id),
                 '') < datetime('now', '-14 days')",
    )?;
    let stalled_projects = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;

    // Waiting-on across every channel at once — the query no single app can
    // answer (§8.4).
    let mut stmt = conn.prepare(
        "SELECT tn.name, pn.name, td.due_at
         FROM fact_current f
         JOIN nodes tn ON tn.id = f.subject_id
         JOIN nodes pn ON pn.id = f.object_id
         LEFT JOIN task_detail td ON td.node_id = tn.id
         WHERE f.predicate = 'waiting_on'
           AND td.parked_at IS NULL AND COALESCE(td.status, 'waiting') NOT IN ('done','dropped')
         ORDER BY td.due_at ASC NULLS LAST",
    )?;
    let waiting_on = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;

    let mut stmt = conn.prepare(
        "SELECT n.id, n.name FROM nodes n
         JOIN task_detail td ON td.node_id = n.id
         WHERE td.status = 'inbox' AND td.parked_at IS NULL ORDER BY n.created_at ASC",
    )?;
    let inbox_tasks = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;

    let mut stmt = conn.prepare(
        "SELECT n.id, n.name FROM nodes n
         LEFT JOIN goal_detail gd ON gd.node_id = n.id
         WHERE n.node_type = 'goal' AND COALESCE(gd.status,'active') = 'active'
           AND NOT EXISTS (
             SELECT 1 FROM fact_current f
             JOIN nodes p ON p.id = f.object_id
             LEFT JOIN project_detail pd ON pd.node_id = p.id
             WHERE f.subject_id = n.id AND f.predicate = 'pursued_via'
               AND COALESCE(pd.status,'active') = 'active')",
    )?;
    let goals_without_project = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;

    Ok(GtdReview {
        stalled_projects,
        waiting_on,
        inbox_tasks,
        goals_without_project,
    })
}

/// Generate the boot-injection memory file (§8.3): ~20 facts / ~500 tokens,
/// always in context. Top-salience current facts + most-interacted people.
/// valid_from is always rendered — undated personal facts age badly.
/// Omit excerpts to leave room for people and projects. Keep the tier label.
pub fn generate_memory_md(conn: &Connection, max_tokens: usize) -> Result<String> {
    let mut out = String::from(
        "# Knowledge graph — boot context\n\
         <!-- generated by `mecha-graph memory-md`; do not hand-edit (regenerated nightly) -->\n\n",
    );
    let mut spent = out.len() / 4;

    // Keep the salience formula and tie breakers. Apply the same evidence
    // weights and shadow discount as search before taking the first 20.
    let mut stmt = conn.prepare(
        "SELECT *, weight * confidence * (1.0 + MIN(observation_count, 10) * 0.1) AS salience
         FROM fact_current
         ORDER BY salience DESC, CASE WHEN extractor IN ('manual','attendee') THEN 0 ELSE 1 END,
                  ingested_at DESC LIMIT 40",
    )?;
    let mut facts = stmt
        .query_map([], |r| {
            Ok(crate::search::FactHit::new(
                crate::fact::row_to_fact(r)?,
                r.get("salience")?,
                "salience",
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    crate::fact::attach_evidence(
        conn,
        facts.iter_mut().map(|h| &mut h.fact),
        crate::trust::Quotes::Omit,
    );
    if facts.iter().any(|hit| hit.fact.evidence_off) {
        return Err(Error::EvidenceUnavailable);
    }
    crate::search::rank_facts(&mut facts);
    if !facts.is_empty() {
        out.push_str("## Facts\n");
        for hit in facts.into_iter().take(20) {
            let f = hit.fact;
            let date = f
                .valid_from
                .as_deref()
                .map(|v| format!("as of {}: ", &v[..10.min(v.len())]))
                .unwrap_or_default();
            let line = format!(
                "- {}{date}{} [{}]\n",
                f.review_prefix(),
                f.statement,
                f.evidence.evidence_tier.label()
            );
            let t = line.len() / 4;
            if spent + t > max_tokens {
                break;
            }
            spent += t;
            out.push_str(&line);
        }
        out.push('\n');
    }

    // People: top interaction counts with per-channel recency.
    let mut stmt = conn.prepare(
        "SELECT n.name, pi.interaction_count, pi.last_seen_at, pi.last_channel
         FROM person_interaction pi JOIN nodes n ON n.id = pi.node_id
         ORDER BY pi.interaction_count DESC LIMIT 8",
    )?;
    let people: Vec<(String, i64, Option<String>, Option<String>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<std::result::Result<_, _>>()?;
    if !people.is_empty() && spent < max_tokens {
        out.push_str("## People (by interaction volume)\n");
        for (name, count, last_seen, channel) in people {
            let line = format!(
                "- {name}: {count} interactions, last {} via {}\n",
                last_seen
                    .as_deref()
                    .map(|s| &s[..10.min(s.len())])
                    .unwrap_or("-"),
                channel.as_deref().unwrap_or("-")
            );
            let t = line.len() / 4;
            if spent + t > max_tokens {
                break;
            }
            spent += t;
            out.push_str(&line);
        }
        out.push('\n');
    }

    // Active projects with recent activity.
    let mut stmt = conn.prepare(
        "SELECT n.name,
                (SELECT MAX(e.occurred_at) FROM episode e
                 JOIN mention m ON m.episode_id = e.id WHERE m.node_id = n.id) AS last_act
         FROM nodes n WHERE n.node_type = 'project'
         ORDER BY last_act DESC NULLS LAST LIMIT 6",
    )?;
    let projects: Vec<(String, Option<String>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    if !projects.is_empty() && spent < max_tokens {
        out.push_str("## Active projects\n");
        for (name, last) in projects {
            let line = format!(
                "- {name} (last activity {})\n",
                last.as_deref()
                    .map(|s| &s[..10.min(s.len())])
                    .unwrap_or("unknown")
            );
            if spent + line.len() / 4 > max_tokens {
                break;
            }
            spent += line.len() / 4;
            out.push_str(&line);
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_memory;
    use crate::fact::assert_fact;
    use crate::graph::{upsert_node, Node};

    #[test]
    fn test_memory_md_bounded_and_dated() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("w", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("aim2", "project", "Aim 2")).unwrap();
        assert_fact(
            &conn,
            "w",
            "works_on",
            Some("aim2"),
            None,
            "Nadia is lead on Aim 2",
            None,
            Some("2026-07-31"),
            0.9,
            "manual",
        )
        .unwrap();

        let md = generate_memory_md(&conn, 500).unwrap();
        assert!(md.contains("as of 2026-07-31: Nadia is lead on Aim 2"));
        assert!(md.len() / 4 <= 600, "must stay near the token budget");
    }

    #[test]
    fn test_weekly_review_queries() {
        let conn = open_memory().unwrap();
        // A goal with no project, a waiting task.
        upsert_node(&conn, &Node::new("g1", "goal", "Land R01")).unwrap();
        upsert_node(&conn, &Node::new("t1", "task", "Get pilot data")).unwrap();
        upsert_node(&conn, &Node::new("w", "person", "Nadia")).unwrap();
        conn.execute(
            "INSERT INTO task_detail (node_id, status, task_type) VALUES ('t1','waiting','waiting')",
            [],
        ).unwrap();
        assert_fact(
            &conn,
            "t1",
            "waiting_on",
            Some("w"),
            None,
            "Get pilot data waiting on Nadia",
            None,
            None,
            0.9,
            "manual",
        )
        .unwrap();

        let review = weekly_review(&conn).unwrap();
        assert_eq!(review.goals_without_project.len(), 1);
        assert_eq!(review.waiting_on.len(), 1);
        assert_eq!(review.waiting_on[0].1, "Nadia");
    }

    /// A consumer that records which project a task served cites
    /// `project:<node id>` and refuses whitespace in an id, so the name
    /// alone could never be cited; the id rides beside it, and is absent
    /// exactly when the name is.
    #[test]
    fn the_project_id_rides_beside_the_name_and_is_absent_with_it() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tide pool study")).unwrap();
        let under =
            create_task(&conn, "Ship the pilot", None, Some("Tide pool study"), None).unwrap();
        let under = get_task(&conn, &under).unwrap().unwrap();
        assert_eq!(under.project.as_deref(), Some("Tide pool study"));
        assert_eq!(under.project_id.as_deref(), Some("proj-tide"));

        let alone = create_task(&conn, "No project", None, None, None).unwrap();
        let alone = get_task(&conn, &alone).unwrap().unwrap();
        assert_eq!(alone.project, None);
        assert_eq!(alone.project_id, None);

        // The id the board hands out is accepted back on create — a
        // consumer citing `project_id` files under the same project.
        let by_id = create_task(&conn, "Write it up", None, Some("proj-tide"), None).unwrap();
        let by_id = get_task(&conn, &by_id).unwrap().unwrap();
        assert_eq!(by_id.project_id.as_deref(), Some("proj-tide"));
        assert_eq!(by_id.project.as_deref(), Some("Tide pool study"));
        assert!(
            create_task(&conn, "Nowhere", None, Some("proj-nope"), None).is_err(),
            "an unknown id is still an error, not an implicit node"
        );
        // A task is not a parent, by id or by name: the row's own id sits
        // beside its `project_id`, and filing under the wrong one must be
        // refused rather than rendered as a project.
        let e = create_task(&conn, "Under a task", None, Some(&by_id.node_id), None)
            .expect_err("a task id as a parent is refused");
        assert!(
            e.to_string().contains("is of type task, not a container"),
            "{e}"
        );
        assert!(
            e.to_string()
                .contains("task, person, agent, place, event, event_series, document, artifact"),
            "{e}"
        );
        // By name, the task is filtered out before the count, so the
        // refusal reads as no container of that name.
        let e = create_task(&conn, "Under a task", None, Some("Write it up"), None)
            .expect_err("a task name as a parent is refused");
        assert!(e.to_string().contains("no container node matches"), "{e}");
        // Nor is a person, an event, a document or an artifact — the same
        // mis-citation from another type.
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        let e = create_task(&conn, "Send the figures", None, Some("Wren"), None)
            .expect_err("a person as a parent is refused");
        assert!(e.to_string().contains("no container node matches"), "{e}");
        let e = create_task(&conn, "Send the figures", None, Some("p-wren"), None)
            .expect_err("a person's id as a parent is refused");
        assert!(
            e.to_string().contains("is of type person, not a container"),
            "{e}"
        );
        // The agent node every graph ships with is the obvious slip from
        // the consumer that writes `waiting_on: "mecha"` on the same tool
        // family — and not a container either. Seeded by migration, so no
        // upsert here.
        let e = create_task(&conn, "Draft the aims", None, Some("mecha"), None)
            .expect_err("the agent as a parent is refused");
        assert!(e.to_string().contains("no container node matches"), "{e}");
        let e = create_task(&conn, "Draft the aims", None, Some("agent-mecha"), None)
            .expect_err("the agent's id as a parent is refused");
        assert!(
            e.to_string().contains("is of type agent, not a container"),
            "{e}"
        );
        // A goal or an area is a container, and stays one.
        upsert_node(&conn, &Node::new("goal-tenure", "goal", "Tenure")).unwrap();
        let under_goal = create_task(&conn, "Publish", None, Some("goal-tenure"), None).unwrap();
        assert_eq!(
            get_task(&conn, &under_goal)
                .unwrap()
                .unwrap()
                .project_id
                .as_deref(),
            Some("goal-tenure")
        );
    }

    /// Ambiguity is surfaced, never resolved by sort order: two projects
    /// sharing a name are refused with both ids, and either id is accepted.
    #[test]
    fn an_ambiguous_project_name_is_refused_and_the_id_names_one() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-r01", "project", "R01 renewal")).unwrap();
        upsert_node(
            &conn,
            &Node::new("proj-r01s", "project", "R01 renewal supplement"),
        )
        .unwrap();
        let e = create_task(&conn, "Draft the aims", None, Some("renewal"), None)
            .expect_err("a name matching two projects is refused");
        let msg = e.to_string();
        assert!(msg.contains("matches 2 nodes"), "{msg}");
        assert!(
            msg.contains("proj-r01") && msg.contains("proj-r01s"),
            "{msg}"
        );
        let ok = create_task(&conn, "Draft the aims", None, Some("proj-r01s"), None).unwrap();
        assert_eq!(
            get_task(&conn, &ok).unwrap().unwrap().project_id.as_deref(),
            Some("proj-r01s")
        );
        // An exact name still resolves alone even though it is a prefix of
        // the other: tier one is the exact canonical match.
        let exact = create_task(&conn, "Budget", None, Some("R01 renewal"), None).unwrap();
        assert_eq!(
            get_task(&conn, &exact)
                .unwrap()
                .unwrap()
                .project_id
                .as_deref(),
            Some("proj-r01")
        );
    }

    /// A parent can be corrected: re-filed by name or id under the same
    /// rule as capture, or cleared with `""`.
    #[test]
    fn a_task_can_be_refiled_under_another_project_or_none() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-r01", "project", "R01 renewal")).unwrap();
        upsert_node(
            &conn,
            &Node::new("proj-r01s", "project", "R01 renewal supplement"),
        )
        .unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        let t = create_task(&conn, "Draft the aims", None, Some("R01 renewal"), None).unwrap();
        let pid = |t: &str| get_task(&conn, t).unwrap().unwrap().project_id;
        assert_eq!(
            set_task_project(&conn, &t, "proj-r01s").unwrap().as_deref(),
            Some("proj-r01s")
        );
        assert_eq!(pid(&t).as_deref(), Some("proj-r01s"));
        // The parent left is recorded, reviewed, so the history answers
        // "which id did a consumer cite before?" without a pending finding.
        let node = crate::graph::get_node(&conn, &t).unwrap().unwrap();
        assert_eq!(node.properties["detached_parents"][0]["id"], "proj-r01");
        assert_eq!(node.properties["detached_parents"][0]["reason"], "re-filed");
        assert_eq!(node.properties["detached_parents"][0]["reviewed"], true);
        assert!(detached_pending(&conn).unwrap().is_empty());
        assert_eq!(set_task_project(&conn, &t, "").unwrap(), None);
        assert_eq!(pid(&t), None);
        // The same refusals as capture: a person, an ambiguous name, an
        // unknown one — and the row is untouched by a refused call.
        assert_eq!(
            set_task_project(&conn, &t, "R01 renewal")
                .unwrap()
                .as_deref(),
            Some("proj-r01")
        );
        assert!(set_task_project(&conn, &t, "Wren").is_err());
        assert!(set_task_project(&conn, &t, "renewal").is_err());
        assert!(set_task_project(&conn, &t, "proj-nope").is_err());
        assert_eq!(pid(&t).as_deref(), Some("proj-r01"));
        assert!(
            set_task_project(&conn, "task-nope", "proj-r01").is_err(),
            "not a task"
        );
    }

    /// The two halves partition the closed type set, so a new type cannot
    /// become a parent by omission — it has to be placed.
    #[test]
    fn never_a_parent_and_container_types_partition_the_node_types() {
        let mut both: Vec<&str> = NEVER_A_PARENT
            .iter()
            .chain(CONTAINER_TYPES)
            .copied()
            .collect();
        both.sort();
        let mut all: Vec<&str> = crate::graph::NODE_TYPES.to_vec();
        all.sort();
        assert_eq!(
            both, all,
            "every node type is a parent or never one, and not both"
        );
        assert!(NEVER_A_PARENT.iter().all(|t| !CONTAINER_TYPES.contains(t)));
    }

    /// The writer is as strong as its guard: an id handed straight to
    /// `set_task_parent_id` is checked like a name would have been.
    #[test]
    fn the_parent_writer_refuses_what_the_resolver_would() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tidelab")).unwrap();
        let t = create_task(&conn, "Ship the pilot", None, None, None).unwrap();
        assert!(set_task_parent_id(&conn, &t, Some("p-wren")).is_err());
        assert!(set_task_parent_id(&conn, &t, Some("nope")).is_err());
        set_task_parent_id(&conn, &t, Some("proj-tide")).unwrap();
        assert_eq!(
            get_task(&conn, &t).unwrap().unwrap().project_id.as_deref(),
            Some("proj-tide")
        );
        set_task_parent_id(&conn, &t, None).unwrap();
        assert_eq!(get_task(&conn, &t).unwrap().unwrap().project_id, None);
    }

    /// The two mutators that change what a parent *is* honour the rule:
    /// a retype into a non-container is refused while tasks sit under the
    /// node, and a merge onto a non-container detaches with a record
    /// rather than re-pointing.
    #[test]
    fn retype_and_merge_cannot_recreate_a_forbidden_parent() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tidelab")).unwrap();
        let t = create_task(&conn, "Ship the pilot", None, Some("Tidelab"), None).unwrap();
        let e = crate::graph::retype_node(&conn, "proj-tide", "person")
            .expect_err("a parent with tasks under it cannot become a person");
        assert!(e.to_string().contains("1 task(s) filed under it"), "{e}");
        assert_eq!(
            crate::graph::get_node(&conn, "proj-tide")
                .unwrap()
                .unwrap()
                .node_type,
            "project",
            "refused, not applied"
        );
        // Into another container, or once the task is re-filed, it goes.
        crate::graph::retype_node(&conn, "proj-tide", "topic").unwrap();
        set_task_project(&conn, &t, "").unwrap();
        crate::graph::retype_node(&conn, "proj-tide", "person").unwrap();

        // Merge: a stray project duplicate that turns out to be the person.
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        upsert_node(&conn, &Node::new("proj-wren", "project", "Wren's project")).unwrap();
        let u = create_task(&conn, "Draft the aims", None, Some("proj-wren"), None).unwrap();
        crate::graph::merge_nodes(&conn, "p-wren", "proj-wren").unwrap();
        let row = get_task(&conn, &u).unwrap().unwrap();
        assert_eq!(
            row.project_id, None,
            "detached, never re-pointed onto a person"
        );
        // A merge's silent detach is on the survey's pending list, so the
        // set stays reviewable.
        let pending = detached_pending(&conn).unwrap();
        assert!(
            pending
                .iter()
                .any(|p| p.task_id == u && p.reason == "merge_nodes"),
            "{pending:?}"
        );
        let node = crate::graph::get_node(&conn, &u).unwrap().unwrap();
        assert_eq!(node.properties["detached_parents"][0]["id"], "proj-wren");
        assert_eq!(
            node.properties["detached_parents"][0]["reason"],
            "merge_nodes"
        );
        // Onto a container, tasks follow the merge as before.
        upsert_node(&conn, &Node::new("proj-a", "project", "Alpha")).unwrap();
        upsert_node(&conn, &Node::new("proj-b", "project", "Alpha (dup)")).unwrap();
        let v = create_task(&conn, "Budget", None, Some("proj-b"), None).unwrap();
        crate::graph::merge_nodes(&conn, "proj-a", "proj-b").unwrap();
        assert_eq!(
            get_task(&conn, &v).unwrap().unwrap().project_id.as_deref(),
            Some("proj-a")
        );
    }

    /// A second detachment keeps the first record, and a parent whose node
    /// is gone still loses its children.
    #[test]
    fn detachment_records_accumulate_and_a_missing_parent_still_detaches() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        upsert_node(&conn, &Node::new("proj-wren", "project", "Wren's project")).unwrap();
        let t = create_task(&conn, "Draft the aims", None, None, None).unwrap();
        conn.execute(
            "UPDATE task_detail SET parent_id = 'p-wren' WHERE node_id = ?1",
            params![t],
        )
        .unwrap();
        assert_eq!(repair_unfit_parents(&conn, true).unwrap().detached, 1);
        set_task_project(&conn, &t, "proj-wren").unwrap();
        crate::graph::merge_nodes(&conn, "p-wren", "proj-wren").unwrap();
        let node = crate::graph::get_node(&conn, &t).unwrap().unwrap();
        let records = node.properties["detached_parents"].as_array().unwrap();
        assert_eq!(
            records.len(),
            2,
            "both detachments are remembered: {records:?}"
        );
        assert_eq!(records[0]["reason"], "repair_unfit_parents");
        assert_eq!(records[1]["reason"], "merge_nodes");
        assert_eq!(records[1]["id"], "proj-wren");

        // A parent row that is gone: the column is still nulled, the record
        // is what cannot be written.
        upsert_node(&conn, &Node::new("proj-ghost", "project", "Ghost")).unwrap();
        set_task_project(&conn, &t, "proj-ghost").unwrap();
        conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
        conn.execute("DELETE FROM nodes WHERE id = 'proj-ghost'", [])
            .unwrap();
        assert_eq!(detach_tasks_under(&conn, "proj-ghost", "test").unwrap(), 1);
        assert_eq!(get_task(&conn, &t).unwrap().unwrap().project_id, None);
        let node = crate::graph::get_node(&conn, &t).unwrap().unwrap();
        let records = node.properties["detached_parents"].as_array().unwrap();
        assert_eq!(records.len(), 3, "the orphan detachment is recorded too");
        assert_eq!(records[2]["id"], "proj-ghost");
        assert_eq!(records[2]["type"], MISSING_PARENT);
        assert_eq!(records[2]["name"], "(missing)");
        // A task row whose own node is gone (foreign keys off) is a finding
        // for the count and the survey alike, so the stats alert can be
        // cleared by the tool it names.
        conn.execute(
            "INSERT INTO task_detail (node_id, status, task_type, parent_id) VALUES ('task-ghost', 'inbox', 'action', 'p-wren')",
            [],
        )
        .unwrap();
        assert_eq!(unfit_parent_count(&conn).unwrap(), 1);
        let survey = repair_unfit_parents(&conn, false).unwrap();
        assert_eq!(survey.found.len(), 1);
        assert_eq!(survey.found[0].task_name, "(missing)");
        assert_eq!(repair_unfit_parents(&conn, true).unwrap().detached, 1);
        assert_eq!(unfit_parent_count(&conn).unwrap(), 0);
        conn.execute("DELETE FROM task_detail WHERE node_id = 'task-ghost'", [])
            .unwrap();
        // And the survey sees an orphan parent too, and detaches it on apply.
        upsert_node(&conn, &Node::new("proj-gone2", "project", "Gone")).unwrap();
        set_task_project(&conn, &t, "proj-gone2").unwrap();
        conn.execute("DELETE FROM nodes WHERE id = 'proj-gone2'", [])
            .unwrap();
        assert_eq!(
            get_task(&conn, &t).unwrap().unwrap().project_id,
            None,
            "the board hands out neither the name nor the id of a parent that is gone"
        );
        let survey = repair_unfit_parents(&conn, false).unwrap();
        assert_eq!(survey.found.len(), 1, "{:?}", survey.found);
        assert_eq!(survey.found[0].parent_id, "proj-gone2");
        assert_eq!(survey.found[0].parent_type, MISSING_PARENT);
        assert_eq!(survey.found[0].parent_name, "(missing)");
        assert!(!survey.found[0].plausible);
        assert_eq!(repair_unfit_parents(&conn, true).unwrap().detached, 1);
        assert_eq!(get_task(&conn, &t).unwrap().unwrap().project_id, None);
    }

    /// A task on the board cannot be retyped into anything: only the type
    /// would move and the row would stay, a task that is now a legal parent
    /// the survey cannot see.
    #[test]
    fn a_task_on_the_board_cannot_be_retyped_into_a_container() {
        let conn = open_memory().unwrap();
        let t = create_task(&conn, "Ship the pilot", None, None, None).unwrap();
        let e = crate::graph::retype_node(&conn, &t, "project")
            .expect_err("a task row cannot become a project");
        assert!(e.to_string().contains("is a task on the board"), "{e}");
        assert!(crate::graph::retype_node(&conn, &t, "topic").is_err());
        assert_eq!(
            crate::graph::get_node(&conn, &t)
                .unwrap()
                .unwrap()
                .node_type,
            "task"
        );
        // And so it can never be cited as a parent.
        assert!(create_task(&conn, "Child", None, Some(&t), None).is_err());

        // The row, not the type, is what makes it a task: a project node
        // that somehow holds a task row is refused the same way.
        upsert_node(&conn, &Node::new("proj-odd", "project", "Odd")).unwrap();
        conn.execute(
            "INSERT INTO task_detail (node_id, status, task_type) VALUES ('proj-odd', 'inbox', 'action')",
            [],
        )
        .unwrap();
        assert!(crate::graph::retype_node(&conn, "proj-odd", "person").is_err());
    }

    /// An argument that is a node id resolves to that node even when
    /// another node's name is that id — the round-trip is exact.
    #[test]
    fn an_id_resolves_to_its_node_before_any_name_that_collides_with_it() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tide pool study")).unwrap();
        upsert_node(
            &conn,
            &Node::new("proj-placeholder", "project", "proj-tide"),
        )
        .unwrap();
        let t = create_task(&conn, "Ship the pilot", None, Some("proj-tide"), None).unwrap();
        assert_eq!(
            get_task(&conn, &t).unwrap().unwrap().project_id.as_deref(),
            Some("proj-tide"),
            "the id, not the placeholder whose name is the id"
        );
        let u = create_task(&conn, "Write it up", None, Some("Tide pool study"), None).unwrap();
        assert_eq!(
            get_task(&conn, &u).unwrap().unwrap().project_id.as_deref(),
            Some("proj-tide")
        );
    }

    /// A node that is a task by row and a container by type — a store from
    /// before the guards — is never a parent, by any writer or the survey.
    #[test]
    fn a_task_by_row_is_not_a_parent_whatever_its_type_says() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-odd", "project", "Odd")).unwrap();
        conn.execute(
            "INSERT INTO task_detail (node_id, status, task_type) VALUES ('proj-odd', 'inbox', 'action')",
            [],
        )
        .unwrap();
        assert!(create_task(&conn, "Child", None, Some("proj-odd"), None).is_err());
        assert!(create_task(&conn, "Child", None, Some("Odd"), None).is_err());
        let t = create_task(&conn, "Child", None, None, None).unwrap();
        assert!(set_task_parent_id(&conn, &t, Some("proj-odd")).is_err());
        // A store that already has the filing: the survey sees it, and a
        // merge onto the odd node detaches rather than re-points.
        conn.execute(
            "UPDATE task_detail SET parent_id = 'proj-odd' WHERE node_id = ?1",
            params![t],
        )
        .unwrap();
        let survey = repair_unfit_parents(&conn, false).unwrap();
        assert_eq!(survey.found.len(), 1, "{:?}", survey.found);
        assert_eq!(
            unfit_parent_count(&conn).unwrap(),
            1,
            "the count is the survey's predicate"
        );
        assert_eq!(survey.found[0].parent_id, "proj-odd");
        assert_eq!(
            survey.found[0].parent_type, "task",
            "reported as the task it is"
        );
        // And the one repair for the node itself: detach what sits under it
        // (a task is never a parent, so the retype refuses while one does),
        // then retype it back to task.
        assert!(crate::graph::retype_node(&conn, "proj-odd", "task").is_err());
        assert_eq!(repair_unfit_parents(&conn, true).unwrap().detached, 1);
        crate::graph::retype_node(&conn, "proj-odd", "task").unwrap();
        assert!(crate::graph::retype_node(&conn, "proj-odd", "project").is_err());
        upsert_node(&conn, &Node::new("proj-b", "project", "Beta")).unwrap();
        let u = create_task(&conn, "Under beta", None, Some("proj-b"), None).unwrap();
        crate::graph::merge_nodes(&conn, "proj-odd", "proj-b").unwrap();
        assert_eq!(
            get_task(&conn, &u).unwrap().unwrap().project_id,
            None,
            "detached, not re-pointed"
        );
    }

    /// A name shared with a node that could never be a parent is not
    /// ambiguous: the org wins over the place, the project over the task.
    #[test]
    fn a_name_shared_with_a_non_parent_still_names_the_one_container() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("org-inst", "org", "The Institute")).unwrap();
        upsert_node(&conn, &Node::new("pl-inst", "place", "The Institute")).unwrap();
        let t = create_task(&conn, "Book the room", None, Some("The Institute"), None).unwrap();
        assert_eq!(
            get_task(&conn, &t).unwrap().unwrap().project_id.as_deref(),
            Some("org-inst")
        );
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tidelab")).unwrap();
        let same_name = create_task(&conn, "Tidelab", None, None, None).unwrap();
        let u = create_task(&conn, "Ship the pilot", None, Some("Tidelab"), None).unwrap();
        assert_eq!(
            get_task(&conn, &u).unwrap().unwrap().project_id.as_deref(),
            Some("proj-tide")
        );
        assert!(get_task(&conn, &same_name).unwrap().is_some());
        // Only the place: no container of that name.
        let e = create_task(&conn, "x", None, Some("The Institute annex"), None).unwrap_err();
        assert!(e.to_string().contains("no container node matches"), "{e}");
    }

    /// The exit from the row rule: a finished task with nothing under it
    /// converts to a container, and the task row goes with the type.
    #[test]
    fn a_finished_task_with_nothing_under_it_converts_to_a_container() {
        let conn = open_memory().unwrap();
        let t = create_task(&conn, "Tide pool study", None, None, None).unwrap();
        let e = crate::graph::retype_node(&conn, &t, "project").unwrap_err();
        assert!(
            e.to_string().contains("only once it is done or dropped"),
            "{e}"
        );
        set_task_status(&conn, &t, "done").unwrap();
        // Still refused while something sits under it.
        upsert_node(&conn, &Node::new("proj-x", "project", "X")).unwrap();
        let child = create_task(&conn, "Child", None, None, None).unwrap();
        conn.execute(
            "UPDATE task_detail SET parent_id = ?2 WHERE node_id = ?1",
            params![child, t],
        )
        .unwrap();
        assert!(crate::graph::retype_node(&conn, &t, "project").is_err());
        set_task_project(&conn, &child, "proj-x").unwrap();
        // Filed somewhere itself: the conversion records that too.
        set_task_project(&conn, &t, "proj-x").unwrap();
        // Now it converts: the row is gone, the id stays, and it is a parent.
        let (was, now, wrote) = crate::graph::retype_node(&conn, &t, "project").unwrap();
        let node = crate::graph::get_node(&conn, &t).unwrap().unwrap();
        let c = &node.properties["converted_task"];
        assert_eq!(
            wrote.as_ref(),
            Some(c),
            "the call returns the record it wrote"
        );
        assert_eq!(c["row"]["status"], "done");
        assert_eq!(c["row"]["parent_id"], "proj-x");
        assert_eq!(c["converted_to"], "project");
        assert!(c["converted_at"].is_string());
        // The whole row, by column: a tag or an estimate is kept too.
        assert!(c["row"].get("context_tag").is_some());
        assert!(c["row"].get("task_type").is_some());
        assert!(c["row"]["completed_at"].is_string());
        assert_eq!(node.properties["detached_parents"][0]["id"], "proj-x");
        assert_eq!(
            node.properties["detached_parents"][0]["reason"],
            "retype_node"
        );
        assert_eq!((was.as_str(), now.as_str()), ("task", "project"));
        assert!(!is_task(&conn, &t).unwrap());
        assert!(get_task(&conn, &t).unwrap().is_none(), "off the board");
        // A later retype onto the type it was converted to is not a
        // conversion: the node's record stays, the call returns none, so
        // the CLI cannot re-print a board row removed (found on review).
        let (_, _, again) = crate::graph::retype_node(&conn, &t, "topic").unwrap();
        assert!(again.is_none());
        let (_, _, again) = crate::graph::retype_node(&conn, &t, "project").unwrap();
        assert!(again.is_none(), "the record on the node is not this call's");
        assert_eq!(
            crate::graph::get_node(&conn, &t)
                .unwrap()
                .unwrap()
                .properties["converted_task"],
            *c,
            "the record is written once"
        );
        // And there is no retype back: a task is made by capture.
        let e = crate::graph::retype_node(&conn, &t, "task").unwrap_err();
        assert!(e.to_string().contains("by capture, not by retype"), "{e}");
        let under = create_task(&conn, "Ship the pilot", None, Some(&t), None).unwrap();
        assert_eq!(
            get_task(&conn, &under)
                .unwrap()
                .unwrap()
                .project_id
                .as_deref(),
            Some(t.as_str())
        );
    }

    /// The count is over the matching set, not a window: task titles that
    /// share the substring do not hide a container or crowd out a second
    /// one, and two containers sharing it are refused.
    #[test]
    fn a_fuzzy_parent_name_is_counted_over_every_container_that_matches() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-a", "project", "Renewal budget")).unwrap();
        for i in 0..6 {
            create_task(
                &conn,
                &format!("Draft the renewal aims {i}"),
                None,
                None,
                None,
            )
            .unwrap();
        }
        // Six tasks and one container match "renewal"; the container wins.
        let t = create_task(&conn, "x", None, Some("renewal"), None).unwrap();
        assert_eq!(
            get_task(&conn, &t).unwrap().unwrap().project_id.as_deref(),
            Some("proj-a")
        );
        // A second container matching it is a refusal that names both.
        upsert_node(&conn, &Node::new("proj-b", "project", "Renewal plan")).unwrap();
        let e = create_task(&conn, "y", None, Some("renewal"), None).unwrap_err();
        let msg = e.to_string();
        assert!(
            msg.contains("matches 2 nodes") && msg.contains("proj-a") && msg.contains("proj-b"),
            "{msg}"
        );
        // An exact name still wins outright over the substring tier.
        let u = create_task(&conn, "z", None, Some("Renewal plan"), None).unwrap();
        assert_eq!(
            get_task(&conn, &u).unwrap().unwrap().project_id.as_deref(),
            Some("proj-b")
        );
        // A wildcard in the argument is a character, not a pattern: "re_"
        // reaches nothing, where a live `_` would have matched "renewal".
        assert!(create_task(&conn, "w", None, Some("re_"), None).is_err());
        assert!(create_task(&conn, "w", None, Some("%"), None).is_err());
        // An identifier names a container too — how a project keyed by a
        // path or a URL is reached.
        crate::graph::upsert_identifier(
            &conn,
            "url",
            "https://example.test/renewal-plan",
            "proj-b",
            "manual",
        )
        .unwrap();
        let v = create_task(
            &conn,
            "v",
            None,
            Some("https://example.test/renewal-plan"),
            None,
        )
        .unwrap();
        assert_eq!(
            get_task(&conn, &v).unwrap().unwrap().project_id.as_deref(),
            Some("proj-b")
        );
    }

    /// A task cannot be merged into a container: the row would move and
    /// the container would be a task on the board and a legal parent the
    /// survey cannot see.
    #[test]
    fn a_task_cannot_be_merged_into_a_container() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tidelab")).unwrap();
        let t = create_task(&conn, "Tidelab", None, None, None).unwrap();
        let e = crate::graph::merge_nodes(&conn, "proj-tide", &t)
            .expect_err("a task row cannot land on a project");
        assert!(e.to_string().contains("is a task on the board"), "{e}");
        assert!(
            get_task(&conn, &t).unwrap().is_some(),
            "refused, not applied"
        );
        assert!(!is_task(&conn, "proj-tide").unwrap());
        // Two tasks merge as before.
        let u = create_task(&conn, "Tidelab (dup)", None, None, None).unwrap();
        crate::graph::merge_nodes(&conn, &t, &u).unwrap();
        assert!(get_task(&conn, &u).unwrap().is_none());
    }

    /// The history is capped: an agent re-filing a task on every turn does
    /// not grow its node without bound, and the newest record survives.
    #[test]
    fn the_detachment_history_keeps_the_newest_records_up_to_the_cap() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-a", "project", "A")).unwrap();
        upsert_node(&conn, &Node::new("proj-b", "project", "B")).unwrap();
        let t = create_task(&conn, "Ping-pong", None, Some("proj-a"), None).unwrap();
        for i in 0..(DETACHMENT_HISTORY + 5) {
            let to = if i % 2 == 0 { "proj-b" } else { "proj-a" };
            set_task_project(&conn, &t, to).unwrap();
        }
        let node = crate::graph::get_node(&conn, &t).unwrap().unwrap();
        let history = node.properties["detached_parents"].as_array().unwrap();
        assert_eq!(history.len(), DETACHMENT_HISTORY);
        // The last move was from proj-a (odd index 24 → to proj-b? i=24 is even → to proj-b, from proj-a)
        assert_eq!(history.last().unwrap()["id"], "proj-a");
    }

    /// A survey tells a plausible old filing from a slip.
    #[test]
    fn the_survey_marks_a_place_or_series_parent_plausible_and_a_person_not() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("pl-hall", "place", "Fixture Hall")).unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        let a = create_task(&conn, "Fix the projector", None, None, None).unwrap();
        let b = create_task(&conn, "Send the figures", None, None, None).unwrap();
        for (t, p) in [(&a, "pl-hall"), (&b, "p-wren")] {
            conn.execute(
                "UPDATE task_detail SET parent_id = ?2 WHERE node_id = ?1",
                params![t, p],
            )
            .unwrap();
        }
        let survey = repair_unfit_parents(&conn, false).unwrap();
        let by_id = |id: &str| {
            survey
                .found
                .iter()
                .find(|u| u.task_id == id)
                .unwrap()
                .plausible
        };
        assert!(
            by_id(&a),
            "a building was a legal filing under the old rule"
        );
        assert!(!by_id(&b), "a person never was");
        // The survey says what the apply it previews would do, under the
        // flag it was given.
        let row = |id: &str| {
            survey
                .found
                .iter()
                .find(|u| u.task_id == id)
                .unwrap()
                .would_detach
        };
        assert!(!row(&a) && row(&b));
        assert!(!survey.include_plausible);
        let wider = repair_unfit_parents_with(&conn, false, true).unwrap();
        assert!(
            !wider.applied && wider.include_plausible,
            "both flags echoed"
        );
        assert!(wider.include_plausible);
        assert!(wider.found.iter().all(|u| u.would_detach));
        // The health count is the slips: the plausible filing is not an
        // alert the command it names could never clear.
        assert_eq!(unfit_parent_count(&conn).unwrap(), 1);
        // A parent that is a task by row under a plausible declared type is
        // a slip to the survey, and so to the count — the writer the guard
        // does not bind (`upsert_node`'s type rewrite) makes exactly this row.
        upsert_node(&conn, &Node::new("ev-odd", "event", "Thursday review")).unwrap();
        conn.execute(
            "INSERT INTO task_detail (node_id, status, task_type) VALUES ('ev-odd', 'inbox', 'action')",
            [],
        )
        .unwrap();
        let c = create_task(&conn, "Under the odd event", None, None, None).unwrap();
        conn.execute(
            "UPDATE task_detail SET parent_id = 'ev-odd' WHERE node_id = ?1",
            params![c],
        )
        .unwrap();
        assert_eq!(
            unfit_parent_count(&conn).unwrap(),
            2,
            "the count reads the row, not the type"
        );
        let survey = repair_unfit_parents(&conn, false).unwrap();
        let odd = survey.found.iter().find(|u| u.task_id == c).unwrap();
        assert_eq!(odd.parent_type, "task");
        assert!(!odd.plausible);
        conn.execute(
            "UPDATE task_detail SET parent_id = NULL WHERE node_id = ?1",
            params![c],
        )
        .unwrap();
        conn.execute("DELETE FROM task_detail WHERE node_id = 'ev-odd'", [])
            .unwrap();
        // "This one was meant": re-filing under the same parent marks it,
        // and the plausible row leaves the survey; a slip does not, whoever
        // vouches; a move drops the mark.
        set_task_project(&conn, &a, "pl-hall").unwrap();
        // The slip's owner may try to vouch too: the call succeeds, but no
        // mark is written for a person — failing closed at the writer, not
        // open with a net downstream.
        set_task_project(&conn, &b, "p-wren").unwrap();
        let after = repair_unfit_parents(&conn, false).unwrap();
        assert!(
            after.found.iter().all(|u| u.task_id != a),
            "vouched for: off the survey"
        );
        assert!(after.found.iter().any(|u| u.task_id == b), "a slip stays");
        assert!(vouch_stands(&conn, &a).unwrap(), "the vouch stands");
        assert!(!vouch_stands(&conn, &b).unwrap(), "no vouch for a slip");
        // A vouched filing whose parent row is gone is a finding to the
        // survey as it is to the count — never a NULL that drops it.
        upsert_node(&conn, &Node::new("pl-gone", "place", "Gone Hall")).unwrap();
        let g = create_task(&conn, "Under a hall that goes", None, None, None).unwrap();
        conn.execute(
            "UPDATE task_detail SET parent_id = 'pl-gone' WHERE node_id = ?1",
            params![g],
        )
        .unwrap();
        set_task_project(&conn, &g, "pl-gone").unwrap();
        conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
        conn.execute("DELETE FROM nodes WHERE id = 'pl-gone'", [])
            .unwrap();
        let survey = repair_unfit_parents(&conn, false).unwrap();
        assert!(
            survey.found.iter().any(|u| u.task_id == g),
            "{:?}",
            survey.found
        );
        // The mark outlived the parent's row; the vouch does not — the
        // survey lists the row, so "vouched" must not stand, and a second
        // vouch attempt takes the stale mark with it rather than reading
        // it back as standing (found on review).
        assert!(
            !vouch_stands(&conn, &g).unwrap(),
            "a lapsed vouch does not stand"
        );
        set_task_project(&conn, &g, "pl-gone").unwrap();
        assert!(!vouch_stands(&conn, &g).unwrap());
        let gn = crate::graph::get_node(&conn, &g).unwrap().unwrap();
        assert!(
            gn.properties.get("parent_reviewed").is_none(),
            "the declined vouch removed the stale mark"
        );
        assert!(
            repair_unfit_parents(&conn, false)
                .unwrap()
                .found
                .iter()
                .any(|u| u.task_id == g),
            "still a finding"
        );
        assert_eq!(
            unfit_parent_count(&conn).unwrap(),
            survey.found.iter().filter(|u| !u.plausible).count() as i64,
            "the count and the survey agree on the orphan"
        );
        assert_eq!(detach_tasks_under(&conn, "pl-gone", "test").unwrap(), 1);
        conn.execute("PRAGMA foreign_keys = ON", []).unwrap();
        // The vouch names its parent: one given under a project that a type
        // rewrite later turns into an event does not carry.
        upsert_node(&conn, &Node::new("proj-z2", "project", "Z2")).unwrap();
        let v = create_task(
            &conn,
            "Vouched under a project",
            None,
            Some("proj-z2"),
            None,
        )
        .unwrap();
        set_task_project(&conn, &v, "proj-z2").unwrap();
        conn.execute(
            "UPDATE nodes SET node_type = 'event' WHERE id = 'proj-z2'",
            [],
        )
        .unwrap();
        assert!(
            repair_unfit_parents(&conn, false)
                .unwrap()
                .found
                .iter()
                .any(|u| u.task_id == v),
            "the vouch was for proj-z2 the project; the event is a finding"
        );
        upsert_node(&conn, &Node::new("proj-z", "project", "Z")).unwrap();
        set_task_project(&conn, &a, "proj-z").unwrap();
        let node = crate::graph::get_node(&conn, &a).unwrap().unwrap();
        assert!(
            node.properties.get("parent_reviewed").is_none(),
            "a move drops the mark"
        );
        conn.execute(
            "UPDATE task_detail SET parent_id = 'pl-hall' WHERE node_id = ?1",
            params![a],
        )
        .unwrap();
        // --apply acts on the distinction: the slip goes, the plausible
        // filing stays until asked for.
        let applied = repair_unfit_parents(&conn, true).unwrap();
        assert_eq!(applied.detached, 1, "{:?}", applied.found);
        let pid = |t: &str| get_task(&conn, t).unwrap().unwrap().project_id;
        assert_eq!(pid(&a).as_deref(), Some("pl-hall"), "kept");
        assert_eq!(pid(&b), None, "detached");
        // Two plausible rows now: `a` under the building and the task
        // vouched under a project that a type rewrite made an event.
        assert_eq!(
            repair_unfit_parents_with(&conn, true, true)
                .unwrap()
                .detached,
            2
        );
        assert_eq!(pid(&a), None, "detached when asked");
    }

    /// The guard on new writes, applied to the rows already there: a task
    /// filed under a person before the guard is found, and detached only
    /// on `apply`.
    #[test]
    fn unfit_parents_are_surveyed_and_detached_only_on_apply() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tidelab")).unwrap();
        let fine = create_task(&conn, "Ship the pilot", None, Some("Tidelab"), None).unwrap();
        let legacy = create_task(&conn, "Send the figures", None, None, None).unwrap();
        // Written before the guard existed: straight into the column.
        conn.execute(
            "UPDATE task_detail SET parent_id = 'p-wren' WHERE node_id = ?1",
            params![legacy],
        )
        .unwrap();
        let pid = |t: &str| get_task(&conn, t).unwrap().unwrap().project_id;
        assert_eq!(
            pid(&legacy).as_deref(),
            Some("p-wren"),
            "the board hands the unfit parent out like any other"
        );

        let survey = repair_unfit_parents(&conn, false).unwrap();
        assert_eq!(
            survey.found,
            vec![UnfitParent {
                task_id: legacy.clone(),
                task_name: "Send the figures".into(),
                parent_id: "p-wren".into(),
                parent_name: "Wren".into(),
                parent_type: "person".into(),
                plausible: false,
                detached: false,
                would_detach: true,
            }]
        );
        assert_eq!(survey.detached, 0, "a survey detaches nothing");
        assert_eq!(pid(&legacy).as_deref(), Some("p-wren"));

        let applied = repair_unfit_parents(&conn, true).unwrap();
        assert_eq!(applied.found.len(), 1);
        assert_eq!(applied.detached, 1);
        assert!(
            applied.found[0].detached,
            "the row says it was the one detached"
        );
        // And it is now on the pending list, until re-filed.
        assert_eq!(applied.pending.len(), 1);
        assert_eq!(applied.pending[0].task_id, legacy);
        assert_eq!(applied.pending[0].parent_id, "p-wren");
        assert_eq!(applied.pending[0].reason, "repair_unfit_parents");
        assert_eq!(pid(&legacy), None);
        // The store remembers where it was, on the task itself.
        let node = crate::graph::get_node(&conn, &legacy).unwrap().unwrap();
        assert_eq!(node.properties["detached_parents"][0]["id"], "p-wren");
        assert_eq!(node.properties["detached_parents"][0]["type"], "person");
        assert_eq!(
            node.properties["detached_parents"][0]["reason"],
            "repair_unfit_parents"
        );
        assert_eq!(
            pid(&fine).as_deref(),
            Some("proj-tide"),
            "a task under a real container is untouched"
        );
        assert!(repair_unfit_parents(&conn, true).unwrap().found.is_empty());
        // The count the health pane reads agrees with the survey.
        assert_eq!(unfit_parent_count(&conn).unwrap(), 0);
        // A finished task is not waiting to be re-filed: closed, it leaves
        // the pending list; reopened, it is back.
        set_task_status(&conn, &legacy, "done").unwrap();
        assert!(
            detached_pending(&conn).unwrap().is_empty(),
            "finished: not pending"
        );
        set_task_status(&conn, &legacy, "next").unwrap();
        // "No project is right": clearing an already-clear parent marks the
        // record reviewed, and it leaves the pending list while staying.
        assert_eq!(detached_pending(&conn).unwrap().len(), 1);
        set_task_project(&conn, &legacy, "").unwrap();
        assert!(
            detached_pending(&conn).unwrap().is_empty(),
            "reviewed: off the list"
        );
        let node = crate::graph::get_node(&conn, &legacy).unwrap().unwrap();
        assert_eq!(node.properties["detached_parents"][0]["reviewed"], true);
        assert_eq!(
            node.properties["detached_parents"][0]["id"], "p-wren",
            "the record stays"
        );
        // Re-filed, it is off the list for the other reason.
        set_task_project(&conn, &legacy, "Tidelab").unwrap();
        assert!(
            repair_unfit_parents(&conn, false)
                .unwrap()
                .pending
                .is_empty(),
            "re-filed: off the list"
        );
    }

    #[test]
    fn test_list_tasks_ordering_and_joins() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p1", "project", "R01 renewal")).unwrap();
        upsert_node(&conn, &Node::new("w", "person", "Nadia")).unwrap();
        for (id, name, status, due) in [
            ("t-in", "Triage inbox thing", "inbox", None),
            ("t-next2", "Next, no due date", "next", None),
            ("t-next1", "Next, due soon", "next", Some("2026-08-05")),
            ("t-wait", "Get pilot data", "waiting", None),
            ("t-done", "Shipped already", "done", None),
        ] {
            upsert_node(&conn, &Node::new(id, "task", name)).unwrap();
            conn.execute(
                "INSERT INTO task_detail (node_id, status, due_at, parent_id)
                 VALUES (?1, ?2, ?3, 'p1')",
                params![id, status, due],
            )
            .unwrap();
        }
        assert_fact(
            &conn,
            "t-wait",
            "waiting_on",
            Some("w"),
            None,
            "Get pilot data waiting on Nadia",
            None,
            None,
            0.9,
            "manual",
        )
        .unwrap();

        // Open only: done excluded; next-with-due before next-without, then inbox.
        let open = list_tasks(&conn, false).unwrap();
        let ids: Vec<&str> = open.iter().map(|t| t.node_id.as_str()).collect();
        assert_eq!(ids, vec!["t-next1", "t-next2", "t-in", "t-wait"]);
        assert_eq!(open[0].project.as_deref(), Some("R01 renewal"));
        // The pointer rides beside the name: a consumer citing the project
        // needs the id the board minted, never the prose.
        assert_eq!(open[0].project_id.as_deref(), Some("p1"));
        assert_eq!(open[3].waiting_on.as_deref(), Some("Nadia"));

        let all = list_tasks(&conn, true).unwrap();
        assert_eq!(all.len(), 5);
        assert_eq!(all.last().unwrap().node_id, "t-done");
    }

    #[test]
    fn test_set_task_status_lifecycle() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("t1", "task", "Write methods section")).unwrap();
        conn.execute("INSERT INTO task_detail (node_id) VALUES ('t1')", [])
            .unwrap();

        set_task_status(&conn, "t1", "done").unwrap();
        let done_at: Option<String> = conn
            .query_row(
                "SELECT completed_at FROM task_detail WHERE node_id = 't1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(done_at.is_some(), "done stamps completed_at");

        // Reopening clears the stamp.
        set_task_status(&conn, "t1", "next").unwrap();
        let reopened: Option<String> = conn
            .query_row(
                "SELECT completed_at FROM task_detail WHERE node_id = 't1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(reopened.is_none());

        assert!(set_task_status(&conn, "t1", "someday").is_err());
        assert!(set_task_status(&conn, "nope", "done").is_err());
    }

    /// What a task was captured from, and the four ways a pointer is refused.
    ///
    /// The refusals are the test: a stored pointer nothing can follow renders
    /// a "read the original" affordance over nothing, which is worse than the
    /// absence this feature exists to fix.
    #[test]
    fn a_task_remembers_what_it_was_captured_from() {
        let conn = open_memory().unwrap();
        let id = create_task(&conn, "Decide on the award nominations", None, None, None).unwrap();

        // A task nobody captured from anywhere names nothing — the honest
        // answer for one typed into the board, and no button on the card.
        assert!(
            list_tasks(&conn, false).unwrap()[0].captured_from.is_none(),
            "a hand-captured task has no provenance to show"
        );

        let mail = serde_json::json!({
            "kind": "mail",
            "account": "ostrander",
            "id": "thread-19a2f",
            "label": "SAS 2027 award nominations",
            "at": "2026-08-11T14:02:00Z",
        });
        set_task_captured_from(&conn, &id, Some(&mail)).unwrap();
        let got = list_tasks(&conn, false).unwrap()[0]
            .captured_from
            .clone()
            .expect("the pointer survives the round trip");
        assert_eq!(got["kind"], "mail");
        assert_eq!(got["account"], "ostrander");
        assert_eq!(got["id"], "thread-19a2f");
        assert_eq!(got["label"], "SAS 2027 award nominations");

        // A copy is refused, which is what keeps this a pointer. The graph is
        // not where other people's words live.
        let with_body = serde_json::json!({
            "kind": "mail", "account": "ostrander", "id": "t", "body": "Dear Ada, …",
        });
        assert!(set_task_captured_from(&conn, &id, Some(&with_body)).is_err());

        // A kind no surface can open, and a kind with nothing to open.
        assert!(set_task_captured_from(
            &conn,
            &id,
            Some(&serde_json::json!({"kind": "fax", "id": "1"}))
        )
        .is_err());
        assert!(
            set_task_captured_from(&conn, &id, Some(&serde_json::json!({"kind": "mail"}))).is_err()
        );
        // Thread ids are account-scoped; without one this names a thread in
        // whichever mailbox the reader asks first.
        assert!(set_task_captured_from(
            &conn,
            &id,
            Some(&serde_json::json!({"kind": "mail", "id": "t"}))
        )
        .is_err());

        // A refused pointer leaves the good one standing rather than half-
        // writing over it.
        assert_eq!(
            list_tasks(&conn, false).unwrap()[0]
                .captured_from
                .as_ref()
                .unwrap()["id"],
            "thread-19a2f"
        );

        // A subject line is somebody else's prose: capped at the door, like an
        // image, because the caller still has a real task to capture.
        let long = "x".repeat(500);
        set_task_captured_from(
            &conn,
            &id,
            Some(&serde_json::json!({"kind": "frontdoor", "id": "41", "label": long})),
        )
        .unwrap();
        let label = list_tasks(&conn, false).unwrap()[0]
            .captured_from
            .clone()
            .unwrap()["label"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(label.chars().count(), LABEL_MAX);
        assert!(label.ends_with('…'));

        // Cleared, and the session it may sit beside is untouched.
        set_task_session(&conn, &id, "20260826T101804-476080dd").unwrap();
        set_task_captured_from(&conn, &id, None).unwrap();
        let row = &list_tasks(&conn, false).unwrap()[0];
        assert!(row.captured_from.is_none());
        assert_eq!(row.session.as_deref(), Some("20260826T101804-476080dd"));

        assert!(set_task_captured_from(&conn, "task-nope", Some(&mail)).is_err());
    }

    #[test]
    fn test_parse_due_forms() {
        let today = chrono::Utc::now().date_naive();
        assert_eq!(parse_due("").unwrap(), None);
        assert_eq!(parse_due("  ").unwrap(), None);
        assert_eq!(
            parse_due("2026-09-15").unwrap().as_deref(),
            Some("2026-09-15")
        );
        assert_eq!(
            parse_due("today").unwrap().unwrap(),
            today.format("%Y-%m-%d").to_string()
        );
        assert_eq!(
            parse_due("+7d").unwrap().unwrap(),
            (today + chrono::Days::new(7))
                .format("%Y-%m-%d")
                .to_string()
        );
        assert!(parse_due("next tuesday").is_err());
        assert!(parse_due("+xd").is_err());
    }

    #[test]
    fn test_create_and_edit_task() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p1", "project", "R01 renewal")).unwrap();

        let id = create_task(
            &conn,
            "Draft specific aims",
            Some("2026-08-20"),
            Some("R01 renewal"),
            Some("writing"),
        )
        .unwrap();
        let t = &list_tasks(&conn, false).unwrap()[0];
        assert_eq!(t.node_id, id);
        assert_eq!(t.status, "inbox");
        assert_eq!(t.due_at.as_deref(), Some("2026-08-20"));
        assert_eq!(t.project.as_deref(), Some("R01 renewal"));
        assert_eq!(t.context_tag.as_deref(), Some("writing"));

        // Unknown project bounces instead of creating a mystery node.
        assert!(create_task(&conn, "x", None, Some("No Such Project"), None).is_err());

        // Edit: change due, clear context, leave defer untouched.
        update_task_schedule(&conn, &id, Some(Some("2026-08-25")), None, Some(None)).unwrap();
        let t = &list_tasks(&conn, false).unwrap()[0];
        assert_eq!(t.due_at.as_deref(), Some("2026-08-25"));
        assert_eq!(t.context_tag, None);
        assert!(update_task_schedule(&conn, "nope", Some(None), None, None).is_err());
    }

    /// The whole point of the `about` predicate, in one assertion.
    ///
    /// Fails on the old behaviour twice over: there was no `about` at all, so
    /// there was nothing to survive; and `waiting_on` — the only association
    /// that existed — was never closed, so the *other* half of this test
    /// (that a finished task stops claiming somebody owes it) also failed.
    #[test]
    fn a_finished_task_is_still_findable_under_the_person_it_was_about() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-ostrander", "person", "Ostrander")).unwrap();
        let id = create_task(&conn, "Draft the SAS award citation", None, None, None).unwrap();
        add_task_about(&conn, &id, "Ostrander", "manual").unwrap();
        set_task_waiting_on(&conn, &id, "Ostrander", "manual").unwrap();

        // Open: found either way.
        assert_eq!(
            tasks_for_entity(&conn, "p-ostrander", false).unwrap().len(),
            1
        );

        // The negative below is only worth something if the fact was there to
        // begin with. Without this line a `waiting_on` that never got written
        // would make the "it was closed" assertion pass vacuously.
        let before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fact_current
                  WHERE subject_id = ?1 AND predicate = 'waiting_on'",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(before, 1, "the obligation is live while the task is open");

        set_task_status(&conn, &id, "done").unwrap();

        // Closed and excluded from the live board...
        assert!(
            tasks_for_entity(&conn, "p-ostrander", false)
                .unwrap()
                .is_empty(),
            "a done task is not open work"
        );
        // ...but still findable, with its completion stamp, which is the
        // capability this whole change exists for.
        let closed = tasks_for_entity(&conn, "p-ostrander", true).unwrap();
        assert_eq!(closed.len(), 1, "a finished task stays findable under them");
        assert_eq!(closed[0].status, "done");
        assert!(closed[0].completed_at.is_some());
        assert_eq!(closed[0].about.len(), 1);
        assert_eq!(closed[0].about[0].name, "Ostrander");
        assert!(
            !closed[0].about[0].unreviewed,
            "a hand-asserted association is reviewed, not a guess"
        );

        // And the live claim is gone: nobody owes a finished task. This is
        // the assertion that fails loudest on the old code.
        let live_waiting: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fact_current
                  WHERE subject_id = ?1 AND predicate = 'waiting_on'",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(live_waiting, 0, "closing a task closes who owes it");
        // Closed in valid time, not invalidated: it was true, and stopped.
        let closed_not_wrong: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fact
                  WHERE subject_id = ?1 AND predicate = 'waiting_on'
                    AND valid_to IS NOT NULL AND invalidated_at IS NULL",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            closed_not_wrong, 1,
            "a finished obligation ended, it was not wrong"
        );
    }

    /// A task tied to someone ONLY by `waiting_on` survives its own
    /// completion.
    ///
    /// The case that matters most and that the first cut got wrong: `about`
    /// is new, so on any existing graph `waiting_on` is the only association
    /// there is. Filtering on `fact_current` made every one of those tasks
    /// vanish from the person at the instant it was finished — the exact
    /// capability being added, removed by the close that enables it. Note
    /// there is deliberately no `add_task_about` here; adding one would hide
    /// the regression behind the other predicate, which is how the first
    /// version of this test passed while the feature was broken.
    #[test]
    fn waiting_on_alone_still_finds_a_finished_task() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let id = create_task(&conn, "Send the revised figures", None, None, None).unwrap();
        set_task_waiting_on(&conn, &id, "Nadia", "manual").unwrap();
        set_task_status(&conn, &id, "done").unwrap();

        let found = tasks_for_entity(&conn, "p-nadia", true).unwrap();
        assert_eq!(
            found.len(),
            1,
            "a closed waiting_on is history, not absence"
        );
        assert_eq!(found[0].node_id, id);
        // ...while the live column correctly shows nobody owes it any more.
        assert_eq!(found[0].waiting_on, None, "the claim is closed even so");

        // A *refuted* association is different in kind and must not come
        // back: `invalidated_at` means it was never true.
        let other = create_task(&conn, "Book the venue", None, None, None).unwrap();
        add_task_about(&conn, &other, "Nadia", "manual").unwrap();
        conn.execute(
            "UPDATE fact SET invalidated_at = datetime('now')
              WHERE subject_id = ?1 AND predicate = 'about'",
            params![other],
        )
        .unwrap();
        let after = tasks_for_entity(&conn, "p-nadia", true).unwrap();
        assert_eq!(after.len(), 1, "a retracted association stays retracted");
        assert_eq!(after[0].node_id, id);
    }

    /// The filter unions every way a task can be tied to an entity, and ties
    /// nothing else in. The negative half matters most: a filter that returns
    /// everything is indistinguishable from one that works, on a board this
    /// small.
    #[test]
    fn the_entity_filter_unions_the_three_associations_and_the_project() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tidelab")).unwrap();

        let about = create_task(&conn, "Write the intro", None, None, None).unwrap();
        add_task_about(&conn, &about, "Wren", "manual").unwrap();

        let waiting = create_task(&conn, "Collect the consent forms", None, None, None).unwrap();
        set_task_waiting_on(&conn, &waiting, "Wren", "manual").unwrap();

        let assigned = create_task(&conn, "Book the room", None, None, None).unwrap();
        assert_fact(
            &conn,
            &assigned,
            "assigned_to",
            Some("p-wren"),
            None,
            "Book the room is assigned to Wren",
            None,
            None,
            1.0,
            "manual",
        )
        .unwrap();

        let child = create_task(&conn, "Ship the pilot", None, Some("Tidelab"), None).unwrap();
        let unrelated = create_task(&conn, "Renew the parking permit", None, None, None).unwrap();

        let mut found: Vec<String> = tasks_for_entity(&conn, "p-wren", true)
            .unwrap()
            .into_iter()
            .map(|t| t.node_id)
            .collect();
        found.sort();
        let mut want = vec![about, waiting, assigned];
        want.sort();
        assert_eq!(
            found, want,
            "about + waiting_on + assigned_to, and nothing else"
        );

        // The project is a foreign key, not a fact — so it needs its own arm
        // of the filter, and this is what catches its removal.
        let by_project: Vec<String> = tasks_for_entity(&conn, "proj-tide", true)
            .unwrap()
            .into_iter()
            .map(|t| t.node_id)
            .collect();
        assert_eq!(by_project, vec![child], "a task's parent project finds it");
        assert!(
            !by_project.contains(&unrelated),
            "an unrelated task is not everyone's"
        );
    }

    /// `about` is multi-valued and additive. A `set`-shaped API would make
    /// "also file this under Wren" silently drop Ostrander.
    #[test]
    fn about_accumulates_is_idempotent_and_removes_one_at_a_time() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        upsert_node(&conn, &Node::new("p-ostrander", "person", "Ostrander")).unwrap();
        let id = create_task(&conn, "Schedule the committee", None, None, None).unwrap();

        add_task_about(&conn, &id, "Ostrander", "manual").unwrap();
        add_task_about(&conn, &id, "Wren", "manual").unwrap();
        assert_eq!(
            task_about(&conn, &id).unwrap().len(),
            2,
            "adding never replaces"
        );

        // Re-adding is a no-op, so a re-run of the scan is safe.
        add_task_about(&conn, &id, "Wren", "manual").unwrap();
        assert_eq!(task_about(&conn, &id).unwrap().len(), 2, "idempotent");

        assert!(remove_task_about(&conn, &id, "Wren").unwrap());
        let left = task_about(&conn, &id).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].1, "Ostrander", "removing one leaves the other");
        assert!(
            !remove_task_about(&conn, &id, "Wren").unwrap(),
            "removing what is not there reports false rather than erroring"
        );

        // A name the graph does not know is an error, never a new node.
        assert!(add_task_about(&conn, &id, "Nobody At All", "manual").is_err());
        let minted: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE name = 'Nobody At All'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(minted, 0, "a typo must not mint a plausible person");

        assert!(
            add_task_about(&conn, "p-wren", "Ostrander", "manual").is_err(),
            "not a task"
        );
    }

    /// The title scan files what it finds as *shadow*, refuses a bare first
    /// name, and never links one task to another.
    #[test]
    fn the_title_scan_mints_shadow_and_refuses_a_bare_first_name() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tidelab")).unwrap();
        upsert_node(&conn, &Node::new("p-ostrander", "person", "Ostrander")).unwrap();
        conn.execute(
            "INSERT INTO node_alias (alias, node_id, source) VALUES ('wren', 'p-ostrander', 'firstname')",
            [],
        )
        .unwrap();

        let hit = create_task(&conn, "Ship the Tidelab pilot", None, None, None).unwrap();
        let weak = create_task(&conn, "Call wren about the forms", None, None, None).unwrap();
        create_task(&conn, "Renew the parking permit", None, None, None).unwrap();

        let report = propose_task_entities(&conn, true, 0).unwrap();
        assert_eq!(report.scanned, 3);
        assert_eq!(
            report.minted, 1,
            "the canonical project name is a strong match"
        );
        assert!(
            report.refused_weak >= 1,
            "a bare first name has no corroboration here"
        );

        // Filed, and findable...
        let found = tasks_for_entity(&conn, "proj-tide", true).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].node_id, hit);

        // ...but labelled unreviewed, which is the whole bargain.
        let tier: String = conn
            .query_row(
                "SELECT tier FROM fact_current WHERE subject_id = ?1 AND predicate = 'about'",
                params![hit],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tier, "shadow", "inference is served, never asserted");

        assert!(
            task_about(&conn, &weak).unwrap().is_empty(),
            "the weak match was refused, not quietly filed"
        );

        // Re-running proposes nothing new. Stated as a property of the scan,
        // not as a claim about a schedule: nothing wires `scan-tasks` into
        // `scripts/nightly.sh` today, and whether it belongs there is a
        // separate decision from whether repeating it is safe.
        let again = propose_task_entities(&conn, true, 0).unwrap();
        assert_eq!(again.minted, 0, "already-associated tasks are skipped");
    }

    /// A model's `when` is text until it parses, and the repair finds what
    /// went in before that was true.
    ///
    /// Fails on the old behaviour at the first assertion: `"null"` used to
    /// land in `due_at` verbatim.
    #[test]
    fn a_models_when_is_parsed_and_the_old_damage_is_repairable() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();

        // Straight through the accept path, which is where the bug lived.
        let propose = |when: &str| {
            let payload = serde_json::json!({
                "kind": "commitment", "what": format!("thing due {when}"),
                "who": "Wren", "when": when, "direction": "owed_to_me",
            });
            conn.execute(
                "INSERT INTO fact_candidate (payload, status, proposed_by)
                 VALUES (?1, 'proposed', 'llm')",
                params![payload.to_string()],
            )
            .unwrap();
            conn.last_insert_rowid()
        };

        let junk = crate::extract::accept_commitment(&conn, propose("null")).unwrap();
        let real = crate::extract::accept_commitment(&conn, propose("2026-09-15")).unwrap();
        let prose = crate::extract::accept_commitment(&conn, propose("sometime soon")).unwrap();

        let due = |id: &str| -> Option<String> {
            conn.query_row(
                "SELECT due_at FROM task_detail WHERE node_id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(
            due(&junk),
            None,
            "'null' is not a date and must not be stored"
        );
        assert_eq!(due(&prose), None, "neither is prose");
        assert_eq!(
            due(&real).as_deref(),
            Some("2026-09-15"),
            "a real date survives"
        );

        // And the fact's valid_from — the half that is easy to forget,
        // because nothing about the board shows it.
        let vf: Option<String> = conn
            .query_row(
                "SELECT valid_from FROM fact WHERE subject_id = ?1 AND predicate = 'waiting_on'",
                params![junk],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            vf, None,
            "garbage must not reach bi-temporal valid time either"
        );

        // The repair, for rows written before the parse existed. Hand-write
        // the damage the old code would have made.
        conn.execute(
            "UPDATE task_detail SET due_at = 'null' WHERE node_id = ?1",
            params![junk],
        )
        .unwrap();
        conn.execute(
            "UPDATE fact SET valid_from = 'whenever' WHERE subject_id = ?1",
            params![junk],
        )
        .unwrap();

        let dry = repair_unparseable_dates(&conn, false).unwrap();
        assert!(dry.found.len() >= 2, "the survey sees both columns");
        assert_eq!(dry.repaired, 0, "a survey must not write");
        assert_eq!(
            due(&junk).as_deref(),
            Some("null"),
            "and must not have written"
        );

        let applied = repair_unparseable_dates(&conn, true).unwrap();
        assert!(applied.repaired >= 2);
        assert_eq!(due(&junk), None);

        // The good row is untouched — a repair that also erases valid data
        // is not a repair.
        assert_eq!(due(&real).as_deref(), Some("2026-09-15"));
        assert!(
            repair_unparseable_dates(&conn, false)
                .unwrap()
                .found
                .is_empty(),
            "and it is idempotent"
        );
    }

    /// Unfiling actually unfiles, while completion still preserves history.
    ///
    /// These two write the *same* mechanism — `valid_to`, positive, not
    /// invalidated — and mean opposite things, so a filter that honours one
    /// blindly breaks the other. Ignoring `valid_to` wholesale (needed so a
    /// finished task stays findable) made `remove_task_about` a no-op that
    /// still answered success: the task stayed on the board, rendering with
    /// `about: []` beside the person it claimed not to be about, because the
    /// display column reads `fact_current` and the filter did not.
    #[test]
    fn an_explicit_unfile_removes_the_task_but_completion_does_not() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();

        // Editorial close: a human says this is not filed here.
        let unfiled = create_task(&conn, "Write the abstract", None, None, None).unwrap();
        add_task_about(&conn, &unfiled, "Nadia", "manual").unwrap();
        assert_eq!(tasks_for_entity(&conn, "p-nadia", true).unwrap().len(), 1);
        assert!(remove_task_about(&conn, &unfiled, "Nadia").unwrap());
        assert!(
            tasks_for_entity(&conn, "p-nadia", true).unwrap().is_empty(),
            "an explicit unfile is not a no-op"
        );

        // Temporal close: the work finished, and it was still theirs.
        let finished = create_task(&conn, "Send the figures", None, None, None).unwrap();
        set_task_waiting_on(&conn, &finished, "Nadia", "manual").unwrap();
        set_task_status(&conn, &finished, "done").unwrap();
        let found = tasks_for_entity(&conn, "p-nadia", true).unwrap();
        assert_eq!(found.len(), 1, "finishing is not unfiling");
        assert_eq!(found[0].node_id, finished);
    }

    /// Clearing `waiting_on` is the correction path, so it must actually
    /// correct — while handing the task on must not.
    ///
    /// Both write through the same function and used to write the same close,
    /// so a wrongly-set name left the task on that person's board with no way
    /// to get it off: `about_remove` cannot reach this predicate, and nothing
    /// else clears it.
    #[test]
    fn clearing_waiting_on_retracts_but_handing_it_on_does_not() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();

        // Set in error, then cleared: it should be as if it never was.
        let mistake = create_task(&conn, "Book the venue", None, None, None).unwrap();
        set_task_waiting_on(&conn, &mistake, "Nadia", "manual").unwrap();
        assert_eq!(tasks_for_entity(&conn, "p-nadia", true).unwrap().len(), 1);
        set_task_waiting_on(&conn, &mistake, "", "manual").unwrap();
        assert!(
            tasks_for_entity(&conn, "p-nadia", true).unwrap().is_empty(),
            "clearing a wrongly-set claim has to be able to undo it"
        );

        // Handed on: she did hold it, and history keeps that.
        let handed = create_task(&conn, "Collect the forms", None, None, None).unwrap();
        set_task_waiting_on(&conn, &handed, "Nadia", "manual").unwrap();
        set_task_waiting_on(&conn, &handed, "Wren", "manual").unwrap();
        assert_eq!(
            tasks_for_entity(&conn, "p-nadia", true).unwrap().len(),
            1,
            "a hand-off is not a retraction"
        );
        assert_eq!(tasks_for_entity(&conn, "p-wren", true).unwrap().len(), 1);
    }

    /// The invariant holds however the call is split, because it lives on the
    /// writer rather than on the caller.
    ///
    /// Ordering `status` last in `kg_task_update` closed the one-call form
    /// and left the two-call form open — `{status: "done"}`, then
    /// `{waiting_on: "Nadia"}` a turn later, and nothing runs afterwards to
    /// close it. Every entity-anchored read of her then carries a ball she
    /// handed back, which is the sentence `set_task_status` uses for why the
    /// close exists at all.
    #[test]
    fn a_finished_task_cannot_acquire_a_live_obligation() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let id = create_task(&conn, "Send the figures", None, None, None).unwrap();

        set_task_status(&conn, &id, "done").unwrap();
        // A separate turn, recording who had owed it.
        set_task_waiting_on(&conn, &id, "Nadia", "manual").unwrap();

        let live: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fact_current
                  WHERE subject_id = ?1 AND predicate = 'waiting_on'",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(live, 0, "a done task holds nobody to anything");

        // The intent is kept, as history: she did owe it, and that is what
        // puts the finished task on her card.
        let found = tasks_for_entity(&conn, "p-nadia", true).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].previously_waiting_on, vec!["Nadia".to_string()]);
    }

    /// The `about` write path refuses what it cannot resolve unambiguously,
    /// and refuses another task outright.
    #[test]
    fn about_refuses_an_ambiguous_name_and_a_task_target() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("wren-a", "person", "Wren")).unwrap();
        upsert_node(&conn, &Node::new("wren-b", "person", "Wren")).unwrap();
        let id = create_task(&conn, "Write the abstract", None, None, None).unwrap();
        let other = create_task(&conn, "Book the venue", None, None, None).unwrap();

        let err = add_task_about(&conn, &id, "Wren", "manual")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("matches 2 nodes"),
            "it says what is ambiguous: {err}"
        );
        assert!(
            err.contains("wren-a") && err.contains("wren-b"),
            "and names both"
        );
        assert!(
            task_about(&conn, &id).unwrap().is_empty(),
            "an ambiguous name files nothing — `about` is permanent"
        );
        // Naming the id resolves it.
        add_task_about(&conn, &id, "wren-a", "manual").unwrap();
        assert_eq!(task_about(&conn, &id).unwrap().len(), 1);

        // And a task is not something a task is about.
        let err = add_task_about(&conn, &id, "Book the venue", "manual")
            .unwrap_err()
            .to_string();
        assert!(err.contains("is a task"), "{err}");
        assert!(task_about(&conn, &other).unwrap().is_empty());
    }

    /// A task on somebody's card through a CLOSED claim says so on the task.
    ///
    /// Otherwise it renders `waiting_on: null`, `about: []` and nothing else
    /// — a row whose presence has no visible cause, which reads like a bug in
    /// the filter rather than the feature working. And this is the case the
    /// filter exists for: before `about`, a closed `waiting_on` was the only
    /// reason a finished task appeared under anyone.
    #[test]
    fn a_closed_claim_explains_itself_on_the_task() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let id = create_task(&conn, "Send the figures", None, None, None).unwrap();
        set_task_waiting_on(&conn, &id, "Nadia", "manual").unwrap();
        set_task_status(&conn, &id, "done").unwrap();

        let found = tasks_for_entity(&conn, "p-nadia", true).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].waiting_on, None, "nobody owes a finished task");
        assert!(
            found[0].about.is_empty(),
            "and it was never filed under her"
        );
        assert_eq!(
            found[0].previously_waiting_on,
            vec!["Nadia".to_string()],
            "so this is the only thing that says why it is on her card"
        );

        // A RETRACTED claim must not reappear here — the correction removed
        // her from the card, and naming her would put her back on it.
        let other = create_task(&conn, "Book the venue", None, None, None).unwrap();
        set_task_waiting_on(&conn, &other, "Nadia", "manual").unwrap();
        set_task_waiting_on(&conn, &other, "", "manual").unwrap();
        assert!(
            list_tasks(&conn, true)
                .unwrap()
                .iter()
                .find(|t| t.node_id == other)
                .unwrap()
                .previously_waiting_on
                .is_empty(),
            "a retraction is not a history"
        );
    }

    /// An unreadable date says so on the task, not on a stream nobody reads.
    #[test]
    fn an_unreadable_when_is_recorded_where_the_accepter_will_see_it() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let propose = |when: &str| {
            conn.execute(
                "INSERT INTO fact_candidate (payload, status, proposed_by)
                 VALUES (?1, 'proposed', 'llm')",
                params![serde_json::json!({
                    "kind": "commitment", "what": format!("thing {when}"),
                    "who": "Nadia", "when": when, "direction": "owed_to_me",
                })
                .to_string()],
            )
            .unwrap();
            conn.last_insert_rowid()
        };
        let junk = crate::extract::accept_commitment(&conn, propose("sometime soon")).unwrap();
        let fine = crate::extract::accept_commitment(&conn, propose("2026-09-15")).unwrap();

        let by_id = |id: &str| {
            list_tasks(&conn, true)
                .unwrap()
                .into_iter()
                .find(|t| t.node_id == id)
                .unwrap()
        };
        let bad = by_id(&junk);
        assert_eq!(bad.due_at, None, "no date was stored");
        let note = bad.unreadable_when.expect("and the task says why");
        assert!(
            note.contains("sometime soon"),
            "quoting what arrived: {note}"
        );
        assert_eq!(
            by_id(&fine).unreadable_when,
            None,
            "a task with a readable date carries no complaint"
        );
    }

    /// A retracted claim is gone from the bi-temporal record too, not just
    /// from the live one.
    ///
    /// `facts_as_of` filters on valid time ALONE — it never reads
    /// `invalidated_at`, deliberately, because supersession sets both
    /// timelines. So retracting by setting that column by itself removes the
    /// claim from every live surface while leaving it answering every as-of
    /// date before now: the person is off her board and still on her
    /// timeline. `invalidate_never_true` collapses valid time to a
    /// zero-length window for exactly this reason, and hand-written SQL that
    /// reproduces its `WHERE` clause does not reproduce its reasoning.
    #[test]
    fn clearing_a_claim_removes_it_from_as_of_queries_too() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let id = create_task(&conn, "Send the figures", None, None, None).unwrap();
        set_task_waiting_on(&conn, &id, "Nadia", "manual").unwrap();

        let seen_before =
            crate::fact::facts_as_of(&conn, "p-nadia", "2099-01-01", 10, false).unwrap();
        assert!(
            seen_before.iter().any(|f| f.predicate == "waiting_on"),
            "non-vacuous: the claim is on her timeline to begin with"
        );

        set_task_waiting_on(&conn, &id, "", "manual").unwrap();

        assert!(
            tasks_for_entity(&conn, "p-nadia", true).unwrap().is_empty(),
            "gone from the board"
        );
        let after = crate::fact::facts_as_of(&conn, "p-nadia", "2099-01-01", 10, false).unwrap();
        assert!(
            !after.iter().any(|f| f.predicate == "waiting_on"),
            "and gone from the timeline — a retraction that only hides it \
             from live reads is half a retraction"
        );
    }

    /// A due date and a valid time are different questions, and accepting a
    /// commitment must not answer one with the other.
    ///
    /// `when` says when the work is owed; `valid_from` says when the belief
    /// started holding, which is when the commitment was made. Passing the
    /// deadline as the valid time made `facts_as_of` — which filters
    /// `valid_from <= as_of` — refuse to answer with the obligation until the
    /// day it came due.
    #[test]
    fn a_due_date_is_not_a_valid_time() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let (ep_id, _) = crate::episode::upsert_episode(
            &conn,
            &crate::episode::Episode {
                id: 0,
                uid: String::new(),
                source: "agent:mecha".into(),
                source_id: "sess-commit".into(),
                source_ref: None,
                body: "Nadia agreed to send the revised figures by December.".into(),
                occurred_at: "2026-09-04 10:00:00".into(),
                occurred_end: None,
                ingested_at: String::new(),
                lat: None,
                lon: None,
                location: None,
                sensitivity: "personal".into(),
                scope_id: None,
                meta: None,
                raw: None,
                utterances: None,
            },
        )
        .unwrap();
        conn.execute(
            "INSERT INTO fact_candidate (payload, status, proposed_by, episode_id)
             VALUES (?1, 'proposed', 'llm', ?2)",
            params![
                serde_json::json!({
                    "kind": "commitment", "what": "Send the revised figures",
                    "who": "Nadia", "when": "2026-12-01", "direction": "owed_to_me",
                })
                .to_string(),
                ep_id
            ],
        )
        .unwrap();
        let cid = conn.last_insert_rowid();
        let task = crate::extract::accept_commitment(&conn, cid).unwrap();

        // The deadline goes where deadlines go.
        let due: Option<String> = conn
            .query_row(
                "SELECT due_at FROM task_detail WHERE node_id = ?1",
                params![task],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            due.as_deref(),
            Some("2026-12-01"),
            "the task is due in December"
        );

        // The belief started when the commitment was made, not in December.
        let mut stmt = conn
            .prepare("SELECT predicate, valid_from FROM fact WHERE subject_id = ?1")
            .unwrap();
        let rows: Vec<(String, Option<String>)> = stmt
            .query_map(params![task], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert!(!rows.is_empty(), "the accept asserts facts at all");
        for (predicate, valid_from) in &rows {
            let vf = valid_from.as_deref().unwrap_or_default();
            assert!(
                vf.starts_with("2026-09-04"),
                "{predicate} should hold from the episode's time, got {vf:?}"
            );
            assert!(
                !vf.starts_with("2026-12"),
                "{predicate} must not take the deadline as its valid time"
            );
        }

        // ...so an as-of query today answers with the obligation, rather than
        // hiding it until it is already due.
        let today = crate::fact::facts_as_of(&conn, "p-nadia", "2026-09-05", 10, false).unwrap();
        assert!(
            today.iter().any(|f| f.predicate == "waiting_on"),
            "an obligation is visible while it is still outstanding"
        );

        // And the repair finds nothing to do, because the writer is right.
        let (conflated, _) = repair_commitment_valid_from(&conn, false).unwrap();
        assert!(conflated.is_empty());
    }

    /// The repair rewrites a deadline that was stored as a valid time, and
    /// reports before it writes.
    #[test]
    fn the_repair_puts_a_misfiled_deadline_back() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let (ep_id, _) = crate::episode::upsert_episode(
            &conn,
            &crate::episode::Episode {
                id: 0,
                uid: String::new(),
                source: "agent:mecha".into(),
                source_id: "sess-old".into(),
                source_ref: None,
                body: "An older commitment.".into(),
                occurred_at: "2026-09-04 10:00:00".into(),
                occurred_end: None,
                ingested_at: String::new(),
                lat: None,
                lon: None,
                location: None,
                sensitivity: "personal".into(),
                scope_id: None,
                meta: None,
                raw: None,
                utterances: None,
            },
        )
        .unwrap();
        // What the old writer produced: the deadline in the valid-time column.
        crate::fact::assert_fact(
            &conn,
            "p-nadia",
            "waiting_on",
            None,
            Some("x"),
            "an old commitment belief",
            Some(ep_id),
            Some("2026-12-01"),
            0.8,
            "llm:commitment",
        )
        .unwrap();

        let (found, fixed) = repair_commitment_valid_from(&conn, false).unwrap();
        assert_eq!(found.len(), 1, "the survey sees it");
        assert_eq!(fixed, 0, "and does not write");

        let (_, fixed) = repair_commitment_valid_from(&conn, true).unwrap();
        assert_eq!(fixed, 1);
        let (after, _) = repair_commitment_valid_from(&conn, false).unwrap();
        assert!(after.is_empty(), "and it is idempotent");
    }

    /// Correcting a mis-set `waiting_on` by naming the right person, then
    /// clearing, actually removes it from the first person.
    ///
    /// The common correction gesture is "no, it's Wren" — a re-point, which
    /// closes Nadia's row in valid time. `waiting_on` reads through
    /// `valid_to`, so she kept the task on her card, and a clear scoped to
    /// LIVE rows could never reach hers: no command could undo it. An
    /// editorial close is editorial whenever you get round to it.
    #[test]
    fn a_wrong_name_is_recoverable_even_after_re_pointing() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        let id = create_task(&conn, "Book the venue", None, None, None).unwrap();

        set_task_waiting_on(&conn, &id, "Nadia", "manual").unwrap(); // wrong person
        set_task_waiting_on(&conn, &id, "Wren", "manual").unwrap(); // the correction
        assert_eq!(
            tasks_for_entity(&conn, "p-nadia", true).unwrap().len(),
            1,
            "a re-point alone still reads as history — she did hold it"
        );

        // Now say it outright: nobody owes this.
        set_task_waiting_on(&conn, &id, "", "manual").unwrap();
        assert!(
            tasks_for_entity(&conn, "p-nadia", true).unwrap().is_empty(),
            "the clear reaches an already-closed row, or nothing ever can"
        );
        assert!(tasks_for_entity(&conn, "p-wren", true).unwrap().is_empty());
    }

    /// An unreviewed association says so on the way out.
    #[test]
    fn a_scanned_association_is_labelled_unreviewed() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tidelab")).unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let scanned = create_task(&conn, "Ship the Tidelab pilot", None, None, None).unwrap();
        let asserted = create_task(&conn, "Write the summary", None, None, None).unwrap();
        add_task_about(&conn, &asserted, "Nadia", "manual").unwrap();
        propose_task_entities(&conn, true, 0).unwrap();

        let by_id = |id: &str| {
            list_tasks(&conn, true)
                .unwrap()
                .into_iter()
                .find(|t| t.node_id == id)
                .unwrap()
        };
        let guess = by_id(&scanned);
        assert_eq!(guess.about.len(), 1);
        assert!(
            guess.about[0].unreviewed,
            "a title-scan guess must not render like an assertion"
        );
        assert!(
            !by_id(&asserted).about[0].unreviewed,
            "and what a human filed must not render like a guess"
        );
    }

    /// The scan surveys before it writes, and the survey's count is the
    /// apply's count.
    #[test]
    fn the_scan_is_dry_by_default_and_bounded_when_asked() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tidelab")).unwrap();
        upsert_node(&conn, &Node::new("proj-flow", "project", "Flowmail")).unwrap();
        create_task(&conn, "Ship the Tidelab pilot", None, None, None).unwrap();
        create_task(&conn, "Fix the Flowmail sync", None, None, None).unwrap();

        let dry = propose_task_entities(&conn, false, 0).unwrap();
        assert_eq!(dry.minted, 2, "the survey counts what an apply would write");
        // The cap binds on a survey too, or the preview a human judges
        // overstates the run it is previewing.
        let dry_capped = propose_task_entities(&conn, false, 1).unwrap();
        assert_eq!(dry_capped.minted, 1, "the preview honours --limit");
        assert!(dry_capped.capped);
        assert!(
            list_tasks(&conn, true)
                .unwrap()
                .iter()
                .all(|t| t.about.is_empty()),
            "and writes none of it"
        );

        let capped = propose_task_entities(&conn, true, 1).unwrap();
        assert_eq!(capped.minted, 1);
        assert!(capped.capped, "a bounded pass says it stopped early");

        let rest = propose_task_entities(&conn, true, 0).unwrap();
        assert_eq!(rest.minted, 1, "the second pass finishes the job");
        assert!(!rest.capped);
    }

    /// Handing a task on keeps it on the board of whoever had it before.
    ///
    /// Reassignment used to invalidate — "never true" — so a task passed from
    /// one person to another vanished from the first entirely, while the same
    /// task merely *finished* under them was kept. Two ways of ceasing to owe
    /// something, one of them recorded as if it had never happened.
    #[test]
    fn reassigning_waiting_on_does_not_erase_who_had_it_before() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        let id = create_task(&conn, "Collect the consent forms", None, None, None).unwrap();

        set_task_waiting_on(&conn, &id, "Nadia", "manual").unwrap();
        set_task_waiting_on(&conn, &id, "Wren", "manual").unwrap();

        assert_eq!(
            tasks_for_entity(&conn, "p-nadia", true).unwrap().len(),
            1,
            "she did hold it, and then it moved"
        );
        assert_eq!(tasks_for_entity(&conn, "p-wren", true).unwrap().len(), 1);
        // Exactly one live claim, though — the point of retiring the old one.
        let live: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fact_current
                  WHERE subject_id = ?1 AND predicate = 'waiting_on'",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(live, 1, "no two live claims about who owes this");
        assert_eq!(
            list_tasks(&conn, true).unwrap()[0].waiting_on.as_deref(),
            Some("Wren")
        );
    }

    /// Two open tasks with the same title each get their own association.
    ///
    /// The shadow mint re-resolved subject and object by NAME, ignoring the
    /// `subject_node`/`object_node` the scan had set. Two tasks sharing a
    /// title both landed on whichever node the lookup returned first: one
    /// collected both associations, the other got none, and because the
    /// `seen` guard keys on the scan's ids rather than the resolved ones it
    /// never matched — so every run re-minted, forever. Exactly the failure
    /// the rejection-memory comment claims to prevent.
    #[test]
    fn same_titled_tasks_do_not_collapse_onto_one_node() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tidelab")).unwrap();
        let a = create_task(&conn, "Ship the Tidelab pilot", None, None, None).unwrap();
        let b = create_task(&conn, "Ship the Tidelab pilot", None, None, None).unwrap();
        assert_ne!(a, b, "two distinct tasks that happen to read the same");

        let report = propose_task_entities(&conn, true, 0).unwrap();
        assert_eq!(report.minted, 2, "one association each");
        assert_eq!(task_about(&conn, &a).unwrap().len(), 1, "the first task");
        assert_eq!(task_about(&conn, &b).unwrap().len(), 1, "and the second");

        // And the guard now recognises both, so a re-run is quiet.
        let again = propose_task_entities(&conn, true, 0).unwrap();
        assert_eq!(again.minted, 0, "no re-mint on the next pass");
        assert_eq!(again.already, 2);
    }

    /// A timestamp keeps its date, on both separators.
    ///
    /// The space form is the one this graph writes everywhere —
    /// `ids::now_ts()`, every `occurred_at`, and `commitment_valid_from` —
    /// so refusing it made `kg_upsert` reject the format the store itself
    /// produces, while `repair_unparseable_dates` went on certifying that
    /// exact value as a good date.
    #[test]
    fn parse_due_keeps_the_date_half_of_a_timestamp() {
        assert_eq!(
            parse_due("2026-09-15 17:00:00").unwrap().as_deref(),
            Some("2026-09-15"),
            "SQLite's own datetime shape, which the graph writes everywhere"
        );
        assert_eq!(
            parse_due("2026-09-15T17:00:00Z").unwrap().as_deref(),
            Some("2026-09-15"),
            "the one input shape where refusing would lose a real date"
        );
        assert_eq!(
            parse_due("2026-09-15").unwrap().as_deref(),
            Some("2026-09-15")
        );
        // Still not a date, and still refused rather than half-read.
        assert!(parse_due("null").is_err());
        assert!(parse_due("sometime").is_err());
        assert!(
            parse_due("tomorrowT12").is_err(),
            "the split is not a licence"
        );
    }

    /// A recorded denial does not hold the association open.
    ///
    /// The subtle cost of reading raw `fact` to see `valid_to` history:
    /// `fact_current` was doing three things, and `polarity = 'positive'` is
    /// the one easiest to lose on the way out (V013 names GTD as a consumer
    /// that must not traverse negatives). A correction denying an association
    /// supersedes the positive and writes a live NEGATIVE in its place — so
    /// without the guard, the denial itself is what keeps the task filed
    /// under the person it was denied for.
    #[test]
    fn a_denied_association_does_not_keep_the_task_on_the_board() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let id = create_task(&conn, "Send the revised figures", None, None, None).unwrap();
        add_task_about(&conn, &id, "Nadia", "manual").unwrap();
        assert_eq!(tasks_for_entity(&conn, "p-nadia", true).unwrap().len(), 1);

        // What `corrections::apply` does to a denial with no replacement:
        // supersede the positive, then record the negative as live.
        conn.execute(
            "UPDATE fact SET valid_to = datetime('now'), invalidated_at = datetime('now')
              WHERE subject_id = ?1 AND predicate = 'about' AND polarity = 'positive'",
            params![id],
        )
        .unwrap();
        crate::fact::assert_negative_fact(
            &conn,
            &id,
            "about",
            Some("p-nadia"),
            None,
            "Send the revised figures is NOT about Nadia",
            None,
            1.0,
            "manual",
        )
        .unwrap();

        assert!(
            tasks_for_entity(&conn, "p-nadia", true).unwrap().is_empty(),
            "a denial is not an association"
        );
    }

    /// Closing a task retires the claim, not the denial.
    #[test]
    fn closing_a_task_leaves_a_recorded_denial_standing() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let id = create_task(&conn, "Chase the reviewers", None, None, None).unwrap();
        crate::fact::assert_negative_fact(
            &conn,
            &id,
            "waiting_on",
            Some("p-nadia"),
            None,
            "Chase the reviewers is NOT waiting on Nadia",
            None,
            1.0,
            "manual",
        )
        .unwrap();

        set_task_status(&conn, &id, "done").unwrap();

        let live_negative: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fact
                  WHERE subject_id = ?1 AND predicate = 'waiting_on'
                    AND polarity = 'negative'
                    AND valid_to IS NULL AND invalidated_at IS NULL",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            live_negative, 1,
            "finishing a task does not make a denial stop being true"
        );
    }

    /// A human verdict survives the next scan.
    ///
    /// The scan's only guard was "no live `about` fact". Refuting leaves
    /// `invalidated_at` and removing leaves `valid_to` — neither is live, so
    /// a nightly re-minted every rejected association forever and fed the
    /// class ledger a fresh verdict on a settled question each time.
    #[test]
    fn the_scan_does_not_re_propose_what_a_human_already_rejected() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tidelab")).unwrap();
        let id = create_task(&conn, "Ship the Tidelab pilot", None, None, None).unwrap();

        assert_eq!(propose_task_entities(&conn, true, 0).unwrap().minted, 1);

        // A human says no — the `shadow --refute` path, which retracts as
        // never true rather than closing valid time.
        conn.execute(
            "UPDATE fact SET invalidated_at = datetime('now')
              WHERE subject_id = ?1 AND predicate = 'about'",
            params![id],
        )
        .unwrap();
        assert!(task_about(&conn, &id).unwrap().is_empty());

        let again = propose_task_entities(&conn, true, 0).unwrap();
        assert_eq!(again.minted, 0, "a refusal is remembered, not re-litigated");
        assert_eq!(
            again.already, 1,
            "and the counter reports it, rather than being unreachable"
        );
        assert!(
            task_about(&conn, &id).unwrap().is_empty(),
            "and the association stays gone"
        );

        // The valid-time close (`remove_task_about`) is remembered too.
        let other = create_task(&conn, "Tidelab budget review", None, None, None).unwrap();
        add_task_about(&conn, &other, "Tidelab", "manual").unwrap();
        remove_task_about(&conn, &other, "Tidelab").unwrap();
        assert_eq!(propose_task_entities(&conn, true, 0).unwrap().minted, 0);
    }

    /// Archived work does not collect fresh unreviewed associations.
    #[test]
    fn the_scan_leaves_closed_tasks_alone() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tidelab")).unwrap();
        let id = create_task(&conn, "Ship the Tidelab pilot", None, None, None).unwrap();
        set_task_status(&conn, &id, "done").unwrap();
        let report = propose_task_entities(&conn, true, 0).unwrap();
        assert_eq!(report.scanned, 0, "a finished task is not a review target");
        assert_eq!(report.minted, 0);
    }

    /// Task nodes are in `nodes` like anything else, so the scan has to
    /// exclude them explicitly or every task links to every task sharing a
    /// word. This is the test for that one `continue`.
    #[test]
    fn the_title_scan_never_links_one_task_to_another() {
        let conn = open_memory().unwrap();
        create_task(&conn, "Review the Tidelab budget", None, None, None).unwrap();
        create_task(&conn, "Review the Tidelab budget again", None, None, None).unwrap();
        let report = propose_task_entities(&conn, true, 0).unwrap();
        assert_eq!(
            report.minted, 0,
            "tasks are not entities to file each other under"
        );
    }
}

#[cfg(test)]
mod position_tests {
    use super::*;
    use crate::db;

    fn task(conn: &Connection, name: &str) -> String {
        create_task(conn, name, None, None, None).unwrap()
    }

    #[test]
    fn a_task_carries_its_creation_time_and_no_position_until_placed() {
        let conn = db::open_memory().unwrap();
        let id = task(&conn, "Book the room");
        let t = list_tasks(&conn, false)
            .unwrap()
            .into_iter()
            .find(|t| t.node_id == id)
            .unwrap();
        assert!(t.created_at.is_some(), "created_at rides the payload");
        assert_eq!(t.position, None);
    }

    #[test]
    fn a_position_is_set_read_back_and_cleared() {
        let conn = db::open_memory().unwrap();
        let id = task(&conn, "Book the room");
        set_task_position(&conn, &id, Some(1.5)).unwrap();
        let read = |c: &Connection| {
            list_tasks(c, false)
                .unwrap()
                .into_iter()
                .find(|t| t.node_id == id)
                .unwrap()
                .position
        };
        assert_eq!(read(&conn), Some(1.5));
        set_task_position(&conn, &id, Some(-2.0)).unwrap();
        assert_eq!(read(&conn), Some(-2.0));
        set_task_position(&conn, &id, None).unwrap();
        assert_eq!(read(&conn), None);
    }

    #[test]
    fn a_position_must_be_finite_and_on_a_task() {
        let conn = db::open_memory().unwrap();
        let id = task(&conn, "Book the room");
        assert!(set_task_position(&conn, &id, Some(f64::NAN)).is_err());
        assert!(set_task_position(&conn, &id, Some(f64::INFINITY)).is_err());
        assert!(set_task_position(&conn, "task-nope", Some(1.0)).is_err());
    }

    #[test]
    fn a_non_numeric_position_reads_as_unplaced_not_an_error() {
        let conn = db::open_memory().unwrap();
        let id = task(&conn, "Book the room");
        conn.execute(
            "UPDATE nodes SET properties = json_set(properties, '$.position', 'first') WHERE id = ?1",
            [&id],
        )
        .unwrap();
        let t = list_tasks(&conn, false)
            .unwrap()
            .into_iter()
            .find(|t| t.node_id == id)
            .unwrap();
        assert_eq!(t.position, None);
        // A boolean is not a place either, though SQLite would hand it back as 1.
        conn.execute(
            "UPDATE nodes SET properties = json_set(properties, '$.position', json('true')) WHERE id = ?1",
            [&id],
        )
        .unwrap();
        let t = list_tasks(&conn, false)
            .unwrap()
            .into_iter()
            .find(|t| t.node_id == id)
            .unwrap();
        assert_eq!(t.position, None);
    }

    fn log_of(conn: &Connection, task: &str) -> Vec<(String, Option<String>, String)> {
        task_events(conn, Some(task))
            .unwrap()
            .into_iter()
            .map(|e| (e.kind, e.from, e.to))
            .collect()
    }

    /// The log is the moves, in order: created, then each change of status.
    /// A call that leaves the status where it was writes no line, or a board
    /// that re-sends a row would fill the log with moves nobody made.
    #[test]
    fn a_task_logs_its_creation_and_each_status_move_and_nothing_for_a_move_to_itself() {
        let conn = crate::db::open_memory().unwrap();
        let id = create_task(&conn, "Send the figures", None, None, None).unwrap();
        set_task_status(&conn, &id, "next").unwrap();
        set_task_status(&conn, &id, "next").unwrap();
        set_task_status(&conn, &id, "done").unwrap();
        set_task_status(&conn, &id, "next").unwrap();
        let s = |w: &str| w.to_string();
        assert_eq!(
            log_of(&conn, &id),
            vec![
                (s("created"), None, s("inbox")),
                (s("status"), Some(s("inbox")), s("next")),
                (s("status"), Some(s("next")), s("done")),
                (s("status"), Some(s("done")), s("next")),
            ]
        );
        // One task's lines are that task's only; with no task, every line.
        let other = create_task(&conn, "Book the venue", None, None, None).unwrap();
        assert_eq!(log_of(&conn, &other).len(), 1);
        assert_eq!(task_events(&conn, None).unwrap().len(), 5);
    }

    /// The words a caller gives are stored as given, and a caller that gives
    /// none leaves NULL, never a word that reads like an answer.
    #[test]
    fn the_log_keeps_the_callers_words_and_null_where_it_gave_none() {
        let conn = crate::db::open_memory().unwrap();
        let who = Who {
            actor: Some("owner"),
            surface: Some("web"),
        };
        let id = create_task_by(&conn, "Send the figures", None, None, None, &who).unwrap();
        set_task_status(&conn, &id, "next").unwrap();
        set_task_status_by(&conn, &id, "waiting", &Who::through("graph-tui")).unwrap();
        let events = task_events(&conn, Some(&id)).unwrap();
        let said: Vec<(Option<&str>, Option<&str>)> = events
            .iter()
            .map(|e| (e.actor.as_deref(), e.surface.as_deref()))
            .collect();
        assert_eq!(
            said,
            vec![
                (Some("owner"), Some("web")),
                (None, None),
                (None, Some("graph-tui")),
            ]
        );
        assert!(events.iter().all(|e| !e.at.is_empty()));
    }

    /// A word that is not one plain label is refused before anything is
    /// written: the log holds labels, and must not be a place to put text.
    #[test]
    fn a_word_that_is_not_a_plain_label_is_refused_and_nothing_moves() {
        let conn = crate::db::open_memory().unwrap();
        let id = create_task(&conn, "Send the figures", None, None, None).unwrap();
        let long = "a".repeat(WHO_WORD_MAX + 1);
        for bad in ["", "The Owner", "owner; drop", long.as_str()] {
            let who = Who {
                actor: Some(bad),
                surface: None,
            };
            assert!(
                set_task_status_by(&conn, &id, "next", &who).is_err(),
                "{bad:?}"
            );
            assert!(create_task_by(&conn, "x", None, None, None, &who).is_err());
        }
        assert_eq!(get_task(&conn, &id).unwrap().unwrap().status, "inbox");
        assert_eq!(log_of(&conn, &id).len(), 1);
        assert_eq!(
            list_tasks(&conn, true).unwrap().len(),
            1,
            "no task was made"
        );
    }

    /// The move and its line are one write. With the log unable to take a
    /// line, the status stays where it was, and so does the claim a close
    /// would have retired.
    #[test]
    fn a_move_whose_line_cannot_be_written_does_not_happen() {
        let conn = crate::db::open_memory().unwrap();
        let id = create_task(&conn, "Send the figures", None, None, None).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER no_log BEFORE INSERT ON task_event BEGIN
                 SELECT RAISE(ABORT, 'the log is closed');
             END;",
        )
        .unwrap();
        assert!(set_task_status(&conn, &id, "done").is_err());
        let t = get_task(&conn, &id).unwrap().unwrap();
        assert_eq!(t.status, "inbox");
        assert!(t.completed_at.is_none());
        assert!(create_task(&conn, "Book the venue", None, None, None).is_err());
        assert_eq!(list_tasks(&conn, true).unwrap().len(), 1);
        // And a later move works again once the log does.
        conn.execute_batch("DROP TRIGGER no_log").unwrap();
        set_task_status(&conn, &id, "done").unwrap();
        assert_eq!(log_of(&conn, &id).len(), 2);
    }

    #[test]
    fn working_is_open_and_logs_both_moves() {
        let conn = db::open_memory().unwrap();
        let first = create_task(&conn, "Count tiles", None, None, None).unwrap();
        let second = create_task(&conn, "Cut tiles", None, None, None).unwrap();
        set_task_status(&conn, &second, "next").unwrap();
        set_task_status(&conn, &first, "done").unwrap();
        set_task_status(&conn, &first, "working").unwrap();
        let board = list_tasks(&conn, false).unwrap();
        assert_eq!(board[0].node_id, first);
        assert!(board[0].completed_at.is_none());
        assert_eq!(board[1].node_id, second);
        set_task_status(&conn, &first, "waiting").unwrap();
        assert_eq!(
            &log_of(&conn, &first)[2..],
            &[
                ("status".into(), Some("done".into()), "working".into()),
                ("status".into(), Some("working".into()), "waiting".into()),
            ]
        );
    }

    #[test]
    fn notes_and_now_log_only_changes_and_never_store_the_text_in_the_log() {
        let conn = db::open_memory().unwrap();
        let id = create_task(&conn, "Check valve", None, None, None).unwrap();
        let who = Who {
            actor: Some("operator"),
            surface: Some("board"),
        };
        let edit = |notes, now| {
            update_task_fields(
                &conn,
                &id,
                TaskFields {
                    notes,
                    now,
                    ..Default::default()
                },
                &who,
            )
            .unwrap()
        };
        edit(Some("first marker"), Some(true));
        edit(Some("first marker"), Some(true));
        edit(Some("second marker"), None);
        edit(None, Some(false));
        assert_eq!(
            get_task(&conn, &id).unwrap().unwrap().notes.as_deref(),
            Some("second marker")
        );
        edit(Some(""), None);
        let mut stmt = conn
            .prepare("SELECT * FROM task_event ORDER BY id")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        let mut changes = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            for i in 0..row.as_ref().column_count() {
                if let rusqlite::types::ValueRef::Text(text) = row.get_ref(i).unwrap() {
                    assert!(!String::from_utf8_lossy(text).contains("marker"));
                }
            }
            let kind: String = row.get("kind").unwrap();
            if kind != EVENT_CREATED {
                assert_eq!(row.get::<_, String>("actor").unwrap(), "operator");
                assert_eq!(row.get::<_, String>("surface").unwrap(), "board");
                assert!(!row.get::<_, String>("at").unwrap().is_empty());
                let from: Option<String> = row.get("from_status").unwrap();
                let to: String = row.get("to_status").unwrap();
                changes.push(format!("{kind} {} {to}", from.as_deref().unwrap_or("-")));
            }
        }
        assert_eq!(
            changes,
            [
                "notes - changed",
                "now false true",
                "notes - changed",
                "now true false",
                "notes - changed"
            ]
        );
    }

    #[test]
    fn failed_field_log_rolls_back_the_whole_edit_or_creation() {
        for kind in [EVENT_NOW, EVENT_SHAPE, EVENT_LANE] {
            let conn = db::open_memory().unwrap();
            let id = create_task(&conn, "Check valve", None, None, None).unwrap();
            conn.execute_batch(&format!(
                "CREATE TRIGGER no_event BEFORE INSERT ON task_event
                 WHEN NEW.kind = '{kind}' BEGIN SELECT RAISE(ABORT, 'closed'); END;",
            ))
            .unwrap();
            let fields = TaskFields {
                status: Some("working"),
                notes: Some("gasket"),
                now: Some(true),
                shape: Some("look-up".into()),
                lane: Some("mecha".into()),
            };
            assert!(update_task_fields(&conn, &id, fields.clone(), &Who::default()).is_err());
            assert!(create_task_with_fields(
                &conn,
                "Check tap",
                None,
                None,
                None,
                fields,
                &Who::default()
            )
            .is_err());
            let board = list_tasks(&conn, true).unwrap();
            assert_eq!(board.len(), 1);
            assert_eq!(board[0].status, "inbox");
            assert_eq!(board[0].notes, None);
            assert!(!board[0].now);
            assert_eq!(board[0].shape, None);
            assert_eq!(board[0].lane, None);
            assert_eq!(task_events(&conn, None).unwrap().len(), 1);
        }
    }

    #[test]
    fn shape_and_lane_only_write_and_log_changes() {
        let conn = db::open_memory().unwrap();
        let id = create_task(&conn, "Sort gaskets", None, None, None).unwrap();
        let who = Who {
            actor: Some("lamp"),
            surface: Some("crate"),
        };
        let edit = |shape: &str, lane: &str| {
            update_task_fields(
                &conn,
                &id,
                TaskFields {
                    shape: Some(shape.into()),
                    lane: Some(lane.into()),
                    ..Default::default()
                },
                &who,
            )
            .unwrap();
        };
        edit("unknown", "yours");
        let changes = conn.total_changes();
        edit("unknown", "yours");
        assert_eq!(conn.total_changes(), changes);
        edit("decide", "shared");
        let task = get_task(&conn, &id).unwrap().unwrap();
        assert_eq!(task.shape.as_deref(), Some("decide"));
        assert_eq!(task.lane.as_deref(), Some("shared"));
        assert_eq!(
            &log_of(&conn, &id)[1..],
            &[
                ("shape".into(), None, "unknown".into()),
                ("lane".into(), None, "yours".into()),
                ("shape".into(), Some("unknown".into()), "decide".into()),
                ("lane".into(), Some("yours".into()), "shared".into()),
            ]
        );
        for event in &task_events(&conn, Some(&id)).unwrap()[1..] {
            assert_eq!(event.actor.as_deref(), who.actor);
            assert_eq!(event.surface.as_deref(), who.surface);
        }
    }

    #[test]
    fn an_echoed_unknown_never_replaces_a_newer_builds_word() {
        let conn = db::open_memory().unwrap();
        let id = create_task(&conn, "Stack crates", None, None, None).unwrap();
        conn.execute(
            "UPDATE task_detail SET shape = 'weld', lane = 'crew' WHERE node_id = ?1",
            [&id],
        )
        .unwrap();
        // What the board shows for both, sent back as it was read, with
        // a real edit beside it.
        let task = get_task(&conn, &id).unwrap().unwrap();
        assert_eq!(task.shape.as_deref(), Some("unknown"));
        assert_eq!(task.lane.as_deref(), Some("unknown"));
        let events = task_events(&conn, Some(&id)).unwrap().len();
        update_task_fields(
            &conn,
            &id,
            TaskFields {
                notes: Some("gasket"),
                shape: task.shape.clone(),
                lane: task.lane.clone(),
                ..Default::default()
            },
            &Who::default(),
        )
        .unwrap();
        let stored: (String, String) = conn
            .query_row(
                "SELECT shape, lane FROM task_detail WHERE node_id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored, ("weld".into(), "crew".into()));
        // The note was saved and logged; neither word was.
        assert_eq!(task_events(&conn, Some(&id)).unwrap().len(), events + 1);
        // A real word still replaces it, with the stored word as `from`.
        update_task_fields(
            &conn,
            &id,
            TaskFields {
                lane: Some("yours".into()),
                ..Default::default()
            },
            &Who::default(),
        )
        .unwrap();
        // And `unknown` is not a lane anyone can choose.
        let other = create_task(&conn, "Count lamps", None, None, None).unwrap();
        for target in [&id, &other] {
            assert!(update_task_fields(
                &conn,
                target,
                TaskFields {
                    lane: Some("unknown".into()),
                    ..Default::default()
                },
                &Who::default(),
            )
            .is_err());
        }
    }

    #[test]
    fn invalid_shape_or_lane_refuses_the_whole_write() {
        let conn = db::open_memory().unwrap();
        let id = create_task(&conn, "Count lamps", None, None, None).unwrap();
        let changes = conn.total_changes();
        for (shape, lane, field) in [("crate", "mecha", "shape"), ("look-up", "crew", "lane")] {
            let fields = TaskFields {
                status: Some("done"),
                shape: Some(shape.into()),
                lane: Some(lane.into()),
                ..Default::default()
            };
            let err = update_task_fields(&conn, &id, fields.clone(), &Who::default()).unwrap_err();
            assert!(err.to_string().contains(field), "{err}");
            let err = create_task_with_fields(
                &conn,
                "Sort crates",
                None,
                None,
                None,
                fields,
                &Who::default(),
            )
            .unwrap_err();
            assert!(err.to_string().contains(field), "{err}");
            assert_eq!(conn.total_changes(), changes);
        }
    }

    #[test]
    fn future_task_event_words_load_as_unknown() {
        let conn = db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO task_event (task_id, kind, from_status, to_status) VALUES
            ('t', 'future', NULL, 'later'), ('t', 'status', NULL, 'later'),
            ('t', 'shape', 'lamp', 'crate'), ('t', 'lane', 'crate', 'lamp')",
        )
        .unwrap();
        let events = task_events(&conn, None).unwrap();
        assert_eq!(events[0].kind, EVENT_UNKNOWN);
        assert_eq!(events[1].kind, EVENT_STATUS);
        assert_eq!(events[1].to, EVENT_UNKNOWN);
        for (event, kind) in events[2..].iter().zip([EVENT_SHAPE, EVENT_LANE]) {
            assert_eq!(event.kind, kind);
            assert_eq!(event.from.as_deref(), Some(EVENT_UNKNOWN));
            assert_eq!(event.to, EVENT_UNKNOWN);
        }
    }

    /// Every writer of a board row's status is one this log covers. A new
    /// `INSERT INTO task_detail` or `SET status` on it, outside the writers
    /// counted here, is a move the log would never see. Every `.rs` file of
    /// every crate in the workspace is read, up to its test module.
    #[test]
    fn no_writer_of_a_board_status_sits_outside_the_log() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap();
        let mut files = Vec::new();
        for krate in ["mecha-graph-core", "mecha-graph", "mecha-graph-mcp"] {
            walk(&workspace.join(krate).join("src"), &mut files);
        }
        files.sort();
        assert!(files.len() > 30, "the walk found {} files", files.len());
        let sources: Vec<(String, String)> = files
            .iter()
            .map(|path| {
                let text = std::fs::read_to_string(path).unwrap();
                // A file's own tests write board rows by hand, on purpose.
                let code = text
                    .split("\n#[cfg(test)]\nmod ")
                    .next()
                    .unwrap()
                    .to_string();
                let name = path
                    .strip_prefix(workspace)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                (name, code)
            })
            .collect();
        let count = |needle: &str| -> Vec<(&str, usize)> {
            sources
                .iter()
                .map(|(name, src)| (name.as_str(), src.matches(needle).count()))
                .filter(|(_, n)| *n > 0)
                .collect()
        };
        assert_eq!(
            count("INTO task_detail"),
            vec![
                ("mecha-graph-core/src/extract.rs", 1),
                ("mecha-graph-core/src/gtd.rs", 1)
            ],
            "a new creator of board rows must call record_task_created"
        );
        assert_eq!(
            count("UPDATE task_detail SET status"),
            vec![("mecha-graph-core/src/gtd.rs", 1)],
            "a new writer of a task's status must go through set_task_status_by"
        );
        assert_eq!(
            count("UPDATE task_detail SET parent_id"),
            vec![("mecha-graph-core/src/gtd.rs", 3)],
            "filing, repair and merge each log the parent change"
        );
        // V036 and V037 spell these lists out, and an applied migration is
        // frozen: a new word needs a migration that recreates its triggers.
        let mut types = CONTAINER_TYPES.to_vec();
        types.sort();
        assert_eq!(types, ["area", "goal", "org", "project", "topic"]);
        assert_eq!(
            TASK_ENTITY_PREDICATES,
            ["about", "waiting_on", "assigned_to"]
        );
        assert_eq!(
            count("UPDATE task_detail SET parked_at"),
            vec![("mecha-graph-core/src/gtd.rs", 2)],
            "parking and returning each log the Someday change"
        );
        for field in ["notes", "now", "shape", "lane"] {
            assert_eq!(
                count(&format!("UPDATE task_detail SET {field}")),
                vec![("mecha-graph-core/src/gtd.rs", 1)],
                "a new writer of {field} must log the change"
            );
        }
        assert_eq!(
            count("record_task_created("),
            vec![
                ("mecha-graph-core/src/extract.rs", 1),
                ("mecha-graph-core/src/gtd.rs", 2)
            ],
            "each creator logs the creation once (gtd.rs also defines it)"
        );
    }
}

#[cfg(test)]
mod someday_tests {
    use super::*;
    use crate::{
        db::open_memory,
        graph::{self, Node},
        projects,
    };

    const HUMAN: Who<'static> = Who {
        actor: Some("owner"),
        surface: Some("board"),
    };
    const SWEEP: Who<'static> = Who {
        actor: Some("harness"),
        surface: Some("sweep"),
    };

    #[test]
    fn parking_and_return_are_visible_and_never_close_a_task() {
        let c = open_memory().unwrap();
        let t = create_task(&c, "Cut slats", None, None, None).unwrap();
        let row = || get_task(&c, &t).unwrap().unwrap();
        let before = row().last_activity_at;
        park_task(&c, &t, &before, &SWEEP).unwrap();
        assert!(list_tasks(&c, true).unwrap().is_empty());
        assert!(weekly_review(&c).unwrap().inbox_tasks.is_empty());
        let parked = task_board_with_parked(&c, false, None, None, None, true)
            .unwrap()
            .remove(0);
        assert_eq!(parked.status, "inbox");
        assert!(parked.parked_at.is_some());
        assert_eq!(parked.parked_by.as_deref(), Some("harness"));
        assert!(parked.completed_at.is_none());
        assert!(park_task(&c, &t, &before, &SWEEP).is_err());
        assert!(park_candidates(&c, 60, "2099-02-03").unwrap().is_empty());
        set_task_status_by(&c, &t, "inbox", &HUMAN).unwrap();
        assert!(row().parked_at.is_some());
        bring_back_task(&c, &t, &HUMAN).unwrap();
        bring_back_task(&c, &t, &HUMAN).unwrap();
        let active = row();
        assert!(active.parked_at.is_none() && active.parked_by.is_none());
        assert!(active.last_activity_at > parked.last_activity_at);
        assert_eq!(list_tasks(&c, false).unwrap().len(), 1);
        assert!(park_task(&c, &t, &before, &SWEEP).is_err());
        let log = task_events(&c, Some(&t)).unwrap();
        assert_eq!(log.len(), 3);
        assert_eq!(log[1].kind, "someday");
        assert_eq!(log[2].kind, "someday");
        assert_eq!(
            (log[1].from.as_deref(), log[1].to.as_str()),
            (Some("active"), "parked")
        );
        assert_eq!(
            (log[2].from.as_deref(), log[2].to.as_str()),
            (Some("parked"), "active")
        );
        assert_eq!(
            (log[1].actor.as_deref(), log[1].surface.as_deref()),
            (SWEEP.actor, SWEEP.surface)
        );
        assert_eq!(
            (log[2].actor.as_deref(), log[2].surface.as_deref()),
            (HUMAN.actor, HUMAN.surface)
        );
        park_task(&c, &t, &active.last_activity_at, &SWEEP).unwrap();
        let kept = row();
        for who in [SWEEP, Who::default()] {
            assert!(set_task_status_by(&c, &t, "working", &who).is_err());
        }
        assert_eq!(
            (row().status, row().parked_at),
            (kept.status, kept.parked_at)
        );
        set_task_status_by(&c, &t, "done", &HUMAN).unwrap();
        assert!(row().parked_at.is_none());
        assert!(row().completed_at.is_some());
        assert!(park_task(&c, &t, &row().last_activity_at, &SWEEP).is_err());
        let log = task_events(&c, Some(&t)).unwrap();
        assert_eq!(
            log.iter()
                .filter(|e| e.kind == "status" && e.to == "done")
                .count(),
            1
        );
        assert_eq!(log.last().unwrap().kind, "someday");
    }

    #[test]
    fn eligibility_excludes_future_dates_live_waits_flags_pins_and_recent_activity() {
        let c = open_memory().unwrap();
        let capture = || create_task(&c, "Fold strip", None, None, None).unwrap();
        let free = capture();
        let due = capture();
        let defer = capture();
        let waiting = capture();
        let now = capture();
        let pinned = capture();
        let done = capture();
        let dropped = capture();
        let past = capture();
        set_task_position(&c, &pinned, Some(0.0)).unwrap();
        update_task_schedule(&c, &due, Some(Some("2100-01-02")), None, None).unwrap();
        update_task_schedule(&c, &defer, None, Some(Some("2100-01-02")), None).unwrap();
        update_task_schedule(
            &c,
            &past,
            Some(Some("2099-12-31")),
            Some(Some("2100-01-01")),
            None,
        )
        .unwrap();
        graph::upsert_node(&c, &Node::new("p-cog", "person", "Tindle Hook")).unwrap();
        set_task_waiting_on(&c, &waiting, "Tindle Hook", "manual").unwrap();
        update_task_fields(
            &c,
            &now,
            TaskFields {
                now: Some(true),
                ..Default::default()
            },
            &HUMAN,
        )
        .unwrap();
        set_task_status(&c, &done, "done").unwrap();
        set_task_status(&c, &dropped, "dropped").unwrap();
        // Waiting on nobody named is still waiting.
        let unnamed = capture();
        set_task_status(&c, &unnamed, "waiting").unwrap();
        let log = task_events(&c, None).unwrap();
        let candidates = park_candidates(&c, 60, "2100-01-01T00:00:00Z").unwrap();
        assert_eq!(candidates.len(), 2);
        for id in [&free, &past] {
            let hit = candidates.iter().find(|r| r.node_id == *id).unwrap();
            assert_eq!(
                hit.last_activity_at,
                get_task(&c, id).unwrap().unwrap().last_activity_at
            );
        }
        assert_eq!(task_events(&c, None).unwrap(), log);
        assert!(park_candidates(&c, 60, &crate::ids::now())
            .unwrap()
            .is_empty());
        assert!(park_candidates(&c, 60, "no-day").is_err());
        set_task_waiting_on(&c, &waiting, "", "manual").unwrap();
        assert_eq!(park_candidates(&c, 60, "2100-01-01").unwrap().len(), 3);
    }

    #[test]
    fn a_wait_a_date_or_now_brings_a_parked_task_back() {
        let c = open_memory().unwrap();
        graph::upsert_node(&c, &Node::new("p-cog", "person", "Tindle Hook")).unwrap();
        type Edit = fn(&Connection, &str) -> Result<()>;
        let now = |c: &Connection, t: &str, on| {
            let fields = TaskFields {
                now: Some(on),
                ..Default::default()
            };
            update_task_fields(c, t, fields, &SWEEP)
        };
        let edits: [(Edit, bool); 5] = [
            (
                |c, t| set_task_waiting_on(c, t, "Tindle Hook", "manual").map(drop),
                true,
            ),
            (
                |c, t| update_task_schedule(c, t, Some(Some("2099-01-02")), None, None),
                true,
            ),
            (
                |c, t| update_task_schedule(c, t, None, Some(Some("2099-01-02")), None),
                true,
            ),
            (
                |c, t| set_task_waiting_on(c, t, "", "manual").map(drop),
                false,
            ),
            (
                |c, t| update_task_schedule(c, t, Some(None), None, Some(Some("desk"))),
                false,
            ),
        ];
        let parked = || {
            let t = create_task(&c, "Glaze tile", None, None, None).unwrap();
            let at = get_task(&c, &t).unwrap().unwrap().last_activity_at;
            park_task(&c, &t, &at, &SWEEP).unwrap();
            t
        };
        let returned = |t: &str| get_task(&c, t).unwrap().unwrap().parked_at.is_none();
        for (i, (edit, returns)) in edits.iter().enumerate() {
            let t = parked();
            edit(&c, &t).unwrap();
            assert_eq!(returned(&t), *returns, "edit {i}");
        }
        let t = parked();
        now(&c, &t, false).unwrap();
        assert!(!returned(&t));
        now(&c, &t, true).unwrap();
        assert!(returned(&t));
    }

    #[test]
    fn merging_is_not_the_owner_removing_a_label() {
        let c = open_memory().unwrap();
        for id in ["p", "q", "r"] {
            graph::upsert_node(&c, &Node::new(id, "topic", &format!("Pine disk {id}"))).unwrap();
        }
        // The task that goes away was under p; the one kept was under q.
        let gone = create_task(&c, "Count spokes", None, Some("p"), None).unwrap();
        let kept = create_task(&c, "Count teeth", None, Some("q"), None).unwrap();
        graph::merge_nodes_by(&c, &kept, &gone, &HUMAN).unwrap();
        check_automatic_project(&c, &kept, "p").unwrap();
        // A merged project carries its tasks; that removed no label either.
        graph::merge_nodes_by(&c, "r", "q", &HUMAN).unwrap();
        set_task_parent_id_by(&c, &kept, None, &SWEEP).unwrap();
        check_automatic_project(&c, &kept, "r").unwrap();
        // The owner's own removal still holds.
        set_task_project_by(&c, &kept, "p", &HUMAN).unwrap();
        set_task_project_by(&c, &kept, "", &HUMAN).unwrap();
        assert!(check_automatic_project(&c, &kept, "p").is_err());
    }

    #[test]
    fn a_waiting_task_is_never_parked_even_with_a_fresh_stamp() {
        let c = open_memory().unwrap();
        graph::upsert_node(&c, &Node::new("p-cog", "person", "Tindle Hook")).unwrap();
        let capture = || create_task(&c, "Glaze tile", None, None, None).unwrap();
        let (by_status, by_fact, free) = (capture(), capture(), capture());
        set_task_status(&c, &by_status, "waiting").unwrap();
        set_task_waiting_on(&c, &by_fact, "Tindle Hook", "manual").unwrap();
        // The link alone must hold it, whatever the status says.
        c.execute(
            "UPDATE task_detail SET status='next' WHERE node_id=?1",
            [&by_fact],
        )
        .unwrap();
        let park = |t: &str| {
            let at = get_task(&c, t).unwrap().unwrap().last_activity_at;
            park_task(&c, t, &at, &SWEEP).is_ok()
        };
        assert_eq!(
            [park(&by_status), park(&by_fact), park(&free)],
            [false, false, true]
        );
    }

    #[test]
    fn stale_guards_fail_after_fast_edits_and_log_failures_roll_back() {
        let c = open_memory().unwrap();
        let t = create_task(&c, "Polish spindle", None, None, None).unwrap();
        let row = || get_task(&c, &t).unwrap().unwrap();
        // A recorded event may be ahead of this machine's clock.
        c.execute("INSERT INTO task_event(task_id,kind,to_status,at) VALUES(?1,'ask_raised','recorded',datetime('now','+1 minute'))",[&t]).unwrap();
        let first = row().last_activity_at;
        update_task_schedule(&c, &t, Some(Some("2099-02-03")), None, None).unwrap();
        assert!(park_task(&c, &t, &first, &SWEEP).is_err());
        for value in ["one", "two"] {
            let old = row().last_activity_at;
            update_task_fields(
                &c,
                &t,
                TaskFields {
                    notes: Some(value),
                    ..Default::default()
                },
                &HUMAN,
            )
            .unwrap();
            assert!(park_task(&c, &t, &old, &SWEEP).is_err());
        }
        let old = row().last_activity_at;
        set_task_position(&c, &t, Some(1.0)).unwrap();
        assert!(park_task(&c, &t, &old, &SWEEP).is_err());
        let fail = "CREATE TRIGGER stop_park BEFORE INSERT ON task_event WHEN NEW.kind='someday'
                      BEGIN SELECT RAISE(ABORT,'stop'); END;";
        c.execute_batch(fail).unwrap();
        let current = row().last_activity_at;
        assert!(park_task(&c, &t, &current, &HUMAN).is_err());
        assert!(row().parked_at.is_none());
        c.execute_batch("DROP TRIGGER stop_park").unwrap();
        park_task(&c, &t, &current, &HUMAN).unwrap();
        c.execute_batch(fail).unwrap();
        assert!(bring_back_task(&c, &t, &HUMAN).is_err());
        assert!(set_task_status_by(&c, &t, "done", &HUMAN).is_err());
        assert_eq!(row().status, "inbox");
        assert!(row().parked_at.is_some());
    }

    #[test]
    fn owner_removals_follow_project_and_task_ids_through_merges() {
        let c = open_memory().unwrap();
        for id in ["a", "b", "c"] {
            graph::upsert_node(&c, &Node::new(id, "topic", &format!("Pine disk {id}"))).unwrap();
            projects::adopt(&c, id).unwrap();
        }
        let t = create_task(&c, "Count spokes", None, Some("a"), None).unwrap();
        set_task_project_by(&c, &t, "b", &HUMAN).unwrap();
        set_task_project_by(&c, &t, "", &HUMAN).unwrap();
        projects::rename(&c, "b", "Spare disk").unwrap();
        graph::merge_nodes_by(&c, "c", "a", &HUMAN).unwrap();
        let survivor = create_task(&c, "Count teeth", None, None, None).unwrap();
        graph::merge_nodes(&c, &survivor, &t).unwrap();
        let log = task_events(&c, None).unwrap();
        for who in [
            SWEEP,
            Who {
                actor: Some("model"),
                surface: Some("mcp"),
            },
            Who {
                actor: Some("run"),
                surface: Some("graph-cli"),
            },
            Who::default(),
        ] {
            for name in ["c", "Spare disk", "Pine disk b"] {
                assert!(set_task_project_by(&c, &survivor, name, &who).is_err());
            }
        }
        assert_eq!(task_events(&c, None).unwrap(), log);
        assert_eq!(get_task(&c, &survivor).unwrap().unwrap().project_id, None);
        set_task_project_by(&c, &survivor, "c", &HUMAN).unwrap();
        set_task_project_by(&c, &survivor, "c", &SWEEP).unwrap();
        assert_eq!(
            get_task(&c, &survivor)
                .unwrap()
                .unwrap()
                .project_id
                .as_deref(),
            Some("c")
        );
    }
}
