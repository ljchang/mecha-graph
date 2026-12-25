//! Owner listings belong to node ids. A graph type alone never lists a node.

use crate::{graph, gtd, ids, redact::in_savepoint, Error, Result};
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::HashSet;

pub const LAYOUTS: &[&str] = &["list", "checklist"];
const STATUSES: &[&str] = &["active", "paused", "done", "dropped", "archived"];

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Project {
    pub node_id: String,
    pub name: String,
    pub node_type: String,
    pub listed_at: String,
    pub rank: i64,
    pub layout: String,
    pub status: String,
    pub open_tasks: i64,
}

#[derive(Debug, Serialize)]
pub struct Match {
    pub node_id: String,
    pub name: String,
    pub node_type: String,
    pub listed: bool,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Creation {
    Created(Project),
    Existing { matches: Vec<Match> },
}

/// Include archived listings so restore and reorder share a stable set.
pub fn list(conn: &Connection) -> Result<Vec<Project>> {
    read(conn, None)
}

fn read(conn: &Connection, id: Option<&str>) -> Result<Vec<Project>> {
    let mut stmt = conn.prepare(
        "SELECT n.id, n.name, n.node_type, p.listed_at, p.rank, p.layout, p.status,
                (SELECT count(*) FROM task_detail t
                 WHERE t.parent_id=n.id AND t.status NOT IN ('done','dropped'))
         FROM project_detail p JOIN nodes n ON n.id=p.node_id
         WHERE p.listed_at IS NOT NULL AND (?1 IS NULL OR n.id=?1)
         ORDER BY p.rank, n.id",
    )?;
    let rows = stmt.query_map([id], |r| {
        Ok(Project {
            node_id: r.get(0)?,
            name: r.get(1)?,
            node_type: r.get(2)?,
            listed_at: r.get(3)?,
            rank: r.get(4)?,
            layout: gtd::read_task_word(r.get(5)?, LAYOUTS),
            status: gtd::read_task_word(r.get(6)?, STATUSES),
            open_tasks: r.get(7)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn get(conn: &Connection, id: &str) -> Result<Project> {
    read(conn, Some(id))?
        .pop()
        .ok_or_else(|| Error::Other(format!("{id} is not a listed project")))
}

pub(crate) fn listed(conn: &Connection, id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_detail WHERE node_id=?1 AND listed_at IS NOT NULL)",
        [id],
        |r| r.get(0),
    )?)
}

pub fn suggest(conn: &Connection, name: &str) -> Result<Vec<Match>> {
    matches(conn, name, false)
}

// Creation checks every exact hit, including a name on an ineligible node.
// Suggestions show only adoptable containers, with exact matches first.
fn matches(conn: &Connection, name: &str, exact: bool) -> Result<Vec<Match>> {
    let key = ids::canonicalize(name);
    if key.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "WITH hits AS (
           SELECT n.id, n.name, n.node_type, n.canonical_name,
                  n.canonical_name=?1 OR n.id IN (SELECT node_id FROM node_alias WHERE alias=?1)
                     OR n.id IN (SELECT node_id FROM node_identifier WHERE value=?1) AS exact
           FROM nodes n
         )
         SELECT h.id, h.name, h.node_type, p.listed_at IS NOT NULL
         FROM hits h LEFT JOIN project_detail p ON p.node_id=h.id
         WHERE (h.exact OR (NOT ?2 AND (instr(h.canonical_name, ?1)>0 OR
                  h.id IN (SELECT node_id FROM node_alias WHERE instr(alias, ?1)>0))))
           AND (?2 OR (h.node_type IN (SELECT value FROM json_each(?3))
                       AND h.id NOT IN (SELECT node_id FROM task_detail)))
         ORDER BY h.exact DESC, instr(h.canonical_name, ?1)=1 DESC, h.canonical_name, h.id
         LIMIT CASE WHEN ?2 THEN -1 ELSE 10 END",
    )?;
    let rows = stmt.query_map(
        params![key, exact, serde_json::to_string(gtd::CONTAINER_TYPES)?],
        |r| {
            Ok(Match {
                node_id: r.get(0)?,
                name: r.get(1)?,
                node_type: r.get(2)?,
                listed: r.get(3)?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn create(conn: &Connection, name: &str, insist: bool) -> Result<Creation> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::Other("a project needs a name".into()));
    }
    in_savepoint(conn, "create_project", || {
        if !insist {
            let matches = matches(conn, name, true)?;
            if !matches.is_empty() {
                return Ok(Creation::Existing { matches });
            }
        }
        let id = format!("project-{}", ids::new_uid());
        let mut node = graph::Node::new(&id, "project", name);
        node.source = "manual".into();
        graph::upsert_node(conn, &node)?;
        add(conn, &id).map(Creation::Created)
    })
}

pub fn adopt(conn: &Connection, id: &str) -> Result<Project> {
    in_savepoint(conn, "adopt_project", || {
        let node =
            graph::get_node(conn, id)?.ok_or_else(|| Error::Other(format!("no node {id}")))?;
        if !gtd::CONTAINER_TYPES.contains(&node.node_type.as_str()) || gtd::is_task(conn, id)? {
            return Err(Error::Other(format!("{id} is not a container")));
        }
        add(conn, id)
    })
}

fn add(conn: &Connection, id: &str) -> Result<Project> {
    // A repeated adoption must leave the owner's order and layout alone.
    conn.execute(
        "INSERT INTO project_detail(node_id, listed_at, rank)
         VALUES (?1, datetime('now'), (SELECT coalesce(max(rank),0)+1 FROM project_detail WHERE listed_at IS NOT NULL))
         ON CONFLICT(node_id) DO UPDATE SET listed_at=excluded.listed_at, rank=excluded.rank
         WHERE project_detail.listed_at IS NULL", [id],
    )?;
    get(conn, id)
}

pub fn rename(conn: &Connection, id: &str, name: &str) -> Result<Project> {
    in_savepoint(conn, "rename_project", || {
        get(conn, id)?;
        graph::rename_node(conn, id, name)?;
        get(conn, id)
    })
}

pub fn set_order(conn: &Connection, ids: &[String]) -> Result<Vec<Project>> {
    in_savepoint(conn, "project_order", || {
        let current = list(conn)?;
        let requested: HashSet<_> = ids.iter().collect();
        if ids.len() != current.len()
            || requested.len() != ids.len()
            || current.iter().any(|p| !requested.contains(&p.node_id))
        {
            return Err(Error::Other(
                "order must contain every listed project id exactly once".into(),
            ));
        }
        let mut stmt = conn.prepare("UPDATE project_detail SET rank=?2 WHERE node_id=?1")?;
        for (i, id) in ids.iter().enumerate() {
            stmt.execute(params![id, i + 1])?;
        }
        list(conn)
    })
}

pub fn set_layout(conn: &Connection, id: &str, layout: &str) -> Result<Project> {
    if !LAYOUTS.contains(&layout) {
        return Err(Error::Other(
            "project layout must be list or checklist".into(),
        ));
    }
    in_savepoint(conn, "project_layout", || {
        conn.execute(
            "UPDATE project_detail SET layout=?2 WHERE node_id=?1 AND listed_at IS NOT NULL",
            params![id, layout],
        )?;
        get(conn, id)
    })
}

pub fn set_archived(conn: &Connection, id: &str, archived: bool) -> Result<Project> {
    in_savepoint(conn, "project_archive", || {
        let status = if archived { "archived" } else { "active" };
        conn.execute(
            "UPDATE project_detail SET status=?2 WHERE node_id=?1 AND listed_at IS NOT NULL
                      AND (?3 OR status='archived')",
            params![id, status, archived],
        )?;
        get(conn, id)
    })
}

// Move all detail when possible. On a collision, preserve the kept node's
// legacy fields and take the better rank without changing its own layout.
pub(crate) fn merge(conn: &Connection, keep: &graph::Node, dup: &str) -> Result<()> {
    if listed(conn, dup)?
        && (!gtd::CONTAINER_TYPES.contains(&keep.node_type.as_str())
            || gtd::is_task(conn, &keep.id)?)
    {
        return Err(Error::Other(
            "a listed project can only merge into a container".into(),
        ));
    }
    conn.execute(
        "UPDATE OR IGNORE project_detail SET node_id=?1 WHERE node_id=?2",
        params![keep.id, dup],
    )?;
    conn.execute(
        "UPDATE project_detail AS k SET
            listed_at=coalesce(k.listed_at,d.listed_at),
            rank=CASE WHEN k.listed_at IS NULL THEN d.rank ELSE min(k.rank,d.rank) END,
            layout=CASE WHEN k.listed_at IS NULL THEN d.layout ELSE k.layout END,
            status=CASE WHEN k.listed_at IS NULL THEN d.status ELSE k.status END
         FROM project_detail d
         WHERE k.node_id=?1 AND d.node_id=?2 AND d.listed_at IS NOT NULL",
        params![keep.id, dup],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::open_memory,
        graph::{upsert_node, Node},
        gtd::Who,
    };

    fn node(conn: &Connection, id: &str, kind: &str) {
        upsert_node(conn, &Node::new(id, kind, &format!("Fennel wheel {id}"))).unwrap();
    }

    #[test]
    fn creation_checks_names_and_aliases_before_writing() {
        let c = open_memory().unwrap();
        node(&c, "pivot", "topic");
        node(&c, "knob", "artifact");
        graph::add_alias(&c, "pivot", "Sprocket garden", "manual").unwrap();
        for (name, id) in [
            ("  FENNEL wheel Pivot ", "pivot"),
            ("Sprocket garden", "pivot"),
            ("Fennel wheel knob", "knob"),
        ] {
            let Creation::Existing { matches } = create(&c, name, false).unwrap() else {
                panic!("duplicate")
            };
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].node_id, id);
            assert!(!matches[0].listed);
        }
        assert!(list(&c).unwrap().is_empty());
        assert_eq!(suggest(&c, "wheel").unwrap().len(), 1);
        assert_eq!(suggest(&c, "sprock").unwrap()[0].node_id, "pivot");
        assert!(adopt(&c, "knob").is_err());
        assert!(adopt(&c, "Sprocket garden").is_err());
        assert!(set_layout(&c, "pivot", "list").is_err());
        assert!(rename(&c, "pivot", "Gear seed").is_err());
        assert!(set_archived(&c, "pivot", true).is_err());
        let Creation::Created(p) = create(&c, "Fennel wheel pivot", true).unwrap() else {
            panic!()
        };
        assert_eq!(p.rank, 1);
        assert_eq!(suggest(&c, "Fennel wheel pivot").unwrap().len(), 2);
        rename(&c, &p.node_id, "Gear seed").unwrap();
        assert!(graph::load_aliases(&c, &p.node_id)
            .unwrap()
            .contains(&"fennel wheel pivot".to_string()));
    }

    #[test]
    fn order_is_a_permutation_of_the_whole_current_set_or_nothing() {
        let c = open_memory().unwrap();
        for (id, kind) in [("a", "area"), ("b", "goal"), ("c", "org")] {
            node(&c, id, kind);
            adopt(&c, id).unwrap();
        }
        set_archived(&c, "c", true).unwrap();
        let before = list(&c).unwrap();
        for ids in [
            vec!["b", "a"],
            vec!["b", "b", "c"],
            vec!["b", "a", "gone"],
            vec!["b", "a", "c", "x"],
        ] {
            assert!(set_order(&c, &ids.into_iter().map(String::from).collect::<Vec<_>>()).is_err());
            assert_eq!(list(&c).unwrap(), before);
        }
        let ids = ["c", "a", "b"].map(String::from);
        c.execute_batch(
            "CREATE TRIGGER stop_order BEFORE UPDATE OF rank ON project_detail WHEN OLD.node_id='a'
            BEGIN SELECT RAISE(ABORT,'stop'); END;",
        )
        .unwrap();
        assert!(set_order(&c, &ids).is_err());
        assert_eq!(list(&c).unwrap(), before);
        c.execute_batch("DROP TRIGGER stop_order").unwrap();
        let ordered = set_order(&c, &ids).unwrap();
        assert_eq!(
            ordered
                .iter()
                .map(|p| (&p.node_id, p.rank))
                .collect::<Vec<_>>(),
            vec![(&ids[0], 1), (&ids[1], 2), (&ids[2], 3)]
        );
    }

    #[test]
    fn archive_and_layout_preserve_the_board_and_history() {
        let c = open_memory().unwrap();
        node(&c, "loom", "goal");
        let t = gtd::create_task(&c, "Pin swatch", None, Some("loom"), None).unwrap();
        let closed = gtd::create_task(&c, "Set shuttle", None, Some("loom"), None).unwrap();
        gtd::set_task_status(&c, &closed, "done").unwrap();
        let board = || gtd::get_task(&c, &t).unwrap().unwrap();
        assert!(!board().project_listed);
        assert_eq!((board().project_rank, board().project_layout), (None, None));
        let log = gtd::task_events(&c, None).unwrap();
        let p = adopt(&c, "loom").unwrap();
        assert_eq!((p.open_tasks, p.layout.as_str()), (1, "list"));
        assert!(set_layout(&c, "loom", "other").is_err());
        let checklist = set_layout(&c, "loom", "checklist").unwrap();
        assert_eq!(set_archived(&c, "loom", true).unwrap().status, "archived");
        assert_eq!(adopt(&c, "loom").unwrap().status, "archived");
        assert_eq!(gtd::tasks_under(&c, "loom").unwrap(), 2);
        assert!(board().project_listed);
        assert_eq!(board().project_rank, Some(1));
        assert_eq!(board().project_layout.as_deref(), Some("checklist"));
        assert_eq!(board().shape, None);
        assert_eq!(set_archived(&c, "loom", false).unwrap(), checklist);
        assert_eq!(gtd::task_events(&c, None).unwrap(), log);
        c.execute(
            "UPDATE project_detail SET layout='future',status='future'",
            [],
        )
        .unwrap();
        assert_eq!(board().project_layout.as_deref(), Some("unknown"));
        let p = get(&c, "loom").unwrap();
        assert_eq!(
            (p.layout.as_str(), p.status.as_str()),
            ("unknown", "unknown")
        );
    }

    #[test]
    fn merge_and_retype_preserve_the_listing_and_each_child() {
        let c = open_memory().unwrap();
        for (id, kind) in [
            ("top", "goal"),
            ("dup", "org"),
            ("keep", "area"),
            ("bad", "place"),
        ] {
            node(&c, id, kind);
        }
        adopt(&c, "top").unwrap();
        adopt(&c, "dup").unwrap();
        set_layout(&c, "dup", "checklist").unwrap();
        let archived = set_archived(&c, "dup", true).unwrap();
        c.execute(
            "INSERT INTO project_detail(node_id,outcome) VALUES ('keep','round')",
            [],
        )
        .unwrap();
        for id in ["dup", "keep", "top"] {
            gtd::create_task(&c, "Sort jigs", None, Some(id), None).unwrap();
        }
        graph::merge_nodes(&c, "keep", "dup").unwrap();
        let p = get(&c, "keep").unwrap();
        assert_eq!(p.listed_at, archived.listed_at);
        assert_eq!(
            (p.rank, p.layout.as_str(), p.status.as_str(), p.open_tasks),
            (2, "checklist", "archived", 2)
        );
        graph::merge_nodes(&c, "keep", "top").unwrap();
        graph::retype_node(&c, "keep", "topic").unwrap();
        assert!(graph::merge_nodes(&c, "bad", "keep").is_err());
        assert!(graph::retype_node(&c, "keep", "artifact").is_err());
        let p = list(&c).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(
            (p[0].rank, p[0].open_tasks, p[0].node_type.as_str()),
            (1, 3, "topic")
        );
        assert_eq!(
            c.query_row(
                "SELECT outcome FROM project_detail WHERE node_id='keep'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "round"
        );
        node(&c, "bare", "project");
        graph::merge_nodes(&c, "bare", "keep").unwrap();
        assert_eq!(get(&c, "bare").unwrap().open_tasks, 3);
        node(&c, "empty", "area");
        adopt(&c, "empty").unwrap();
        assert!(graph::retype_node(&c, "empty", "place").is_err());
    }

    #[test]
    fn every_parent_change_logs_one_action_with_ids_and_caller() {
        let c = open_memory().unwrap();
        for (id, kind) in [("p", "project"), ("q", "area"), ("z", "place")] {
            node(&c, id, kind);
        }
        let run = Who {
            actor: Some("run"),
            surface: Some("web"),
        };
        let owner = Who {
            actor: Some("owner"),
            surface: Some("graph-cli"),
        };
        let t = gtd::create_task_by(&c, "Test spindle", None, Some("p"), None, &run).unwrap();
        gtd::set_task_project_by(&c, &t, "q", &owner).unwrap();
        gtd::set_task_project_by(&c, &t, "q", &owner).unwrap();
        gtd::set_task_project_by(&c, &t, "", &owner).unwrap();
        gtd::set_task_project_by(&c, &t, "", &owner).unwrap();
        gtd::set_task_project_by(&c, &t, "q", &run).unwrap();
        graph::merge_nodes_by(&c, "p", "q", &owner).unwrap();
        graph::merge_nodes_by(&c, "z", "p", &owner).unwrap();
        c.execute("UPDATE task_detail SET parent_id='z'", [])
            .unwrap();
        gtd::repair_unfit_parents_with(&c, false, true).unwrap();
        gtd::repair_unfit_parents_with(&c, true, true).unwrap();
        node(&c, "r", "org");
        gtd::set_task_parent_id(&c, &t, Some("r")).unwrap();
        gtd::set_task_status(&c, &t, "done").unwrap();
        graph::retype_node_by(&c, &t, "topic", &owner).unwrap();
        let lines = gtd::task_events(&c, Some(&t)).unwrap();
        assert!(!serde_json::to_string(&lines).unwrap().contains("Fennel"));
        let changes: Vec<_> = lines
            .iter()
            .filter(|e| e.kind == "project")
            .map(|e| {
                (
                    e.to.as_str(),
                    e.from_project_id.as_deref(),
                    e.to_project_id.as_deref(),
                    e.actor.as_deref().unwrap(),
                    e.surface.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            changes,
            vec![
                ("applied", None, Some("p"), "run", Some("web")),
                ("changed", Some("p"), Some("q"), "owner", Some("graph-cli")),
                ("cleared", Some("q"), None, "owner", Some("graph-cli")),
                ("applied", None, Some("q"), "run", Some("web")),
                ("changed", Some("q"), Some("p"), "owner", Some("graph-cli")),
                ("cleared", Some("p"), None, "owner", Some("graph-cli")),
                (
                    "cleared",
                    Some("z"),
                    None,
                    "harness",
                    Some("repair-parents")
                ),
                ("applied", None, Some("r"), "unknown", None),
                ("cleared", Some("r"), None, "owner", Some("graph-cli")),
            ]
        );
        c.execute("INSERT INTO task_event(task_id,kind,to_status,actor) VALUES (?1,'project','future','future')",[&t]).unwrap();
        let event = gtd::task_events(&c, Some(&t)).unwrap().pop().unwrap();
        assert_eq!(
            (event.to.as_str(), event.actor.as_deref()),
            ("unknown", Some("unknown"))
        );
    }

    #[test]
    fn merging_two_tasks_clears_only_the_retired_filing() {
        let c = open_memory().unwrap();
        node(&c, "wheel", "area");
        adopt(&c, "wheel").unwrap();
        let capture = || gtd::create_task(&c, "Fit spoke", None, Some("wheel"), None).unwrap();
        let keep = capture();
        let dup = capture();
        let owner = Who {
            actor: Some("owner"),
            surface: Some("graph-cli"),
        };
        let before = gtd::task_events(&c, None).unwrap();
        graph::merge_nodes_by(&c, &keep, &dup, &owner).unwrap();
        let after = gtd::task_events(&c, None).unwrap();
        assert_eq!(&after[..before.len()], before);
        assert_eq!(after.len(), before.len() + 1);
        let event = after.last().unwrap();
        assert_eq!(event.task_id, dup);
        assert_eq!(event.from_project_id.as_deref(), Some("wheel"));
        assert_eq!(event.to, "cleared");
        assert_eq!(event.actor.as_deref(), Some("owner"));
        assert_eq!(get(&c, "wheel").unwrap().open_tasks, 1);
    }

    #[test]
    fn log_failure_rolls_back_parent_and_listing_changes() {
        let c = open_memory().unwrap();
        node(&c, "a", "org");
        node(&c, "b", "area");
        adopt(&c, "a").unwrap();
        let t = gtd::create_task(&c, "Fit shim", None, Some("a"), None).unwrap();
        c.execute_batch(
            "CREATE TRIGGER stop_log BEFORE INSERT ON task_event WHEN NEW.kind='project'
            BEGIN SELECT RAISE(ABORT,'stop'); END;",
        )
        .unwrap();
        assert!(gtd::create_task(&c, "Fit nut", None, Some("a"), None).is_err());
        assert!(gtd::set_task_project(&c, &t, "b").is_err());
        assert!(graph::merge_nodes(&c, "b", "a").is_err());
        assert_eq!(gtd::list_tasks(&c, true).unwrap().len(), 1);
        assert_eq!(get(&c, "a").unwrap().open_tasks, 1);
        assert_eq!(gtd::task_events(&c, None).unwrap().len(), 2);
    }
}
