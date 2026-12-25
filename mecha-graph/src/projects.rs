use mecha_graph_core::{projects::*, rusqlite::Connection, Result};

#[derive(clap::Subcommand)]
pub enum Action {
    /// Show projects in activity order around pinned positions
    List,
    /// Find existing containers by name
    Suggest { name: String },
    /// Create a listed project or return matching nodes
    Create {
        name: String,
        /// Create another node even if the name already exists
        #[arg(long)]
        insist: bool,
    },
    /// List an existing container without changing its type
    Adopt { id: String },
    /// Change the graph name, retaining the old name as an alias
    Rename { id: String, name: String },
    /// Pin one project at a one-based position
    Pin { id: String, position: usize },
    /// Return a project to activity order
    Unpin { id: String },
    /// Choose how this project's tasks appear
    SetLayout {
        id: String,
        #[arg(value_parser = clap::builder::PossibleValuesParser::new(LAYOUTS.iter().copied()))]
        layout: String,
    },
    /// Archive a project with its tasks in place
    Archive { id: String },
    /// Return an archived project to active use
    Restore { id: String },
}

pub fn run(conn: &Connection, action: Option<Action>, json: bool) -> Result<()> {
    let project = match action.unwrap_or(Action::List) {
        Action::List => return show_projects(&list(conn)?, json),
        Action::Pin { id, position } => pin(conn, &id, position)?,
        Action::Unpin { id } => unpin(conn, &id)?,
        Action::Suggest { name } => {
            let rows = suggest(conn, &name)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                show_matches(&rows);
            }
            return Ok(());
        }
        Action::Create { name, insist } => match create(conn, &name, insist)? {
            Creation::Created(row) => row,
            Creation::Existing { matches } => {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&Creation::Existing { matches })?
                    );
                } else {
                    println!(
                        "Name already in use. Adopt a container by id or create with --insist."
                    );
                    show_matches(&matches);
                }
                return Ok(());
            }
        },
        Action::Adopt { id } => adopt(conn, &id)?,
        Action::Rename { id, name } => rename(conn, &id, &name)?,
        Action::SetLayout { id, layout } => set_layout(conn, &id, &layout)?,
        Action::Archive { id } => set_archived(conn, &id, true)?,
        Action::Restore { id } => set_archived(conn, &id, false)?,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&project)?);
    } else {
        show_project(&project);
    }
    Ok(())
}

fn show_matches(rows: &[Match]) {
    for m in rows {
        let listed = if m.listed { "  listed" } else { "" };
        println!("{}  {}  {}{listed}", m.node_id, m.node_type, m.name);
    }
}

fn show_project(p: &Project) {
    println!(
        "{}{}  {}  {}  {}  {} open  {}",
        p.position,
        if p.rank.is_some() { " (pinned)" } else { "" },
        p.name,
        p.status,
        p.layout,
        p.open_tasks,
        p.node_id
    );
}

fn show_projects(rows: &[Project], json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(rows)?);
    } else {
        for p in rows {
            show_project(p);
        }
    }
    Ok(())
}
