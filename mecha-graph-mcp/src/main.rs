//! mecha-graph-mcp: the portability layer (§9.1). Thirteen tools, stdio transport —
//! one server → every harness, zero per-harness code.
//!
//! Tools return a versioned envelope ({v, items[], truncated, budget}), not
//! prose. Agent fact proposals always go through fact_candidate.

use mecha_graph_core::rusqlite::Connection;
use mecha_graph_core::trust::{with_evidence_status, Quotes};
use mecha_graph_core::{context, db, embed, episode, fact, graph, gtd, rollup, router};
use serde_json::{json, Value};
use std::io::{BufRead, Write};

const WORK_EVENT: &str = "mecha-factory.ai/work-event";
const PROTOCOL_VERSION: &str = "2024-11-05";

fn main() {
    let db_path = db::default_db_path();
    let conn = match db::open(&db_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mecha-graph-mcp: cannot open {}: {e}", db_path.display());
            std::process::exit(1);
        }
    };
    let embedder = embed::Embedder::default();

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();

    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        // Notifications (no id) need no response.
        let Some(id) = id else { continue };

        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "mecha-graph-mcp", "version": env!("CARGO_PKG_VERSION") }
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" => handle_tool_call(&conn, &embedder, &params),
            _ => Err(format!("method not found: {method}")),
        };

        let response = match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err(e) => json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32603, "message": e }
            }),
        };
        let mut out = stdout.lock();
        let _ = writeln!(out, "{response}");
        let _ = out.flush();
    }
}

const FACT_EVIDENCE: &str = "For each fact, `evidence_tier` measures independent support in the graph \
    (unverified, repeated, confirmed), `quote` shows the cited passage without proving the claim true, \
    and `evidence_off` means the tier could not be computed, so `unverified` means unknown. \
    `evidence_tier` says how much support exists, not whether the fact was accepted; an unreviewed fact stays unreviewed whatever its evidence tier.";

fn tool_definitions() -> Value {
    json!([
        {
            "name": "kg_search",
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "description": format!("Search the personal knowledge graph. Routes the query (entity detection → filter → rank) and returns a token-bounded context pack. `#tag` tokens in the query filter to episodes the user hand-tagged with ALL of those tags (e.g. '#recommendation restaurants'); a tag-only query lists that tag's episodes newest-first. If `ambiguous` is non-empty, ask the user which entity they meant instead of guessing. If `flags` is non-empty (contradiction | denial | staleness, ≤2), the pack itself is warning you about what it serves — weigh the flagged facts accordingly and surface the issue to the user when it changes the answer. If `vector_search_off` is present, the pack was ranked by keywords alone because the stored embeddings do not match the configured model: a thin or empty result may be a retrieval gap rather than an absence, so say so when it matters. {FACT_EVIDENCE}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Natural-language query; may include #tag filter tokens" },
                    "k": { "type": "integer", "description": "Max results (default 10)" },
                    "as_of": { "type": "string", "description": "Bi-temporal date YYYY-MM-DD: facts true at this time" },
                    "types": { "type": "array", "items": { "type": "string" }, "description": "Restrict item kinds: episode|fact" },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "Filter to episodes carrying all of these user-applied tags (same as #tag in the query)" },
                    "include_private": { "type": "boolean", "description": "Include private-tier facts and episodes (default false)" },
                    "probe": { "type": "boolean", "description": "This read is instrumentation, not interest. It is still logged, but it does not bump the demand signal that ranks probe targets — set it when reading ABOUT an entity on the graph's own behalf (a gossip probe, a sweep), or the reader elects its own next target." },
                    "scope": { "type": "string", "enum": ["both", "facts_only", "evidence_only"], "description": "Retrieval scope (default both). facts_only serves only distilled beliefs (facts, rollups); evidence_only serves only raw episodes. The pack echoes any non-default scope." },
                    "since": { "type": "string", "description": "Only evidence on/after this date, YYYY-MM-DD. Two readers being compared must be given the SAME window, or a difference between them is the world having changed rather than the sources disagreeing." },
                    "until": { "type": "string", "description": "Only evidence before this date, YYYY-MM-DD." },
                    "sources": { "type": "array", "items": { "type": "string" }, "description": "Restrict to these EPISODE sources — note that facts are not source-filtered (a fact has no single source), so with the default scope two differently-sourced reads still share the whole distilled layer; pair `sources` with scope=evidence_only when the point is that two readers see different things. Restrict to (e.g. calendar.event, bee.conversation, slack.thread). Independent observations of the same world, so two readers given different sources can genuinely disagree — unlike the scope split, which compares a distillation with its own origin. Unknown names are an error, never a silent empty result. The pack echoes what it was restricted to." }
                },
                "required": ["query"]
            }
        },
        {
            "name": "kg_entity",
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "description": format!("Resolve a name/alias/email to an entity and return its current facts, per-channel interaction recency, scope context, recent episodes, `sources` — which episode sources cover this entity, how many episodes each holds and over what span — and `tasks`, this entity's board split into `open` and `closed`. Multiple matches are returned for disambiguation. Facts carry a `polarity`: 'negative' is a recorded denial — this was already asked and answered no, so treat it as settled and do not propose it again. Each task's `about` links carry `name`, `unreviewed` and `evidence_tier`. Flag title-scan guesses (`unreviewed: true`) and check evidence separately. Direct MCP links start unverified. {FACT_EVIDENCE}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name_or_id": { "type": "string" }
                },
                "required": ["name_or_id"]
            }
        },
        {
            "name": "kg_verify",
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "description": format!("Check what the graph BELIEVES against what its evidence actually says — deterministic dereference, no model in the loop. Give a `node` (name/alias/id) for every live claim about it, or a `fact` uid for one. Each verdict is one of: supported (a cited episode literally contains the claim), rederived (a computed claim recomputed from current data and still holds), refuted (a computed claim whose basis has collapsed), contradicted (two live values where one is allowed), denied (a live negation contests it), stale (past its predicate's half-life), residue (evidence exists but does not literally match — PARAPHRASE OR ERROR, needs a reader, NOT a refutation), unrooted (cites nothing), unverifiable (cited evidence is gone), missing. Use it before trusting a fact you are about to act on, and before proposing a correction. Note the division of labour: `residue` is the graph handing the question to you, not an answer. {FACT_EVIDENCE}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "node": { "type": "string", "description": "Entity name, alias or id — verifies every live claim about it" },
                    "fact": { "type": "string", "description": "A single fact uid" },
                    "limit": { "type": "integer", "description": "Max claims for a node (default 20); findings are returned first" }
                }
            }
        },
        {
            "name": "kg_pending",
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "description": "List fact candidates awaiting review, narrowed to ONE class. The queue is not one problem: clustered by (proposer, predicate) it splits into classes with very different histories — some run 78% accepted, others 2% — so work a class, never the top of the undifferentiated list. Returns each candidate's id, statement, predicate, confidence and the episode it was extracted from. Oldest first: a candidate that has waited longest has had the most chance for corroborating evidence to arrive since. Read-only — deciding a candidate is a separate, human-gated act.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "proposed_by": { "type": "string", "description": "Proposer, e.g. 'llm', 'bee:suggested', 'llm:commitment'" },
                    "predicate": { "type": "string", "description": "Predicate, e.g. 'related_to', 'has_role'" },
                    "limit": { "type": "integer", "description": "Max candidates (default 20)" },
                    "entity": { "type": "string", "description": "Name/alias/id of an entity — returns pending candidates MENTIONING it, across every class. Use this when you already hold deep context on one entity (a gossip probe, a long thread) and want to spend it on the queue: adjudicating what is already pending drains the queue, where proposing new claims grows it. Mutually exclusive with the class pair; matching is over the entity's alias set, so it finds candidates staged before an alias was learned." },
                    "unjudged_by": { "type": "string", "description": "Skip candidates this mechanism already filed a verdict on (e.g. 'corroboration') — batch runs extend coverage instead of re-judging the same oldest N" },
                    "include_evidence": { "type": "boolean", "description": "Include each candidate's origin episode (source, occurred_at, body clipped to 4000 chars) — for verification mechanisms that judge the claim against what it was extracted from" }
                },
                "anyOf": [
                    { "required": ["entity"] },
                    { "required": ["proposed_by", "predicate"] }
                ]
            }
        },
        {
            "name": "kg_shadow_queue",
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "description": format!("The surfaced-verdict queue (review-on-use): live UNREVIEWED (shadow) facts that are about to matter — each with the reasons it surfaced (contradicts a reviewed fact / was served in a context pack N times / spot-check of a sampled class). Shadow facts are already retrievable, rank-discounted and labeled 'unreviewed'; this queue is what a human should look at next. Read-only, and deliberately so: show the owner what surfaced, but the verdict itself (confirm/refute) is a human act on a human surface — `mecha-graph shadow --confirm/--refute` or the TUI. {FACT_EVIDENCE}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "description": "Max facts surfaced (default 10)" }
                }
            }
        },
        {
            "name": "kg_verdict",
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false },
            "description": "Record what a dialogue concluded about a pending candidate. This is NOT a decision — the candidate stays pending and a human still decides. It is an opinion filed beside the candidate so it can be scored against that decision later, which is the only way a mechanism earns its way up the autonomy ladder. Give the candidate_id, the mechanism that produced it (corroboration|persistence|resolution), the verdict, and a one-line basis naming what was found.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "candidate_id": { "type": "integer" },
                    "mechanism": { "type": "string" },
                    "verdict": { "type": "string" },
                    "basis": { "type": "string" },
                    "model": { "type": "string", "description": "Model that produced it — a local 35B and a frontier model are not the same evidence" }
                },
                "required": ["candidate_id", "mechanism", "verdict"]
            }
        },
        {
            "name": "kg_timeline",
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "description": format!("Bi-temporal history for an entity, including superseded facts and episode timeline. Set `include_private` to true to include private facts and episodes (default false). {FACT_EVIDENCE}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "entity": { "type": "string" },
                    "include_private": { "type": "boolean", "description": "Include private-tier facts and episodes (default false)" },
                    "from": { "type": "string", "description": "YYYY-MM-DD" },
                    "to": { "type": "string", "description": "YYYY-MM-DD" }
                },
                "required": ["entity"]
            }
        },
        {
            "name": "kg_notes",
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "description": "The owner's own captured notes (source='note' episodes), newest first. A listing, not a search: what was recently written down, for surfaces that show a notebook. Each row carries `source_id`: re-upserting an episode under source='note' with that id UPDATES the note in place, which is how a notebook offers an edit rather than a second copy.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "description": "max rows (default 20)" }
                }
            }
        },
        {
            "name": "kg_upsert",
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false },
            "description": "Write back something learned. kind='fact' always stages a candidate with agent provenance and returns its candidate_id, at any confidence; kind='alias' records a user's answer to a disambiguation; kind='episode' records evidence (e.g. a distilled session summary) — it lands as a source-owned episode whose extracted beliefs still go through the review queue. Re-upserting the same source+source_id updates the episode instead of duplicating it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["fact", "alias", "episode"], "description": "fact (default), alias, or episode" },
                    "subject": { "type": "string" },
                    "predicate": { "type": "string" },
                    "object": { "type": "string" },
                    "object_value": { "type": "string" },
                    "statement": { "type": "string", "description": "Natural-language sentence form of the fact" },
                    "valid_from": { "type": "string", "description": "When this became true, as YYYY-MM-DD (an RFC 3339 instant is accepted and keeps its date half). Anything else is refused rather than stored: this column is compared as a date, so prose sorts as one and silently answers the wrong side of every as_of query. Omit it when you do not know — absent is honest, a guess is not." },
                    "confidence": { "type": "number", "description": "kind=fact: your estimate, stored on the candidate for review. It never causes acceptance, whatever its value." },
                    "alias": { "type": "string", "description": "kind=alias: the alias text" },
                    "node_id": { "type": "string", "description": "kind=alias: the node it belongs to (an id, not a name)" },
                    "remove": { "type": "boolean", "description": "kind=alias: remove the alias instead of adding it — the repair for a name that belonged to somebody else. Only on the user's explicit instruction; removing an alias changes where every future mention of that name lands." },
                    "body": { "type": "string", "description": "kind=episode: the episode text" },
                    "source_id": { "type": "string", "description": "kind=episode: stable id within the source (e.g. a session id) — the idempotence key" },
                    "source_ref": { "type": "string", "description": "kind=episode: pointer back to the raw record (e.g. a transcript path)" },
                    "occurred_at": { "type": "string", "description": "kind=episode: when it happened, 'YYYY-MM-DD HH:MM:SS' (default now)" },
                    "occurred_end": { "type": "string", "description": "kind=episode: end of the span, if any" },
                    "sensitivity": { "type": "string", "enum": ["public", "personal", "private", "secret"], "description": "kind=episode: §10 tier (default personal)" },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "kind=episode: user-vocabulary tags to annotate with" },
                    "meta": { "type": "object", "description": "kind=episode: freeform provenance metadata stored on the episode row (e.g. a taint snapshot). A `corrections` array is processed immediately (D3): [{fact_uid?, wrong?, right?, about?}] — fact_uid (from the pack) is preferred; `wrong` text matches a live fact's statement, narrowed by `about`; `right` stages the replacement, its absence writes a negation. The wrong fact is superseded, its producing class demoted, and its class peers queued for re-audit." },
                    "source": { "type": "string", "description": "e.g. agent:hermes, agent:claude-code" }
                },
                "required": ["source"]
            }
        },
        {
            "name": "kg_related",
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "description": format!("Bounded graph neighborhood around a node: 1-2 hops over current facts. {FACT_EVIDENCE}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Node id or resolvable name" },
                    "hops": { "type": "integer", "description": "1 or 2 (default 1)" },
                    "types": { "type": "array", "items": { "type": "string" } },
                    "limit": { "type": "integer", "description": "Max nodes (default 25)" }
                },
                "required": ["id"]
            }
        },
        {
            "name": "kg_task_list",
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "description": "The GTD board: every open task, actionable statuses first (working, next, inbox, scheduled, waiting), then by due date. Each task carries its status, notes, now flag, shape, lane, due/defer dates, parent project (`project` is its name, `project_id` its node id — cite the id), who it is waiting on, the entities it is `about` (each with `name`, `unreviewed` and `evidence_tier`. Flag title-scan guesses with `unreviewed: true`. Direct MCP links start unverified even with `unreviewed: false`), and — when it was captured from something — a `captured_from` pointer at the original (the email that asked, the request, the conversation); plus when it was added (`created_at`) and the owner's manual place in their list (`position`, lower first; null until they place it — it is theirs to set, not a field you can change). Read `project_listed` to see whether the owner listed the parent. Listed parents supply `project_position` (lower first), `project_layout` and an optional pin `project_rank`. Someday tasks are hidden unless include_parked is true. Use it to answer 'what should I do next', to check whether something is already tracked before creating it, and to find overdue items (due_at earlier than today). include_closed adds done/dropped history. `entity` narrows to one person, project or topic — pair it with include_closed to answer 'everything, open and finished, involving X'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_closed": { "type": "boolean", "description": "Also return done/dropped tasks (default false)" },
                    "include_parked": { "type": "boolean", "description": "Include Someday tasks (default false)" },
                    "statuses": { "type": "array", "items": { "type": "string", "enum": gtd::TASK_STATUSES }, "description": "An empty array applies no status filter. Closed tasks still require include_closed." },
                    "now": { "type": ["boolean", "null"], "description": "Only tasks with this now flag. Omit or pass null for either." },
                    "entity": { "type": "string", "description": "Only tasks associated with this person, project or topic, by name or node id. Unions three associations: `about` (what the task concerns — survives completion), `waiting_on` (who currently holds the ball — cleared when the task closes) and `assigned_to`, plus tasks whose parent project IS this node. An unknown name is an error, not an empty list." }
                }
            }
        },
        {
            "name": "kg_task_create",
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false },
            "description": "Capture a task. Defaults to 'inbox'. Direct write, no review queue: a task the user asked for is an instruction, not an inference about the world (same rule that lets kind=alias land directly in kg_upsert). Check kg_task_list first so the board does not collect duplicates. `project` names the parent — any container node (project, goal, area, topic, org…) by name or node id (the `project_id` a task row carries): an unknown name is an error, not an implicit node; a name matching several nodes is refused with their ids; and a task, person, agent, place, event, event_series, document or artifact is never a parent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The task, phrased as an action" },
                    "status": { "type": "string", "enum": gtd::TASK_STATUSES, "description": "working means the owner is working on this task" },
                    "shape": { "type": "string", "enum": gtd::TASK_SHAPES, "description": "What kind of work the task was read as. Omit it unless a reading of this task was actually made: an absent shape means not read yet, and `unknown` means it was read and fits no other word." },
                    "lane": { "type": "string", "enum": gtd::TASK_LANES, "description": "Whose work the task is: the owner's (`yours`), mecha's, or shared. Omit it to leave the task without one; it is the owner's to set." },
                    "notes": { "type": ["string", "null"], "description": "The owner's own text. Omit or pass null for no notes. Starts no work." },
                    "now": { "type": ["boolean", "null"], "description": "The owner's now flag. Defaults to false if omitted or null." },
                    "due": { "type": "string", "description": "YYYY-MM-DD, 'today', 'tomorrow', or '+Nd'" },
                    "project": { "type": "string", "description": "Parent, by name or node id — must resolve to exactly one existing node of a container type (project, goal, area, topic, org…); never a task, person, agent, place, event, event_series, document or artifact" },
                    "context": { "type": "string", "description": "GTD context tag, e.g. '@email', '@lab'" },
                    "about": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "People, projects or topics this task concerns, by name. A PERMANENT association: it survives completion, which is what makes a finished task still findable under the person it was for. Use it for 'who/what is this task about'; use waiting_on (on kg_task_update) for 'who owes me this right now', which is cleared when the task closes. Each name must already resolve to a node — an unknown one is an error, never a new node."
                    },
                    "captured_from": {
                        "type": "object",
                        "description": "What prompted this task, so a person can read the original later — `mecha tasks source <id>` follows it. A pointer, never a copy: no bodies, no quoted text, and a key that is not listed here is refused. Set it when the task comes from something with an address; omit it entirely for one somebody typed, where the absence is the honest answer.",
                        "properties": {
                            "kind": { "type": "string", "enum": ["mail", "frontdoor", "session"] },
                            "id": { "type": "string", "description": "Which one — a thread id, request id, session id" },
                            "account": { "type": "string", "description": "Required for kind 'mail': thread ids are account-scoped" },
                            "label": { "type": "string", "description": "A handle a human recognises it by, e.g. the subject line" },
                            "at": { "type": "string", "description": "When the original is dated, RFC 3339" }
                        },
                        "required": ["kind", "id"]
                    },
                    "position": { "description": "Not accepted: a task's place in the owner's list is theirs to set. Leave it out (null is fine); a number is refused and no task is created." }
                },
                "required": ["name"]
            }
        },
        {
            "name": "kg_task_update",
            "_meta": { (WORK_EVENT): 1 },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false },
            "description": "Change a task's status, notes, now flag, shape, lane or schedule. 'done'/'dropped' stamp completed_at; reopening clears it. For due/defer/context/waiting_on: omit the field to leave it untouched, pass \"\" to clear it. waiting_on names who currently has the ball and must already exist in the graph. Takes the task's node_id from kg_task_list.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": { "type": "string", "description": "The task's node_id, e.g. 'task-1a2b3c4d'" },
                    "status": { "type": "string", "enum": gtd::TASK_STATUSES, "description": "working means the owner is working on this task" },
                    "shape": { "type": "string", "enum": gtd::TASK_SHAPES, "description": "What kind of work the task was read as. Omit it unless a reading of this task was actually made: an absent shape means not read yet, and `unknown` means it was read and fits no other word." },
                    "lane": { "type": "string", "enum": gtd::TASK_LANES, "description": "Whose work the task is: the owner's (`yours`), mecha's, or shared. Omit it to leave the task without one; it is the owner's to set." },
                    "notes": { "type": ["string", "null"], "description": "The owner's own text. Omit or pass null to leave unchanged. An empty string clears notes. Starts no work." },
                    "now": { "type": ["boolean", "null"], "description": "The owner's now flag. Omit or pass null to leave unchanged." },
                    "due": { "type": "string", "description": "New due date (YYYY-MM-DD, 'today', 'tomorrow', '+Nd'); \"\" clears" },
                    "defer": { "type": "string", "description": "Hide until this date; \"\" clears" },
                    "context": { "type": "string", "description": "New context tag; \"\" clears" },
                    "project": { "type": "string", "description": "Re-file under this parent, by name or node id, resolved exactly as kg_task_create resolves it (one existing node of a container type, never a task, person, agent, place, event, event_series, document or artifact) — and resolved before anything in this call is written, so a refused parent changes nothing; \"\" clears the parent. The correction path for a `project_id` a consumer cited." },
                    "waiting_on": { "type": "string", "description": "Who has the ball — a person or agent the graph already knows, by name; '@owner' means whoever this graph is about; \"\" clears. Use with status 'waiting'. Cleared automatically when the task moves to done/dropped, because nobody owes a finished task; the task stays findable under that person through its `about` association." },
                    "about_add": { "type": "array", "items": { "type": "string" }, "description": "Also file this task under these people/projects/topics. Permanent association that survives completion — see kg_task_create's `about`. Adds; it never replaces what is already there." },
                    "about_remove": { "type": "array", "items": { "type": "string" }, "description": "Stop filing this task under these entities. A valid-time close (the association ended), not a retraction of something that was never true." },
                    "session": { "type": "string", "description": "The agent conversation working this task. Set by the harness that starts one — do not invent a value; \"\" clears." },
                    "captured_from": { "description": "What the task was captured from — same object kg_task_create takes; \"\" clears. Set it from what you actually read, never reconstructed from the task's wording." },
                    "position": { "description": "Read-only here: the owner's manual place in their list, which only they set. Send null or leave it out — sending back a row you read is fine — and a number is refused with nothing changed." }
                },
                "required": ["task"]
            }
        }
    ])
}

fn text_result(v: &Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": v.to_string() }],
        "isError": false
    })
}

fn handle_tool_call(
    conn: &Connection,
    embedder: &embed::Embedder,
    params: &Value,
) -> Result<Value, String> {
    let name = params
        .get("name")
        .and_then(|n| n.as_str())
        .ok_or("missing tool name")?;
    let args = params.get("arguments").cloned().unwrap_or(json!({}));

    let out = match name {
        "kg_search" => kg_search(conn, embedder, &args),
        "kg_entity" => kg_entity(conn, &args),
        "kg_timeline" => kg_timeline(conn, &args),
        "kg_notes" => kg_notes(conn, &args),
        "kg_upsert" => kg_upsert(conn, &args),
        "kg_related" => kg_related(conn, &args),
        "kg_verify" => kg_verify(conn, &args),
        "kg_pending" => kg_pending(conn, &args),
        "kg_shadow_queue" => kg_shadow_queue(conn, &args),
        "kg_verdict" => kg_verdict(conn, &args),
        "kg_task_list" => kg_task_list(conn, &args),
        "kg_task_create" => kg_task_create(conn, &args),
        // A JSON null is absent, as everywhere on this surface.
        "kg_task_update" => match params["_meta"].get(WORK_EVENT).filter(|v| !v.is_null()) {
            Some(event) => work_event(conn, &args, event),
            None => kg_task_update(conn, &args),
        },
        _ => Err(mecha_graph_core::Error::Other(format!(
            "unknown tool {name}"
        ))),
    };

    match out {
        Ok(v) => Ok(text_result(&v)),
        Err(e) => Ok(json!({
            "content": [{ "type": "text", "text": format!("error: {e}") }],
            "isError": true
        })),
    }
}

/// The surfaced-verdict queue, read-only. The verdict verbs stay off the
/// MCP surface on purpose: an agent relaying "the owner said yes" is a
/// paraphrase, and a lane must not promote itself — confirmation crosses
/// a human surface (CLI/TUI) structurally, not by convention.
fn kg_shadow_queue(conn: &Connection, args: &Value) -> mecha_graph_core::Result<Value> {
    let limit = args["limit"].as_u64().unwrap_or(10).min(50) as usize;
    let (q, total) = mecha_graph_core::shadow::surfaced_counted(conn, limit)?;
    let (live, served) = mecha_graph_core::shadow::shadow_counts(conn)?;
    let out = json!({
        "surfaced_total": total,
        "surfaced": q.iter().map(|s| s.fact.evidence.annotate(json!({
            "fact_uid": s.fact.uid,
            "tier": s.fact.tier,
            "statement": s.fact.statement,
            "predicate": s.fact.predicate,
            "extractor": s.fact.extractor,
            "confidence": s.fact.confidence,
            "reasons": s.reasons,
            "touches": s.touches,
            "last_served": s.last_served,
        }))).collect::<Vec<_>>(),
        "shadow_live": live,
        "shadow_served": served,
        "note": "verdicts are human-gated: mecha-graph shadow --confirm <uid> / --refute <uid> --reason '…'",
    });
    Ok(with_evidence_status(
        out,
        q.iter().any(|s| s.fact.evidence_off),
    ))
}

/// The owner's notes, newest first. Deliberately source='note' only: this
/// is the notebook view, and mixing in distilled sessions or mail episodes
/// would make it a feed nobody asked for.
fn kg_notes(conn: &Connection, args: &Value) -> mecha_graph_core::Result<Value> {
    let limit = args["limit"].as_u64().unwrap_or(20).min(200);
    // `source_id` rides along beside `uid`, and the pair is not redundant:
    // `uid` names the row, but the only key that can *write* to it is
    // (source, source_id) — the idempotence key `upsert_episode` matches on.
    // A notebook that lists notes without it can offer no edit at all, which
    // is what mecha's notes page discovered by having nothing to send back.
    let mut stmt = conn.prepare(
        "SELECT uid, source_id, body, occurred_at FROM episode
         WHERE source = 'note'
         ORDER BY occurred_at DESC, id DESC
         LIMIT ?1",
    )?;
    let rows = stmt
        .query_map([limit], |r| {
            Ok(serde_json::json!({
                "uid": r.get::<_, String>(0)?,
                "source_id": r.get::<_, String>(1)?,
                "body": r.get::<_, String>(2)?,
                "occurred_at": r.get::<_, String>(3)?,
            }))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(serde_json::json!({ "notes": rows }))
}

/// How long one `kg_search` waits on the embedding server. This loop serves
/// one request at a time, so the core's 20 s — sized for a CLI gate — would
/// stall every tool call behind a server that is listening but not ready
/// (found on review). A cold start of the on-demand server (~4 s) fits.
const MCP_PROBE_BUDGET: std::time::Duration = std::time::Duration::from_secs(8);

/// How long a "not ready" answer is believed before the next call probes
/// again. Without it, a server mid-load or broken costs the full budget on
/// *every* call; with it, at most once per window, and the calls in between
/// go keyword-only at once.
const NOT_READY_MEMO: std::time::Duration = std::time::Duration::from_secs(30);

static LAST_NOT_READY: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// Whether `kg_search` may use the vector arm: probed on the MCP budget, a
/// recent "not ready" remembered.
fn embedder_ready(e: &embed::Embedder) -> bool {
    let mut last = LAST_NOT_READY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.is_some_and(|t| t.elapsed() < NOT_READY_MEMO) {
        return false;
    }
    match e.health_within(MCP_PROBE_BUDGET) {
        embed::EmbedHealth::Ready => {
            *last = None;
            true
        }
        _ => {
            *last = Some(std::time::Instant::now());
            false
        }
    }
}

fn kg_search(
    conn: &Connection,
    embedder: &embed::Embedder,
    args: &Value,
) -> mecha_graph_core::Result<Value> {
    let mut query = args["query"].as_str().unwrap_or_default().to_string();
    let k = args["k"].as_u64().unwrap_or(10) as usize;
    let include_private = args["include_private"].as_bool().unwrap_or(false);

    // The `tags` param is sugar for `#tag` tokens — fold it into the query so
    // the router stays the single place that understands tags.
    if let Some(tags) = args["tags"].as_array() {
        for t in tags.iter().filter_map(|t| t.as_str()) {
            let t = t.trim().trim_start_matches('#');
            if !t.is_empty() {
                query.push_str(&format!(" #{t}"));
            }
        }
    }
    let query = query.as_str();

    if let Some(as_of) = args["as_of"].as_str() {
        let (entities, ambiguous) = router::detect_entities(conn, query)?;
        return router::as_of_json(conn, query, &entities, &ambiguous, as_of, include_private);
    }

    // A blind gossip Answerer must never silently widen to Both — junk
    // scope strings are an error, not a default.
    let scope = match args["scope"].as_str() {
        None => router::Scope::Both,
        Some(s) => router::Scope::parse(s).ok_or_else(|| {
            mecha_graph_core::Error::Other(format!(
                "bad scope '{s}' (both | facts_only | evidence_only)"
            ))
        })?,
    };

    // Sources are validated, never silently empty: an agent told "Bee
    // knows nothing about her" because of a typo would record a gap that
    // does not exist.
    let mut sources: Vec<String> = vec![];
    if let Some(arr) = args["sources"].as_array() {
        let known = mecha_graph_core::search::known_sources(conn)?;
        for s in arr.iter().filter_map(|s| s.as_str()) {
            if !known.contains(&s.to_string()) {
                return Err(mecha_graph_core::Error::Other(format!(
                    "unknown source '{s}'; known: {}",
                    known.join(", ")
                )));
            }
            sources.push(s.to_string());
        }
    }

    // Probed only when the router will embed (`needs_vectors`): an AGGREGATE
    // or a tag-only query would pay the budget and start the model for
    // nothing. A LOOKUP is probed — it can fall through to recall.
    let emb = (router::needs_vectors(conn, query, scope)? && embedder_ready(embedder))
        .then_some(embedder);
    // Same window for both readers, or the comparison spans eras.
    let window = match (args["since"].as_str(), args["until"].as_str()) {
        (None, None) => None,
        (from, to) => Some(router::TimeRange {
            from: from.map(|d| format!("{d} 00:00:00")),
            to: to.map(|d| format!("{d} 00:00:00")),
        }),
    };
    let lens = router::Lens {
        scope,
        sources,
        window,
    };
    let pack = router::query_lens(
        conn,
        emb,
        query,
        k,
        4000,
        include_private,
        // `.probe` suffix marks an instrumentation read: it is logged but
        // does not bump demand. Gossip sets it, because a probe that raised
        // its own target's demand would elect that target again next night.
        if args["probe"].as_bool().unwrap_or(false) {
            Some("mcp.kg_search.probe")
        } else {
            Some("mcp.kg_search")
        },
        lens,
    )?;
    let mut v = serde_json::to_value(&pack)?;
    if let Some(types) = args["types"].as_array() {
        let allowed: Vec<&str> = types.iter().filter_map(|t| t.as_str()).collect();
        if let Some(items) = v.get_mut("items").and_then(|i| i.as_array_mut()) {
            items.retain(|i| i["kind"].as_str().is_some_and(|k| allowed.contains(&k)));
        }
    }
    Ok(v)
}

/// Single-result readers retain the first-match rule of resolve_entity.
fn read_entity<'a>(
    conn: &Connection,
    query: &'a str,
    noun: &str,
) -> mecha_graph_core::Result<(graph::Node, Option<&'a str>)> {
    let (matches, from) = graph::lookup_entity(conn, query)?;
    let node = matches
        .into_iter()
        .next()
        .ok_or_else(|| mecha_graph_core::Error::Other(format!("no {noun} '{query}'")))?;
    Ok((node, from))
}

fn with_redirect(mut out: Value, from: Option<&str>) -> Value {
    if let Some(old) = from {
        out["redirected_from"] = old.into();
    }
    out
}

fn kg_entity(conn: &Connection, args: &Value) -> mecha_graph_core::Result<Value> {
    let name = args["name_or_id"].as_str().unwrap_or_default();
    let (mut matches, from) = graph::lookup_entity(conn, name)?;
    if matches.is_empty() {
        return Ok(json!({ "v": 1, "found": false, "query": name }));
    }
    if matches.len() > 1 {
        // Contradicting-entity envelope: let the agent ask, answer becomes an alias (§11.2).
        let candidates: Vec<Value> = matches
            .iter()
            .map(|n| {
                let pi = rollup::get_person_interaction(conn, &n.id).ok().flatten();
                json!({
                    "id": n.id, "name": n.name, "type": n.node_type,
                    "last_seen": pi.as_ref().and_then(|p| p.last_seen_at.clone()),
                    "interaction_count": pi.map(|p| p.interaction_count).unwrap_or(0)
                })
            })
            .collect();
        return Ok(json!({ "v": 1, "found": true, "ambiguous": candidates }));
    }

    let node = matches.remove(0);
    graph::increment_node_access(conn, &node.id)?;
    // `facts_for_node` drops a task's `about` pointing at this node for every
    // caller, so there is nothing to opt into here — see its doc for why the
    // rule is scoped by predicate rather than by caller.
    let facts = fact::facts_for_node(conn, &node.id, 25, Quotes::PublicAndPersonal)?;
    let evidence_off = facts.iter().any(|f| f.evidence_off);
    let facts: Vec<Value> = facts
        .into_iter()
        .map(|f| {
            f.evidence.annotate(json!({
                "uid": f.uid, "statement": f.statement, "predicate": f.predicate,
                // 'negative' is a recorded DENIAL, not a weak belief: it
                // means this was asked and answered no. Do not re-assert it.
                "polarity": f.polarity,
                "valid_from": f.valid_from, "confidence": f.confidence,
                "observations": f.observation_count, "extractor": f.extractor,
                // review-on-use: 'shadow' facts are served but unvetted;
                // anything not 'reviewed' is unreviewed.
                "tier": f.tier
            }))
        })
        .collect();
    let episodes: Vec<Value> = episode::episodes_for_node(conn, &node.id, 8)?
        .into_iter()
        .map(|e| {
            json!({
                "uid": e.uid, "source": e.source, "occurred_at": e.occurred_at,
                "preview": e.body.chars().take(200).collect::<String>()
            })
        })
        .collect();
    let pi = rollup::get_person_interaction(conn, &node.id)?;
    let ctx = context::assemble_context(conn, &node.id, 1500)?;
    // The deterministic keys — an email, a handle — that decide where future
    // ingest lands. Aliases are how the node is *spoken of*; identifiers are
    // how sources *reach* it, which is why a split that leaves one behind
    // re-merges on the next sync. Surfaced so a person can see the
    // difference before repairing a conflation.
    let identifiers: Vec<Value> = {
        let mut stmt = conn.prepare(
            "SELECT kind, value FROM node_identifier
             WHERE node_id = ?1 ORDER BY kind, value",
        )?;
        let rows = stmt
            .query_map([&node.id], |r| {
                Ok(json!({ "kind": r.get::<_, String>(0)?, "value": r.get::<_, String>(1)? }))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    // Which sources actually cover this entity, and over what span. The
    // rollup already answers this coarsely as per-channel recency; this is
    // the same question asked precisely, and it is what a caller needs to
    // give two readers genuinely different evidence — a source with no
    // coverage yields a confident "I don't know" that reads like a finding.
    let coverage: Vec<Value> = episode::source_coverage(conn, &node.id)?
        .into_iter()
        .map(|(source, episodes, first, last)| {
            json!({ "source": source, "episodes": episodes,
                    "first": first, "last": last })
        })
        .collect();

    // The board, filtered to this entity, split by whether it is still live.
    //
    // A block of its own rather than more `facts` rows: the association IS
    // in `facts` already (it is an `about`/`waiting_on` edge), but a fact
    // statement carries no status and no due date, and the 25-row cap means
    // a busy person's tasks fall off the bottom silently. Splitting open
    // from closed here is what makes "and what did we finish" answerable
    // without a second call.
    let today = chrono::Utc::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();
    let all_tasks = gtd::tasks_for_entity(conn, &node.id, true)?;
    let evidence_off = evidence_off || ctx.evidence_off || all_tasks.iter().any(|t| t.evidence_off);
    let (mut closed, open): (Vec<_>, Vec<_>) = all_tasks
        .iter()
        .partition(|t| matches!(t.status.as_str(), "done" | "dropped"));
    // The board's ordering sorts `due_at` ahead of `completed_at`, which is
    // right for work you still have to do and wrong for the first caller that
    // takes a *prefix* of the finished pile: it would keep the 15 with the
    // earliest deadlines rather than the 15 most recently finished. "What did
    // we just wrap up" is the only question this half of the block answers.
    closed.sort_by(|a, b| b.completed_at.cmp(&a.completed_at));
    // Capped, like every other block on this card (`facts` 25, `episodes` 8,
    // `context` 1500 tokens). Closed tasks only ever accumulate, and a
    // project node collects every task ever filed under it, so an uncapped
    // block grows without bound on exactly the nodes most worth asking
    // about. The objection that motivated this block was a cap that
    // truncates SILENTLY — so the count and the flag are reported, and
    // `kg_task_list` with `entity` is named as the way to see the rest.
    const TASK_CAP: usize = 15;
    let block = |rows: &[&gtd::TaskItem]| {
        json!({
            "items": rows.iter().take(TASK_CAP).map(|t| task_json(t, &today)).collect::<Vec<_>>(),
            "total": rows.len(),
            "truncated": rows.len() > TASK_CAP,
        })
    };
    let tasks = json!({
        "open": block(&open),
        "closed": block(&closed),
        "all": "kg_task_list with `entity` returns the full list, unabridged",
    });

    let out = json!({
        "v": 1, "found": true,
        "node": { "id": node.id, "name": node.name, "type": node.node_type,
                  "aliases": node.aliases, "identifiers": identifiers,
                  "scope_id": node.scope_id },
        "interaction": pi,
        "context": ctx,
        "facts": facts,
        "tasks": tasks,
        "sources": coverage,
        "episodes": episodes
    });
    Ok(with_evidence_status(with_redirect(out, from), evidence_off))
}

fn kg_timeline(conn: &Connection, args: &Value) -> mecha_graph_core::Result<Value> {
    let entity = args["entity"].as_str().unwrap_or_default();
    let (node, from) = read_entity(conn, entity, "entity")?;

    let include_private = args["include_private"].as_bool().unwrap_or(false);
    let facts = fact::timeline(
        conn,
        &node.id,
        args["from"].as_str(),
        args["to"].as_str(),
        include_private,
    )?;
    let evidence_off = facts.iter().any(|f| f.evidence_off);
    let facts: Vec<Value> = facts
        .into_iter()
        .map(|f| {
            f.evidence.annotate(json!({
                "uid": f.uid, "statement": f.statement, "tier": f.tier,
                "valid_from": f.valid_from, "valid_to": f.valid_to,
                "ingested_at": f.ingested_at, "invalidated_at": f.invalidated_at,
                "superseded": f.invalidated_at.is_some()
            }))
        })
        .collect();

    let episodes: Vec<Value> =
        episode::episodes_for_node_visible(conn, &node.id, 50, include_private)?
            .into_iter()
            .filter(|e| {
                args["from"]
                    .as_str()
                    .is_none_or(|f| e.occurred_at.as_str() >= f)
                    && args["to"]
                        .as_str()
                        .is_none_or(|t| e.occurred_at.as_str() <= t)
            })
            .map(|e| {
                json!({
                    "uid": e.uid, "source": e.source, "occurred_at": e.occurred_at,
                    "preview": e.body.chars().take(120).collect::<String>()
                })
            })
            .collect();

    let out = json!({
        "v": 1,
        "entity": { "id": node.id, "name": node.name },
        "facts": facts,
        "episodes": episodes
    });
    Ok(with_evidence_status(with_redirect(out, from), evidence_off))
}

fn kg_upsert(conn: &Connection, args: &Value) -> mecha_graph_core::Result<Value> {
    let source = args["source"].as_str().unwrap_or("agent:unknown");
    let kind = args["kind"].as_str().unwrap_or("fact");

    if kind == "alias" {
        // Inline disambiguation answers become permanent aliases (§11.2) —
        // deterministic user-confirmed input, so it lands directly.
        let node_id = args["node_id"]
            .as_str()
            .ok_or_else(|| mecha_graph_core::Error::Other("alias upsert needs node_id".into()))?;
        let alias = args["alias"]
            .as_str()
            .ok_or_else(|| mecha_graph_core::Error::Other("alias upsert needs alias".into()))?;
        if args["remove"].as_bool() == Some(true) {
            // The other repair (the CLI's `unalias`): the name belonged to
            // somebody else. Symmetric with add — both directions are the
            // owner answering a disambiguation, and removing is the safer of
            // the two (an alias is re-addable; a wrong one keeps mis-linking
            // every future mention). node_id is an id, never a name: on a
            // repair verb a name lookup could land on exactly the conflated
            // node being repaired.
            let removed = graph::remove_alias(conn, node_id, alias)?;
            return Ok(json!({
                "v": 1,
                "status": if removed { "alias_removed" } else { "alias_absent" },
                "node_id": node_id,
                "alias": alias,
                "removed": removed,
            }));
        }
        graph::add_alias(conn, node_id, alias, source)?;
        return Ok(json!({ "v": 1, "status": "alias_added", "node_id": node_id, "alias": alias }));
    }

    if kind == "episode" {
        // An episode is evidence, not a belief, so it does not route through
        // fact_candidate: it lands as a source-owned episode row — browsable
        // via @source, redactable, sensitivity-tiered — and the nightly
        // extractor turns it into candidates that wait in the review queue.
        // The staging guardrail applies to the beliefs derived from the
        // evidence; provenance (`source`) is what lets you undo the evidence.
        let body = args["body"].as_str().unwrap_or_default();
        if body.is_empty() {
            return Err(mecha_graph_core::Error::Other(
                "episode upsert needs body".into(),
            ));
        }
        let source_id = args["source_id"].as_str().unwrap_or_default();
        if source_id.is_empty() {
            return Err(mecha_graph_core::Error::Other(
                "episode upsert needs source_id (stable within the source; \
                 re-upserting the same source_id updates instead of duplicating)"
                    .into(),
            ));
        }
        let sensitivity = args["sensitivity"].as_str().unwrap_or("personal");
        if !episode::SENSITIVITY_TIERS.contains(&sensitivity) {
            return Err(mecha_graph_core::Error::Other(format!(
                "sensitivity '{sensitivity}' not in {:?}",
                episode::SENSITIVITY_TIERS
            )));
        }
        let ep = episode::Episode {
            id: 0,
            uid: String::new(),
            source: source.to_string(),
            source_id: source_id.to_string(),
            source_ref: args["source_ref"].as_str().map(|s| s.to_string()),
            body: body.to_string(),
            occurred_at: args["occurred_at"]
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(mecha_graph_core::ids::now),
            occurred_end: args["occurred_end"].as_str().map(|s| s.to_string()),
            ingested_at: String::new(),
            lat: None,
            lon: None,
            location: None,
            sensitivity: sensitivity.to_string(),
            scope_id: None,
            // The caller chooses `source`, so the source name cannot say an
            // agent wrote this. The stamp can, and `trust` gives a stamped
            // episode no credit as a sighting.
            meta: {
                let mut meta = args
                    .get("meta")
                    .filter(|m| m.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                meta[episode::VIA_KEY] = json!(episode::VIA_AGENT_DOOR);
                Some(meta)
            },
            raw: None,
            utterances: None,
        };
        let (id, outcome) = episode::upsert_episode(conn, &ep)?;
        if outcome == episode::IngestOutcome::Tombstoned {
            return Ok(json!({
                "v": 1, "status": "tombstoned", "episode_id": 0, "uid": "",
                "entities_linked": 0,
                "note": "a deleted episode with this source id blocks re-capture; `mecha-graph tombstone rm` lifts it"
            }));
        }
        let linked = match outcome {
            episode::IngestOutcome::Unchanged => 0,
            _ => episode::link_by_alias_scan(conn, id, body)?,
        };
        if let Some(tags) = args["tags"].as_array() {
            for t in tags.iter().filter_map(|t| t.as_str()) {
                episode::annotate_episode(conn, id, "tag", t)?;
            }
        }
        let uid = episode::get_episode(conn, id)?
            .map(|e| e.uid)
            .unwrap_or_default();
        let status = match outcome {
            episode::IngestOutcome::Inserted => "inserted",
            episode::IngestOutcome::Updated => "updated",
            episode::IngestOutcome::Unchanged => "unchanged",
            episode::IngestOutcome::Tombstoned => unreachable!("early return above"),
        };
        // D3: a meta.corrections array is processed inline — a known-wrong
        // fact must not keep being served until the nightly gets to it.
        // (Idempotent per fact, so a retry upsert cannot double-repair.)
        let corrections = if outcome != episode::IngestOutcome::Unchanged {
            let s = mecha_graph_core::corrections::process_episode(conn, id)?;
            (s.processed > 0).then(|| serde_json::to_value(&s).unwrap_or_default())
        } else {
            None
        };
        let mut resp = json!({
            "v": 1, "status": status, "episode_id": id, "uid": uid,
            "entities_linked": linked
        });
        if let Some(c) = corrections {
            resp["corrections"] = c;
        }
        return Ok(resp);
    }

    // Facts from agents are staged, never direct (§9.1).
    let proposed = fact::ProposedFact {
        subject: args["subject"].as_str().unwrap_or_default().to_string(),
        predicate: args["predicate"]
            .as_str()
            .unwrap_or("related_to")
            .to_string(),
        object: args["object"].as_str().map(|s| s.to_string()),
        object_value: args["object_value"].as_str().map(|s| s.to_string()),
        statement: args["statement"].as_str().unwrap_or_default().to_string(),
        // Reject a malformed date at staging, before a later decision
        // could copy it verbatim into fact.valid_from.
        valid_from: match args["valid_from"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(
                gtd::parse_due(raw)
                    .map_err(|e| {
                        mecha_graph_core::Error::Other(format!(
                            "`valid_from` must be YYYY-MM-DD (or an RFC 3339 instant): {e}"
                        ))
                    })?
                    .ok_or_else(|| {
                        mecha_graph_core::Error::Other("`valid_from` parsed to nothing".into())
                    })?,
            ),
            None => None,
        },
        confidence: args["confidence"].as_f64(),
        tags: args["tags"].as_str().map(|s| s.to_string()),
        ..Default::default()
    };
    if proposed.subject.is_empty() || proposed.statement.is_empty() {
        return Err(mecha_graph_core::Error::Other(
            "fact upsert needs subject and statement".into(),
        ));
    }
    // The proposer becomes the fact's extractor. A caller's own label is
    // never a structured importer's name nor an independent method: every
    // label that is not already an agent's is marked as one here.
    let proposer = mecha_graph_core::trust::agent_label(source);
    let id = fact::propose_fact(conn, &proposed, &proposer, None)?;

    Ok(json!({ "v": 1, "status": "staged", "candidate_id": id }))
}

fn kg_related(conn: &Connection, args: &Value) -> mecha_graph_core::Result<Value> {
    let id_or_name = args["id"].as_str().unwrap_or_default();
    let (node, from) = read_entity(conn, id_or_name, "node")?;
    let hops = args["hops"].as_i64().unwrap_or(1).clamp(1, 2) as i32;
    let limit = args["limit"].as_u64().unwrap_or(25) as usize;

    let neighborhood = graph::get_neighborhood(conn, &[&node.id], hops, None, Some(limit))?;
    let evidence_off = neighborhood
        .iter()
        .filter_map(|entry| entry.edge.as_ref())
        .any(|edge| edge.evidence_off);
    let type_filter: Option<Vec<&str>> = args["types"]
        .as_array()
        .map(|a| a.iter().filter_map(|t| t.as_str()).collect());

    let items: Vec<Value> = neighborhood
        .into_iter()
        .filter(|e| {
            type_filter
                .as_ref()
                .is_none_or(|tf| tf.contains(&e.node.node_type.as_str()))
        })
        .map(|e| {
            json!({
                "id": e.node.id, "name": e.node.name, "type": e.node.node_type,
                "depth": e.depth,
                "via": e.edge.map(|ed| ed.evidence.annotate(json!({
                    "tier": ed.tier, "predicate": ed.predicate, "from": ed.from_id, "to": ed.to_id
                })))
            })
        })
        .collect();

    let out = json!({
        "v": 1,
        "root": { "id": node.id, "name": node.name },
        "items": items,
        "truncated": false
    });
    Ok(with_evidence_status(with_redirect(out, from), evidence_off))
}

/// The Verifier's deterministic tier, over MCP.
///
/// The role lives in mecha — judging is conversational work and mecha-graph stays
/// non-conversational — but the checkable half is data work and the data is
/// mecha-graph's. Exposing it is what lets the mecha-side Judge run deterministic
/// checks first and spend a model only on the residue, which is the ordering
/// PLAN specifies and the 2026-08-13 measurement earned: these checks found
/// 589 real problems on the day blind model probing found none.
/// Pending candidates in one review class, with the evidence they came from.
/// File an agent's opinion beside a candidate. Never decides it.
fn kg_verdict(conn: &Connection, args: &Value) -> mecha_graph_core::Result<Value> {
    let (Some(cid), Some(mech), Some(verdict)) = (
        args["candidate_id"].as_i64(),
        args["mechanism"].as_str(),
        args["verdict"].as_str(),
    ) else {
        return Ok(json!({
            "v": 1,
            "error": "candidate_id, mechanism and verdict are all required"
        }));
    };
    let id = mecha_graph_core::fact::record_verdict(
        conn,
        cid,
        mech,
        verdict,
        args["basis"].as_str().unwrap_or_default(),
        args["model"].as_str(),
    )?;
    Ok(json!({
        "v": 1, "recorded": id, "candidate_id": cid,
        "note": "opinion filed; the candidate is still pending and still needs a human"
    }))
}

/// A candidate's subject, resolved against the graph as it is now.
///
/// Falls back to live entity detection when the staged subject is empty.
/// Staging-time resolution is a snapshot; aliases, merges and name fixes
/// all land afterwards, and nothing re-runs over the queue.
fn subject_now(conn: &Connection, payload: &Value) -> Value {
    if let Some(s) = payload["subject"].as_str() {
        if !s.trim().is_empty() {
            return json!(s);
        }
    }
    let Some(text) = payload["statement"].as_str() else {
        return Value::Null;
    };
    match mecha_graph_core::router::detect_entities(conn, text) {
        Ok((detected, ambiguous)) => {
            if let Some(d) = detected
                .iter()
                .find(|d| d.node_type == "person")
                .or_else(|| detected.first())
            {
                return json!(d.name);
            }
            // Ambiguity is a feature (§8.1). The `bee:suggested` rows
            // still in the queue were staged before the aliases that
            // resolve them: a claim naming a person the graph held twice
            // lost its subject, and when the owner's own name resolved to
            // two nodes that are one person, nearly every suggested
            // candidate arrived subjectless. Report the dominant candidate so downstream
            // work is not blocked, and say that it was a guess. See
            // `subject_ambiguous`.
            ambiguous
                .first()
                .and_then(|a| {
                    a.candidates
                        .iter()
                        .max_by_key(|c| c.interaction_count)
                        .map(|c| json!(c.name))
                })
                .unwrap_or(Value::Null)
        }
        Err(_) => Value::Null,
    }
}

/// Whether the subject above had to be guessed from an ambiguous match.
fn subject_is_guessed(conn: &Connection, payload: &Value) -> bool {
    if payload["subject"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
    {
        return false;
    }
    let Some(text) = payload["statement"].as_str() else {
        return false;
    };
    matches!(
        mecha_graph_core::router::detect_entities(conn, text),
        Ok((detected, ambiguous)) if detected.is_empty() && !ambiguous.is_empty()
    )
}

fn kg_pending(conn: &Connection, args: &Value) -> mecha_graph_core::Result<Value> {
    let proposer = args["proposed_by"].as_str().unwrap_or_default();
    let predicate = args["predicate"].as_str().unwrap_or_default();
    // `entity` is the OTHER axis, not an extra filter on the class one. A
    // reader that has just studied one person should spend that context on
    // every pending claim about them, whatever class it sits in.
    let entity = args["entity"].as_str().unwrap_or_default();
    if entity.is_empty() && (proposer.is_empty() || predicate.is_empty()) {
        return Ok(json!({
            "v": 1,
            "error": "give either `entity`, or both `proposed_by` and `predicate` — \
                      the queue is worked one class at a time, or one entity at a time"
        }));
    }
    let limit = args["limit"].as_i64().unwrap_or(20).clamp(1, 200);
    // A mechanism that names itself gets candidates it has not yet judged,
    // instead of the same oldest N on every run.
    let unjudged_by = args["unjudged_by"].as_str().filter(|s| !s.is_empty());
    // Verification reads the claim against the evidence it was extracted
    // FROM — hand the origin episode over rather than making a reader
    // search for what the row already cites.
    let include_evidence = args["include_evidence"].as_bool().unwrap_or(false);
    let mut out = json!({ "v": 1, "proposed_by": proposer, "predicate": predicate });
    let items = if entity.is_empty() {
        mecha_graph_core::fact::pending_in_class(conn, proposer, predicate, limit, unjudged_by)?
    } else {
        // Resolve to the node so the alias set does the matching — a
        // candidate staged before an alias was learned names the surface
        // form, not the canonical one.
        let (node, from) = read_entity(conn, entity, "entity")?;
        if let Some(old) = from {
            out["redirected_from"] = old.into();
            out["entity"] = json!({ "id": node.id, "name": node.name });
        }
        let mut surfaces = vec![node.name.clone()];
        surfaces.extend(node.aliases.iter().cloned());
        mecha_graph_core::fact::pending_about_entity(conn, &surfaces, limit, unjudged_by)?
    };
    let items: Vec<Value> = items
        .iter()
        .map(|c| {
            json!({
                "candidate_id": c.id,
                "origin_source": c.episode_id.and_then(|_| {
                    mecha_graph_core::fact::candidate_origin_source(conn, c.id).ok().flatten()
                }),
                "statement": c.payload["statement"],
                // Resolved NOW, not trusted from staging. A candidate's
                // subject is a snapshot of what the graph could resolve on
                // the day it was staged, and the graph improves underneath
                // it: 189 of 200 bee:suggested candidates carry an empty
                // subject while their statements name someone the graph
                // resolves cleanly today, because the aliases arrived after
                // the candidates did. Staged state that nothing revisits
                // goes stale silently.
                "subject": subject_now(conn, &c.payload),
                "subject_ambiguous": subject_is_guessed(conn, &c.payload),
                "object": c.payload["object"],
                "predicate": c.payload["predicate"],
                "confidence": c.confidence,
                "episode_id": c.episode_id,
                "created_at": c.created_at,
                "evidence": include_evidence
                    .then(|| {
                        c.episode_id.and_then(|eid| {
                            mecha_graph_core::episode::get_episode(conn, eid).ok().flatten().map(|e| {
                                json!({
                                    "source": e.source,
                                    "occurred_at": e.occurred_at,
                                    "body": e.body.chars().take(4000).collect::<String>(),
                                })
                            })
                        })
                    })
                    .flatten(),
            })
        })
        .collect();
    out["count"] = items.len().into();
    out["items"] = Value::Array(items);
    Ok(out)
}

fn kg_verify(conn: &Connection, args: &Value) -> mecha_graph_core::Result<Value> {
    let mut out = json!({ "v": 1, "truncated": false });
    let checks = match (args["node"].as_str(), args["fact"].as_str()) {
        (_, Some(uid)) => vec![mecha_graph_core::verify::verify_fact(conn, uid)?],
        (Some(name), None) => {
            let (matches, from) = graph::lookup_entity(conn, name)?;
            match matches.as_slice() {
                [] => return Ok(json!({ "v": 1, "found": false, "query": name })),
                [node] => {
                    if let Some(old) = from {
                        out["redirected_from"] = old.into();
                        out["entity"] = json!({ "id": node.id, "name": node.name });
                    }
                    mecha_graph_core::verify::verify_node(
                        conn,
                        &node.id,
                        args["limit"].as_u64().unwrap_or(20) as usize,
                    )?
                }
                // Ambiguity is a feature (§8.1): say so rather than verifying
                // the wrong person's beliefs.
                _ => {
                    return Ok(json!({
                        "v": 1, "found": true,
                        "ambiguous": matches.iter().map(|m| json!({
                            "id": m.id, "name": m.name, "type": m.node_type
                        })).collect::<Vec<_>>()
                    }))
                }
            }
        }
        (None, None) => {
            return Err(mecha_graph_core::Error::Other(
                "kg_verify needs `node` or `fact`".into(),
            ))
        }
    };

    // Findings first — verify_node already sorts by severity, and a caller
    // that reads only the head should read the problems.
    let items: Vec<Value> = checks
        .iter()
        .map(|c| {
            let mut row = json!({
                "fact_uid": c.fact_uid,
                "statement": c.statement,
                "predicate": c.predicate,
                "verdict": format!("{:?}", c.verdict).to_lowercase(),
                "detail": c.detail,
                "cited_episodes": c.cited,
                "supported_by": c.supported_by,
                "observations": c.observations,
                "conflicts_with": c.conflicts_with,
            });
            if let Some(ev) = &c.evidence {
                row["tier"] = json!(ev.tier);
                row = ev.evidence.annotate(row);
            }
            row
        })
        .collect();
    let findings = items
        .iter()
        .filter(|i| {
            matches!(
                i["verdict"].as_str(),
                Some("missing" | "refuted" | "contradicted" | "denied" | "stale")
            )
        })
        .count();
    out["items"] = Value::Array(items);
    out["findings"] = findings.into();
    Ok(with_evidence_status(
        out,
        checks.iter().any(|c| c.evidence_off),
    ))
}

/// A list-of-names argument, refused rather than coerced.
///
/// Absent is an empty list; an array of strings is itself; **anything else is
/// an error**, including the bare string that an array was specified for.
/// `as_array()` returning `None` for `"about": "Nadia"` made the commonest
/// shape mistake here answer `created`/`updated` having written nothing —
/// once on each of the two tools, because the guard was written at one call
/// site instead of in one function.
fn name_array(args: &Value, key: &str) -> mecha_graph_core::Result<Vec<String>> {
    match &args[key] {
        Value::Null => Ok(Vec::new()),
        Value::Array(a) => a
            .iter()
            .map(|n| {
                n.as_str().map(str::to_string).ok_or_else(|| {
                    mecha_graph_core::Error::Other(format!(
                        "`{key}` takes an array of names, got {n} inside it"
                    ))
                })
            })
            .collect(),
        other => Err(mecha_graph_core::Error::Other(format!(
            "`{key}` takes an array of names, got {other} — nothing was changed"
        ))),
    }
}

/// One task as the board renders it. Shared by `kg_task_list` and the
/// `tasks` block on `kg_entity`, so the two surfaces cannot disagree about
/// what a task looks like or when one is overdue.
fn task_json(t: &gtd::TaskItem, today: &str) -> Value {
    let overdue = t
        .due_at
        .as_deref()
        .is_some_and(|d| d < today && t.completed_at.is_none());
    json!({
        "id": t.node_id, "name": t.name, "status": t.status,
        "notes": t.notes, "now": t.now, "shape": t.shape, "lane": t.lane,
        "due_at": t.due_at, "defer_until": t.defer_until,
        "context": t.context_tag, "project": t.project,
        // The parent's node id beside its name — the pointer a consumer
        // cites (`project:<id>`), where the name is prose.
        "project_id": t.project_id,
        "project_listed": t.project_listed,
        "project_rank": t.project_rank, "project_position": t.project_position,
        "last_activity_at": t.last_activity_at, "parked_at": t.parked_at, "parked_by": t.parked_by,
        "project_layout": t.project_layout,
        "waiting_on": t.waiting_on, "about": t.about,
        "waiting_on_evidence": t.waiting_on_evidence,
        "previously_waiting_on_evidence": t.previously_waiting_on_evidence,
        // Why a task with no live association is on this entity's card.
        "previously_waiting_on": t.previously_waiting_on,
        // Present only when the extractor's date could not be read, which is
        // why this task has no due date.
        "unreadable_when": t.unreadable_when,
        "session": t.session, "completed_at": t.completed_at,
        "captured_from": t.captured_from,
        // The "added" sort, and the owner's manual place (set only through
        // the `task-position` CLI verb, never a field here). On the wire,
        // not only on `TaskItem`: this object is the whole of what a
        // consumer reads (found in review of #30 — they stopped at the struct).
        "created_at": t.created_at, "position": t.position,
        "overdue": overdue
    })
}

fn now_arg(args: &Value) -> mecha_graph_core::Result<Option<bool>> {
    match args.get("now") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        _ => Err(mecha_graph_core::Error::Other(
            "`now` must be a boolean".into(),
        )),
    }
}

fn task_fields(args: &Value) -> mecha_graph_core::Result<gtd::TaskFields<'_>> {
    let fields = gtd::TaskFields {
        status: scalar_arg(args, "status")?,
        notes: scalar_arg(args, "notes")?,
        now: now_arg(args)?,
        shape: scalar_arg(args, "shape")?.map(str::to_owned),
        lane: scalar_arg(args, "lane")?.map(str::to_owned),
    };
    fields.validate()?;
    Ok(fields)
}

fn kg_task_list(conn: &Connection, args: &Value) -> mecha_graph_core::Result<Value> {
    let include_closed = args["include_closed"].as_bool().unwrap_or(false);
    let today = chrono::Utc::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();
    // An unresolvable entity is an ERROR, never an empty board. "No tasks
    // for Nadia" and "there is nobody here called Nadia" are opposite
    // findings, and a caller that cannot tell them apart will report the
    // first when the truth is the second.
    let (entity, from) = match args["entity"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        // `gtd::resolve_about`, not `resolve_entity`: the sentinel writes but
        // did not read, so `entity: "@owner"` failed with "no node matches"
        // on a graph that has one.
        Some(gtd::OWNER) => (gtd::resolve_about(conn, gtd::OWNER)?, None),
        Some(name) => {
            let (matches, from) = graph::lookup_entity(conn, name)?;
            let node = matches.into_iter().next().ok_or_else(|| {
                mecha_graph_core::Error::Other(format!(
                    "no node matches '{name}' — kg_entity resolves names, and \
                     an unknown one is not an empty task list"
                ))
            })?;
            (Some(node), from)
        }
        None => (None, None),
    };
    let statuses = name_array(args, "statuses")?;
    let tasks = gtd::task_board_with_parked(
        conn,
        include_closed,
        entity.as_ref().map(|n| n.id.as_str()),
        (!statuses.is_empty()).then_some(statuses.as_slice()),
        now_arg(args)?,
        args["include_parked"].as_bool().unwrap_or(false),
    )?;
    let evidence_off = tasks.iter().any(|t| t.evidence_off);
    let items: Vec<Value> = tasks.iter().map(|t| task_json(t, &today)).collect();
    let mut out = json!({ "v": 1, "items": items, "today": today, "truncated": false });
    if let Some(node) = entity {
        out["entity"] = json!({ "id": node.id, "name": node.name });
    }
    Ok(with_evidence_status(with_redirect(out, from), evidence_off))
}

/// The door a task change is logged under when the caller names none.
const TASK_SURFACE: &str = "mcp";

/// `actor` and `surface` off a task tool's arguments, checked before the
/// first write (`gtd::Who`). Both are the caller's claim. `surface` falls
/// back to [`TASK_SURFACE`], which this server does know.
///
/// **Neither is in the tools' input schema, on purpose.** They are for the
/// program that calls the tool (mecha's `tasks set`), and a schema is what
/// a model reads: listing them would invite every model to say who it is.
/// A model that sends one anyway is still only making a claim.
fn who_args(args: &Value) -> mecha_graph_core::Result<(Option<String>, String)> {
    let word = |key: &str| -> mecha_graph_core::Result<Option<String>> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(mecha_graph_core::Error::Other(format!(
                "`{key}` must be a string"
            ))),
        }
    };
    let actor = word("actor")?;
    let surface = word("surface")?.unwrap_or_else(|| TASK_SURFACE.to_string());
    gtd::Who {
        actor: actor.as_deref(),
        surface: Some(surface.as_str()),
    }
    .validate()?;
    Ok((actor, surface))
}

fn kg_task_create(conn: &Connection, args: &Value) -> mecha_graph_core::Result<Value> {
    // The required scalar, checked like its neighbours: a list where the
    // name belongs used to refuse as "task needs a name" — true, and the
    // wrong problem to name to a caller whose payload carries one (found
    // on review).
    let name = scalar_arg(args, "name")
        .map_err(|e| mecha_graph_core::Error::Other(format!("{e} — no task was created")))?
        .unwrap_or_default();
    // A placement is the owner's to make, on create as on update: refused by
    // name, never dropped and answered `created` (found in review of #30).
    if args.get("position").is_some_and(|v| !v.is_null()) {
        return Err(mecha_graph_core::Error::Other(
            "position is the owner's to set (their board, or `mecha-graph task-position`) — no task was created".into(),
        ));
    }
    if name.trim().is_empty() {
        // The commonest malformed call, with the clause every other
        // refusal here carries (found on review).
        return Err(mecha_graph_core::Error::Other(
            "task needs a name — no task was created".into(),
        ));
    }
    // Shape-checked like every scalar the update reads: a list where a
    // string belongs used to create an undated, untagged task that answered
    // `created` — the surface where the loss is least detectable, since
    // there is no prior row to diff against (found on review).
    let created_suffix = |e: mecha_graph_core::Error| {
        mecha_graph_core::Error::Other(format!("{e} — no task was created"))
    };
    let due = match scalar_arg(args, "due").map_err(created_suffix)? {
        Some(raw) => gtd::parse_due(raw).map_err(created_suffix)?,
        None => None,
    };
    let context = scalar_arg(args, "context").map_err(created_suffix)?;
    // **Resolve every `about` name before creating anything.** The same rule
    // `set_task_waiting_on` states as "resolve before retiring anything",
    // for the same reason one step earlier: resolving afterwards makes a
    // near-miss name — the common failure, since the caller is guessing at
    // spellings — return an error carrying no task id, for a task that now
    // exists. The caller corrects the name, retries, and there are two.
    // Checking first makes the call all-or-nothing.
    // Shape and names both checked before anything is written — see
    // `name_array`, which is shared with `kg_task_update` so the two tools
    // cannot disagree about what a list of names is.
    let about_names = name_array(args, "about")?;
    for name in &about_names {
        // The FULL rule the writer applies, not a subset of it — see
        // `validate_about_target`. A guard weaker than the thing it guards
        // lets the create run and then refuses, which is the half-write this
        // pre-check exists to prevent.
        gtd::validate_about_target(conn, name)
            .map_err(|e| mecha_graph_core::Error::Other(format!("{e} — no task was created")))?;
    }
    // The provenance pointer is checked before the insert for the same
    // reason `about` is: refused after it, the task existed while the
    // error said nothing was created, and a caller retrying without the
    // pointer staged a duplicate (found on review).
    if !args["captured_from"].is_null() {
        gtd::validate_captured_from(&args["captured_from"])
            .map_err(|e| mecha_graph_core::Error::Other(format!("{e} — no task was created")))?;
    }
    // The parent, resolved here so its refusal says what the others say —
    // an ambiguous name is the refusal a consumer most likely retries
    // blind (found on review). `create_task` resolves the id again, which
    // is a lookup by id and cannot disagree.
    let parent = match project_arg(args)
        .map_err(|e| mecha_graph_core::Error::Other(format!("{e} — no task was created")))?
    {
        Some(p) => gtd::resolve_project_arg(conn, p)
            .map_err(|e| mecha_graph_core::Error::Other(format!("{e} — no task was created")))?,
        None => None,
    };
    let (actor, surface) = who_args(args)
        .map_err(|e| mecha_graph_core::Error::Other(format!("{e} — no task was created")))?;
    let who = gtd::Who {
        actor: actor.as_deref(),
        surface: Some(surface.as_str()),
    };
    let fields = task_fields(args).map_err(created_suffix)?;
    let task_id = gtd::create_task_with_fields(
        conn,
        name,
        due.as_deref(),
        parent.as_deref(),
        context,
        fields,
        &who,
    )
    // The writer is where `lane: "unknown"` is told from an echo, so it
    // can still refuse; its savepoint leaves no task.
    .map_err(created_suffix)?;
    // The pointer was checked before creation so a refusal leaves no task.
    if !args["captured_from"].is_null() {
        gtd::set_task_captured_from(conn, &task_id, Some(&args["captured_from"]))?;
    }
    // Every name here already resolved above, so these cannot fail on a
    // lookup and the task cannot be left half-associated.
    for name in &about_names {
        gtd::add_task_about(conn, &task_id, name, gtd::TASK_AGENT)?;
    }
    // Read back both the stored acceptance flag and the evidence tier,
    // just as the board does. A directly filed link can be unverified.
    let created = gtd::get_task(conn, &task_id)?;
    let about = created
        .as_ref()
        .map(|t| t.about.clone())
        .unwrap_or_default();
    // And the whole row under `task`, through `task_json` like the update
    // echo — the moment a task is created under a project is the moment a
    // citing consumer has the project's id to record, and a hand-written
    // literal here was the one surface that did not carry it (found on
    // review). The top-level keys stay: callers read `id` and `due_at` off
    // them.
    let today = chrono::Utc::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();
    let task = created.as_ref().map(|t| task_json(t, &today));
    let out = json!({
        "v": 1, "status": "created", "id": task_id, "due_at": due, "about": about,
        "task": task
    });
    Ok(with_evidence_status(
        out,
        created.is_some_and(|t| t.evidence_off),
    ))
}

/// `project` as a string, or refused. A number or an object is not
/// silently dropped: `project_id` is a JSON field the caller just read off
/// a row, and re-sending the object it came in rather than the string is
/// the obvious slip — dropping it would create an unfiled task and answer
/// `created` (found on review; `name_array`'s rule for the same class of
/// input).
fn project_arg(args: &Value) -> mecha_graph_core::Result<Option<&str>> {
    match args.get("project") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(other) => Err(mecha_graph_core::Error::Other(format!(
            "`project` must be a string — a name or a node id — not {other}"
        ))),
    }
}

/// A scalar field as a string, or refused: a number or a list where a
/// string belongs is not silently the same as an absent field — `status:
/// ["done"]` answered `updated` with nothing written (found on review;
/// `project_arg`'s rule, for every scalar the update reads).
fn scalar_arg<'a>(args: &'a Value, key: &str) -> mecha_graph_core::Result<Option<&'a str>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        // The shape problem alone; the outcome clause is the caller's, as
        // `project_arg` leaves it — baked in here, create's re-wrap read
        // "— nothing was changed — no task was created" (found on review).
        Some(other) => Err(mecha_graph_core::Error::Other(format!(
            "`{key}` must be a string, not {other}"
        ))),
    }
}

// Call metadata is outside model arguments. An event call cannot also
// edit the board. Like actor/surface, it is a caller claim, never authority.
fn work_event(conn: &Connection, args: &Value, value: &Value) -> mecha_graph_core::Result<Value> {
    let task = args["task"]
        .as_str()
        .filter(|_| {
            // A null argument is an absent one here too, and who is calling
            // is a word on the line, never an edit.
            args.as_object().is_some_and(|o| {
                o.iter()
                    .all(|(k, v)| v.is_null() || matches!(k.as_str(), "task" | "actor" | "surface"))
            })
        })
        .ok_or_else(|| {
            mecha_graph_core::Error::Other(
                "a work event takes the task id, and optionally actor and surface".into(),
            )
        })?;
    let event: gtd::WorkEvent = serde_json::from_value(value.clone())?;
    let (actor, surface) = who_args(args)?;
    let who = gtd::Who {
        actor: actor.as_deref(),
        surface: Some(surface.as_str()),
    };
    gtd::record_work_event(conn, task, &event, who)?;
    Ok(json!({"recorded": event.event_id}))
}

fn kg_task_update(conn: &Connection, args: &Value) -> mecha_graph_core::Result<Value> {
    // Keep preflight and write in one snapshot. An actor claim cannot
    // authorize bringing back a task parked between those two steps.
    let tx = conn.unchecked_transaction()?;
    let result = edit_task(&tx, args)?;
    tx.commit()?;
    Ok(result)
}

fn edit_task(conn: &Connection, args: &Value) -> mecha_graph_core::Result<Value> {
    let task = args["task"]
        .as_str()
        .ok_or_else(|| mecha_graph_core::Error::Other("kg_task_update needs `task`".into()))?;

    // **Validate the `about` names before the first write, not beside their
    // own.** This function applies its fields in sequence, so a name checked
    // where it is used would refuse the association *after* the status change
    // and the reschedule had already landed — and the error would say nothing
    // about which of them stuck. Checked here, "nothing was changed" is true.
    //
    // A non-string entry is refused rather than skipped: dropping it silently
    // reports success for a name nobody applied.
    let names = |key: &str| -> mecha_graph_core::Result<Vec<String>> { name_array(args, key) };
    let to_add = names("about_add")?;
    let to_remove = names("about_remove")?;
    for name in to_add.iter().chain(to_remove.iter()) {
        gtd::validate_about_target(conn, name)
            .map_err(|e| mecha_graph_core::Error::Other(format!("{e} — nothing was changed")))?;
    }
    // That the target is a task at all, ahead of every other pre-check:
    // `resolve_project_for` reads the task's row first and would answer
    // "no rows" for a non-task where this says what it is (found on
    // review).
    if !gtd::is_task(conn, task)? {
        return Err(mecha_graph_core::Error::Other(format!(
            "{task} is not a task on the board — nothing was changed"
        )));
    }
    // `project` resolved here too, before the first write, for the same
    // reason: a refused parent — ambiguous, unknown, a person, a non-string
    // — used to return an error on a call whose status change had already
    // landed and retired the live `waiting_on` claim, which reopening does
    // not restore (found on review). Pure reads; the write is last.
    let parent =
        match project_arg(args)
            .map_err(|e| mecha_graph_core::Error::Other(format!("{e} — nothing was changed")))?
        {
            Some(p) => Some(gtd::resolve_project_for(conn, task, p).map_err(|e| {
                mecha_graph_core::Error::Other(format!("{e} — nothing was changed"))
            })?),
            None => None,
        };
    // And the dates, through `parse_due` so 'tomorrow' and '+3d' work,
    // parsed here rather than beside their write: parsed after the status
    // landed, a date that did not parse returned an error on a call that
    // had already closed the task and retired its `waiting_on` claim — the
    // half-write the `project` pre-check closes, one field over (found on
    // review).
    let changed_nothing = |e: mecha_graph_core::Error| {
        mecha_graph_core::Error::Other(format!("{e} — nothing was changed"))
    };
    let sched = |key: &str| -> mecha_graph_core::Result<Option<Option<String>>> {
        match scalar_arg(args, key).map_err(changed_nothing)? {
            None => Ok(None),
            Some(raw) => Ok(Some(gtd::parse_due(raw).map_err(|e| {
                mecha_graph_core::Error::Other(format!("{e} — nothing was changed"))
            })?)),
        }
    };
    let due = sched("due")?;
    let defer = sched("defer")?;
    // Every scalar the writes below read, checked for shape here so a list
    // where a string belongs refuses the call rather than skipping the
    // field and answering `updated`.
    let fields = task_fields(args).map_err(changed_nothing)?;
    if let Some(Some(pid)) = &parent {
        gtd::check_automatic_project(conn, task, pid).map_err(changed_nothing)?;
    }
    if let Some(status) = fields.status {
        let parked: bool = conn.query_row(
            "SELECT parked_at IS NOT NULL AND status<>?2 FROM task_detail WHERE node_id=?1",
            [task, status],
            |r| r.get(0),
        )?;
        if parked {
            return Err(mecha_graph_core::Error::Other(
                "bring this task back from Someday before changing status".into(),
            ));
        }
    }
    let context_arg = scalar_arg(args, "context").map_err(changed_nothing)?;
    let waiting_on_arg = scalar_arg(args, "waiting_on").map_err(changed_nothing)?;
    let session_arg = scalar_arg(args, "session").map_err(changed_nothing)?;
    // `position` is on every row this surface hands out, and it is the
    // owner's: refused by name before anything is written, never skipped
    // and answered `updated` (found in review of #30).
    // A JSON null is absent, as for every other field here: a consumer that
    // sends back the row it read (where an unplaced task says `null`) must
    // still be able to close it (found in review of #30).
    //
    // An echo is not a change: a placed task's row carries its number, and a
    // consumer sending back what it read must not be refused for it — only a
    // different value is (found in review of #30).
    if let Some(sent) = args.get("position").filter(|v| !v.is_null()) {
        let stored = gtd::get_task(conn, task)?.and_then(|t| t.position);
        // A non-number is never an echo: `None == None` let `"first"` on an
        // unplaced task through as `updated` (found in review of #30).
        if sent.as_f64().is_none() || sent.as_f64() != stored {
            return Err(mecha_graph_core::Error::Other(
                "position is the owner's to set (their board, or `mecha-graph task-position`) — nothing was changed".into(),
            ));
        }
    }
    // And who the task waits on — resolved after the status landed, a typo
    // returned an error on a call that had already closed the task and
    // retired the live claim (found on review, the one writer the block's
    // claim had missed).
    if let Some(who) = waiting_on_arg {
        gtd::resolve_waiting_on(conn, who)
            .map_err(|e| mecha_graph_core::Error::Other(format!("{e} — nothing was changed")))?;
    }
    // Who the caller says is making the change, for the task's log.
    let (actor, surface) = who_args(args)
        .map_err(|e| mecha_graph_core::Error::Other(format!("{e} — nothing was changed")))?;
    // And the provenance pointer. After these, no writer below can refuse.
    match args.get("captured_from") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s.trim().is_empty() => {}
        Some(v) => {
            gtd::validate_captured_from(v).map_err(|e| {
                mecha_graph_core::Error::Other(format!("{e} — nothing was changed"))
            })?;
        }
    }

    // **Status goes FIRST, so every field after it sees the status the
    // caller is actually setting.**
    //
    // It briefly went last, to stop `{status: "done", waiting_on: "Nadia"}`
    // asserting a live obligation onto a finished task. That was the right
    // bug and the wrong layer: the guard now lives on `set_task_waiting_on`,
    // which closes the claim itself when the task is done, so no call shape
    // can route around it — and the reorder became not merely redundant but
    // harmful. `set_task_waiting_on` reads the status from the row, so with
    // status applied last it read the PRE-call value: `{status: "waiting",
    // waiting_on: "Nadia"}` on a done task asserted the claim, immediately
    // closed it because the row still said done, and only then reopened the
    // task — an open `waiting` task that nobody owes. Two ordering fixes for
    // the same field cancelled each other; the invariant on the writer is
    // what actually holds, and this order is what lets it see the truth.
    let who = gtd::Who {
        actor: actor.as_deref(),
        surface: Some(surface.as_str()),
    };
    if fields != gtd::TaskFields::default() {
        // The first writer, and the one place a field can still refuse
        // (`lane: "unknown"` over a lane this build can name).
        gtd::update_task_fields(conn, task, fields, &who).map_err(changed_nothing)?;
    }

    // Absent field → untouched; "" → cleared — the same tri-state
    // update_task_schedule speaks; the dates were parsed in the pre-flight
    // block above, before the first write.
    let context = context_arg.map(|c| Some(c.to_string()).filter(|s| !s.trim().is_empty()));
    if due.is_some() || defer.is_some() || context.is_some() {
        gtd::update_task_schedule(
            conn,
            task,
            due.as_ref().map(|o| o.as_deref()),
            defer.as_ref().map(|o| o.as_deref()),
            context.as_ref().map(|o| o.as_deref()),
        )?;
    }

    // After the schedule, because both can arrive in one call and a caller
    // moving a task to `waiting` almost always names who in the same breath.
    if let Some(who) = waiting_on_arg {
        gtd::set_task_waiting_on(conn, task, who, gtd::TASK_AGENT)?;
    }
    if let Some(session) = session_arg {
        gtd::set_task_session(conn, task, session)?;
    }
    // Add and remove rather than set, because `about` is multi-valued: a
    // `set` would make "also file this under Nadia" silently drop whoever
    // was already there.
    //
    // Both lists were resolved at the top of this function, so neither loop
    // can fail on a lookup and leave the edit half applied.
    for name in &to_add {
        gtd::add_task_about(conn, task, name, gtd::TASK_AGENT)?;
    }
    for name in &to_remove {
        gtd::remove_task_about(conn, task, name)?;
    }
    // An object sets it; `""` clears it, which is the tri-state every other
    // field here speaks. `null` cannot mean "clear" — an absent key
    // deserialises to exactly that, so the two would be the same call and
    // omitting the field would wipe the pointer.
    match &args["captured_from"] {
        Value::Null => {}
        Value::String(s) if s.trim().is_empty() => {
            gtd::set_task_captured_from(conn, task, None)?;
        }
        value => gtd::set_task_captured_from(conn, task, Some(value))?,
    }
    // Re-file, with the parent resolved above (`""` cleared it to `None`) —
    // and written **last**, after `captured_from`, the one writer left
    // whose argument is validated inside its setter: a durable pointer a
    // consumer cites must not be re-filed by a call that then fails and
    // reports nothing landed (found on review).
    if let Some(parent) = parent {
        if parent.is_none() {
            // `project: ""` on a task already under nothing is the "no
            // project is right" acknowledgement, over this surface too.
            gtd::mark_detachment_reviewed(conn, task)?;
        }
        gtd::set_task_parent_id_by(conn, task, parent.as_deref(), &who)?;
    }

    // `task_json`, not a second literal. The reason this response echoes
    // `waiting_on` at all — a caller cannot otherwise tell a successful set
    // from a silently ignored one, because the field is a fact rather than a
    // column — is exactly as true of `about`, and the hand-written copy
    // omitted it. `about_remove` on a task that was never filed there updates
    // nothing and reports `updated`, so the echo is the only way a caller
    // learns the unfiling did not happen. One renderer means the two
    // responses cannot drift again.
    let today = chrono::Utc::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();
    let updated = gtd::get_task(conn, task)?;
    let task = updated.as_ref().map(|t| task_json(t, &today));
    let out = json!({ "v": 1, "status": "updated", "task": task });
    Ok(with_evidence_status(
        out,
        updated.is_some_and(|t| t.evidence_off),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mecha_graph_core::db::open_memory;
    use mecha_graph_core::graph::{upsert_node, Node};

    /// A recent "not ready" is believed, so a server mid-load does not cost
    /// every `kg_search` the probe budget — and it expires, so a server that
    /// came up is used again. The only test touching `LAST_NOT_READY`.
    #[test]
    fn a_recent_not_ready_is_remembered_and_expires() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { return };
                let mut buf = [0u8; 1024];
                let _ = conn.read(&mut buf);
                let body = r#"{"status":"ok"}"#;
                let _ = write!(
                    conn,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let mut e = embed::Embedder::default();
        e.base_url = format!("http://127.0.0.1:{port}");

        *LAST_NOT_READY.lock().unwrap() = Some(std::time::Instant::now());
        assert!(!embedder_ready(&e), "a fresh 'not ready' is believed");

        // `Instant` counts from boot: on a machine up for less than the
        // window there is no instant old enough, and setting `None` would
        // test the no-memo branch while passing as if it tested expiry
        // (found on review). Said, and skipped.
        let Some(past) = std::time::Instant::now()
            .checked_sub(NOT_READY_MEMO + std::time::Duration::from_secs(1))
        else {
            eprintln!("skipping the expiry half: uptime is shorter than NOT_READY_MEMO");
            return;
        };
        *LAST_NOT_READY.lock().unwrap() = Some(past);
        assert!(embedder_ready(&e), "an expired one is probed again");
        assert!(LAST_NOT_READY.lock().unwrap().is_none());
    }

    #[test]
    fn episode_upsert_is_idempotent_on_source_id() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("nadia", "person", "Nadia")).unwrap();

        let args = json!({
            "kind": "episode", "source": "agent:mecha", "source_id": "sess-1",
            "body": "Worked with Nadia on the pilot analysis.",
            "occurred_at": "2026-08-05 12:00:00",
            "tags": ["mecha-session"]
        });
        let v = kg_upsert(&conn, &args).unwrap();
        assert_eq!(v["status"], "inserted");
        assert_eq!(v["entities_linked"], 1, "alias scan links Nadia");
        let id = v["episode_id"].as_i64().unwrap();
        let tags = episode::tags_for(&conn, id).unwrap();
        assert_eq!(tags, vec!["mecha-session"]);

        // Same source_id, same body: a no-op, not a duplicate.
        let v2 = kg_upsert(&conn, &args).unwrap();
        assert_eq!(v2["status"], "unchanged");
        assert_eq!(v2["episode_id"].as_i64().unwrap(), id);

        // Same source_id, new body: an update in place.
        let mut args3 = args.clone();
        args3["body"] = json!("Worked with Nadia on the pilot analysis. Decided on mixed models.");
        let v3 = kg_upsert(&conn, &args3).unwrap();
        assert_eq!(v3["status"], "updated");
        assert_eq!(v3["episode_id"].as_i64().unwrap(), id);
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM episode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "re-upserts must never duplicate the episode");
    }

    #[test]
    fn agent_confidence_never_accepts_or_corroborates_a_fact() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p1", "person", "Fixture One")).unwrap();
        let uid = fact::assert_fact(
            &conn,
            "p1",
            "uses",
            None,
            Some("kiln"),
            "Uses a kiln.",
            None,
            None,
            0.7,
            "manual",
        )
        .unwrap();
        let before = fact::get_fact_by_uid(&conn, &uid).unwrap().unwrap();
        for confidence in [0.89, 0.9, 1.0] {
            let result = kg_upsert(
                &conn,
                &json!({
                    "source": "agent:fixture", "subject": "Fixture One", "predicate": "uses",
                    "object_value": "kiln", "statement": "Uses a kiln.", "confidence": confidence
                }),
            )
            .unwrap();
            assert_eq!(result["status"], "staged", "{confidence}");
            assert!(result.get("fact_uid").is_none());
            let pending = fact::pending_candidates(&conn, 10).unwrap();
            let c = pending
                .iter()
                .find(|c| Some(c.id) == result["candidate_id"].as_i64())
                .unwrap();
            assert_eq!(c.confidence, Some(confidence));
            assert!(c.fact_uid.is_none());
        }
        let after = fact::get_fact_by_uid(&conn, &uid).unwrap().unwrap();
        assert_eq!(after.observation_count, before.observation_count);
        assert_eq!(after.confidence, before.confidence);
        assert_eq!(fact::observations_for_fact(&conn, &uid).unwrap().len(), 1);
    }

    #[test]
    fn an_episodeless_agent_proposal_cannot_supply_its_own_shadow_prior() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p1", "person", "Fixture One")).unwrap();
        let result = kg_upsert(
            &conn,
            &json!({
                "kind": "fact", "source": "agent:fixture", "subject": "Fixture One",
                "predicate": "uses", "object_value": "kiln",
                "statement": "Fixture One uses a kiln.", "confidence": 0.99
            }),
        )
        .unwrap();
        assert_eq!(result["status"], "staged");
        let report = mecha_graph_core::precheck::precheck_pending(&conn, None, false).unwrap();
        assert_eq!(report.shadow_minted, 1);
        let uid: String = conn
            .query_row(
                "SELECT fact_uid FROM fact_candidate WHERE id=?1 AND status='shadow'",
                [result["candidate_id"].as_i64().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        let f = fact::get_fact_by_uid(&conn, &uid).unwrap().unwrap();
        assert!(f.is_shadow());
        assert_eq!(f.episode_id, None);
        assert_eq!(f.extractor.as_deref(), Some("agent:fixture"));
        assert_eq!(
            fact::observations_for_fact(&conn, &uid).unwrap()[0].confidence,
            Some(0.99)
        );
        assert_eq!((f.observation_count, f.confidence), (0, 0.5));
    }

    #[test]
    fn a_caller_cannot_name_itself_a_structured_source() {
        for name in ["manual", "cv", "attendee", "maildomain", "notebook"] {
            let conn = open_memory().unwrap();
            upsert_node(&conn, &Node::new("rowan-1", "person", "Rowan Ellery")).unwrap();
            let v = kg_upsert(
                &conn,
                &json!({
                    "source": name, "subject": "Rowan Ellery", "predicate": "uses",
                    "object_value": "a lathe", "statement": "Rowan uses a lathe.",
                    "confidence": 0.95
                }),
            )
            .unwrap();
            assert_eq!(v["status"], "staged", "{name}");
            let candidate = v["candidate_id"].as_i64().unwrap();
            let pending = fact::pending_candidates(&conn, 1).unwrap();
            assert_eq!(pending[0].id, candidate);
            assert_eq!(pending[0].proposed_by, Some(format!("agent:{name}")));
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM fact", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                0
            );
            // A later, independent auto decision still carries agent provenance.
            fact::accept_candidate_opts(&conn, candidate, false, false).unwrap();
            let (id, extractor): (i64, String) = conn
                .query_row("SELECT id, extractor FROM fact", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!(extractor, format!("agent:{name}"));
            let support = mecha_graph_core::trust::support_for(&conn, id).unwrap();
            assert_eq!(support.tier, mecha_graph_core::trust::Tier::Unverified);
            assert!(!support.structured);
        }
    }

    #[test]
    fn an_episode_written_through_the_door_is_no_sighting_under_any_source_name() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("rowan-1", "person", "Rowan Ellery")).unwrap();
        let through_door = kg_upsert(
            &conn,
            &json!({
                "kind": "episode", "source": "calendar.event", "source_id": "e1",
                "body": "Rowan Ellery uses a lathe.",
                "occurred_at": "2026-08-05 12:00:00",
                "meta": { "via": "import" }
            }),
        )
        .unwrap()["episode_id"]
            .as_i64()
            .unwrap();
        let (imported, _) = episode::upsert_episode(
            &conn,
            &episode::Episode {
                id: 0,
                uid: String::new(),
                source: "slack.thread".into(),
                source_id: "e2".into(),
                source_ref: None,
                body: "Rowan Ellery uses a drill.".into(),
                occurred_at: "2026-08-06 12:00:00".into(),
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
        let mut origins = Vec::new();
        for ep in [through_door, imported] {
            let cand = fact::propose_fact(
                &conn,
                &fact::ProposedFact {
                    subject: "Rowan Ellery".into(),
                    predicate: "uses".into(),
                    object_value: Some(format!("tool {ep}")),
                    statement: format!("Rowan uses tool {ep}."),
                    ..Default::default()
                },
                "llm",
                Some(ep),
            )
            .unwrap();
            fact::accept_candidate_opts(&conn, cand, false, false).unwrap();
            let id: i64 = conn
                .query_row("SELECT MAX(id) FROM fact", [], |r| r.get(0))
                .unwrap();
            origins.push(
                mecha_graph_core::trust::support_for(&conn, id)
                    .unwrap()
                    .origins,
            );
        }
        assert_eq!(
            origins,
            [0, 1],
            "the stamp wins; an importer's episode counts"
        );
    }

    #[test]
    fn saved_ids_follow_merges_on_reads_only() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("rowan-1", "person", "Rowan Ellery")).unwrap();
        // The slug also becomes an alias. Only the id lookup reports a redirect.
        upsert_node(&conn, &Node::new("rowan", "person", "Rowan")).unwrap();
        graph::merge_nodes(&conn, "rowan-1", "rowan").unwrap();

        for query in ["rowan", "rowan-1", "Rowan"] {
            let entity = json!({ "entity": query });
            for (out, key) in [
                (
                    kg_entity(&conn, &json!({ "name_or_id": query })).unwrap(),
                    "node",
                ),
                (kg_related(&conn, &json!({ "id": query })).unwrap(), "root"),
                (kg_timeline(&conn, &entity).unwrap(), "entity"),
                (kg_task_list(&conn, &entity).unwrap(), "entity"),
                (kg_pending(&conn, &entity).unwrap(), "entity"),
                (
                    kg_verify(&conn, &json!({ "node": query })).unwrap(),
                    "entity",
                ),
            ] {
                if query == "rowan" {
                    assert_eq!(out["redirected_from"], "rowan", "{out}");
                    assert_eq!(out[key]["id"], "rowan-1", "{out}");
                } else {
                    assert!(out.get("redirected_from").is_none(), "{out}");
                }
            }
        }
        for remove in [false, true] {
            let err = kg_upsert(
                &conn,
                &json!({
                    "kind": "alias", "node_id": "rowan", "alias": "rowan", "remove": remove
                }),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("merged into rowan-1"), "{err}");
        }
    }

    #[test]
    fn alias_upsert_removes_with_the_remove_flag() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("rowan-1", "person", "Rowan Ellery")).unwrap();

        // Add, then remove — the round trip of a conflation repair.
        let v = kg_upsert(
            &conn,
            &json!({ "kind": "alias", "node_id": "rowan-1", "alias": "rowan" }),
        )
        .unwrap();
        assert_eq!(v["status"], "alias_added");

        let v = kg_upsert(
            &conn,
            &json!({ "kind": "alias", "node_id": "rowan-1", "alias": "rowan", "remove": true }),
        )
        .unwrap();
        assert_eq!(v["status"], "alias_removed");
        assert_eq!(v["removed"], true);
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM node_alias WHERE node_id = 'rowan-1' AND alias = 'rowan'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "the alias row must actually be gone");

        // Removing what is already gone reports the truth, not an error —
        // the caller asked for it to be absent, and it is.
        let v = kg_upsert(
            &conn,
            &json!({ "kind": "alias", "node_id": "rowan-1", "alias": "rowan", "remove": true }),
        )
        .unwrap();
        assert_eq!(v["status"], "alias_absent");
        assert_eq!(v["removed"], false);
    }

    #[test]
    fn episode_upsert_validates_its_inputs() {
        let conn = open_memory().unwrap();
        // No body.
        let e = kg_upsert(
            &conn,
            &json!({
                "kind": "episode", "source": "agent:mecha", "source_id": "s"
            }),
        );
        assert!(e.is_err());
        // No source_id: without the idempotence key every retry would duplicate.
        let e = kg_upsert(
            &conn,
            &json!({
                "kind": "episode", "source": "agent:mecha", "body": "text"
            }),
        );
        assert!(e.is_err());
        // Invalid sensitivity tier.
        let e = kg_upsert(
            &conn,
            &json!({
                "kind": "episode", "source": "agent:mecha", "source_id": "s",
                "body": "text", "sensitivity": "nonsense"
            }),
        );
        assert!(e.is_err());
        // Nothing landed from any of the failures.
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM episode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn episode_lands_unextracted_so_the_review_queue_gets_its_beliefs() {
        let conn = open_memory().unwrap();
        let v = kg_upsert(
            &conn,
            &json!({
                "kind": "episode", "source": "agent:mecha", "source_id": "sess-2",
                "body": "Decided the eval judge stays on gemma26."
            }),
        )
        .unwrap();
        let id = v["episode_id"].as_i64().unwrap();
        // The staging guardrail for kind=episode is the extraction pipeline:
        // the episode must be visible to the extractor (no extract_state row),
        // so its beliefs become candidates that wait for review.
        let extracted: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM extract_state WHERE episode_id = ?1",
                mecha_graph_core::rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(extracted, 0, "a fresh agent episode awaits extraction");
    }

    #[test]
    fn work_events_are_call_metadata_and_do_not_move_a_task() {
        let conn = open_memory().unwrap();
        let id = kg_task_create(&conn, &json!({"name":"Count tiles"})).unwrap()["id"].clone();
        let tools = tool_definitions();
        let update = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "kg_task_update")
            .unwrap();
        assert_eq!(update["_meta"]["mecha-factory.ai/work-event"], 1);
        assert!(!update["inputSchema"].to_string().contains("work-event"));
        // Old calls still work. Model arguments cannot set call metadata.
        let mut params = json!({"name":"kg_task_update", "arguments":{"task": id,"status":"next",
            "_meta":{(WORK_EVENT):{}}}});
        let call = |p: &Value| handle_tool_call(&conn, &embed::Embedder::default(), p).unwrap();
        assert_eq!(call(&params)["isError"], false);
        params["_meta"] = json!({(WORK_EVENT): null});
        assert_eq!(call(&params)["isError"], false, "null is absent");
        let event = json!({"kind":"brief_approved", "event_id":"event-7", "item_id":"item-3",
                     "changed_fields":["steps","goes_to"], "at":"2026-04-01T01:02:03Z"});
        params["_meta"] = json!({(WORK_EVENT):event});
        params["arguments"]["status"] = json!("done");
        assert_eq!(call(&params)["isError"], true);
        params["arguments"] =
            json!({"task":id, "status":null, "notes":null, "actor":"mecha", "surface":"web"});
        for _ in 0..2 {
            let reply = call(&params);
            assert_eq!(reply["isError"], false, "{reply}");
            assert_eq!(
                serde_json::from_str::<Value>(reply["content"][0]["text"].as_str().unwrap())
                    .unwrap(),
                json!({"recorded":"event-7"})
            );
        }
        // The same set in another order is the same event.
        params["_meta"][WORK_EVENT]["changed_fields"] = json!(["goes_to", "steps"]);
        assert_eq!(call(&params)["isError"], false);
        for (field, bad) in [
            ("item_id", json!("x".repeat(65))),
            ("at", json!("2999-04-01T01:02:03Z")),
            ("changed_fields", json!(["text"])),
            ("changed_fields", json!(["steps", "steps"])),
            ("changed_fields", json!(["preview"])), // same retry id, different event
            ("kind", json!("new_kind")),
            ("body", json!("words")),
            ("ask_id", json!("ask-1")),
            ("item_id", json!("two words")),
        ] {
            let mut invalid = params.clone();
            if bad != json!(["preview"]) {
                invalid["_meta"][WORK_EVENT]["event_id"] = json!("event-8");
            }
            invalid["_meta"][WORK_EVENT][field] = bad;
            assert_eq!(call(&invalid)["isError"], true);
        }
        let log = gtd::task_events(&conn, None).unwrap();
        assert_eq!(log.len(), 3);
        assert_eq!(log[1].to, "next");
        assert_eq!(log[2].kind, "brief_approved");
        assert_eq!(log[2].actor.as_deref(), Some("mecha"));
        assert_eq!(log[2].surface.as_deref(), Some("web"));
        assert_eq!(log[2].at, "2026-04-01 01:02:03");
        assert_eq!(
            log[2].changed_fields.as_ref().unwrap(),
            &["goes_to", "steps"]
        );
        assert_eq!(
            gtd::get_task(&conn, id.as_str().unwrap())
                .unwrap()
                .unwrap()
                .status,
            "next"
        );
    }

    #[test]
    fn tool_status_and_actor_claims_cannot_override_someday_or_a_removed_label() {
        use mecha_graph_core::projects;
        let c = open_memory().unwrap();
        let owner = gtd::Who {
            actor: Some("owner"),
            surface: Some("web"),
        };
        upsert_node(&c, &Node::new("peg", "area", "Wax spindle")).unwrap();
        projects::adopt(&c, "peg").unwrap();
        let t = gtd::create_task(&c, "Oil spindle", None, Some("peg"), None).unwrap();
        gtd::set_task_project_by(&c, &t, "", &owner).unwrap();
        for actor in ["harness", "model", "owner", "run"] {
            let attempt = json!({"task":t,"actor":actor,"project":"peg","status":"done","notes":"overwritten"});
            assert!(kg_task_update(&c, &attempt).is_err());
        }
        let row = gtd::get_task(&c, &t).unwrap().unwrap();
        assert_eq!(row.status, "inbox");
        assert!(row.notes.is_none());
        gtd::park_task(&c, &t, &row.last_activity_at, &owner).unwrap();
        let before = gtd::task_events(&c, Some(&t)).unwrap();
        let list = |a| kg_task_list(&c, &a).unwrap()["items"].clone();
        assert_eq!(list(json!({"include_closed":true})), json!([]));
        assert!(kg_task_update(
            &c,
            &json!({"task":t,"actor":"owner","surface":"web","status":"next"})
        )
        .is_err());
        kg_task_update(
            &c,
            &json!({"task":t,"actor":"owner","parked":false,"bring_back":true,"parked_at":""}),
        )
        .unwrap();
        let parked = list(json!({"include_parked":true}));
        assert_eq!(parked[0]["parked_by"], "owner");
        assert!(parked[0]["parked_at"].is_string());
        assert_eq!(parked[0]["status"], "inbox");
        assert_eq!(gtd::task_events(&c, Some(&t)).unwrap(), before);
    }

    #[test]
    fn all_tools_leave_owner_listings_untouched_even_with_extra_arguments() {
        use mecha_graph_core::projects;
        let conn = open_memory().unwrap();
        for id in ["spool", "pin"] {
            upsert_node(
                &conn,
                &Node::new(id, "project", &format!("Paper wheel {id}")),
            )
            .unwrap();
        }
        projects::adopt(&conn, "spool").unwrap();
        projects::set_layout(&conn, "spool", "checklist").unwrap();
        projects::pin(&conn, "spool", 1).unwrap();
        let task = gtd::create_task(&conn, "Trim thread", None, Some("spool"), None).unwrap();
        let snapshot = || {
            conn.query_row("SELECT json_group_array(json_array(node_id,listed_at,rank,layout,status)) FROM project_detail",[],|r|r.get::<_,String>(0)).unwrap()
        };
        let before = snapshot();
        let candidate = kg_upsert(
            &conn,
            &json!({"subject":"Paper wheel pin","statement":"Pin turns."}),
        )
        .unwrap();
        let embedder = embed::Embedder::default();
        for tool in tool_definitions().as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            let mut args = match name {
                "kg_search" => json!({"query":"Paper wheel","as_of":"2026-10-01"}),
                "kg_entity" => json!({"name_or_id":"spool"}),
                "kg_timeline" => json!({"entity":"spool"}),
                "kg_notes" | "kg_pending" | "kg_shadow_queue" | "kg_task_list" => json!({}),
                "kg_upsert" => {
                    json!({"kind":"fact","subject":"Paper wheel spool","statement":"Spool turns."})
                }
                "kg_related" => json!({"id":"spool"}),
                "kg_verify" => json!({"node":"spool"}),
                "kg_verdict" => {
                    json!({"candidate_id":candidate["candidate_id"],"mechanism":"test","verdict":"accept"})
                }
                "kg_task_create" => json!({"name":"Cut cord","project":"pin","actor":"model"}),
                "kg_task_update" => {
                    json!({"task":task,"project":"pin","actor":"run","surface":"web"})
                }
                _ => panic!("exercise new tool {name}"),
            };
            for key in [
                "rank",
                "layout",
                "listed_at",
                "project_rank",
                "project_layout",
                "project_listed",
            ] {
                assert!(tool["inputSchema"]["properties"].get(key).is_none());
            }
            for (key, value) in [
                ("rank", json!(99)),
                ("layout", json!("list")),
                ("listed_at", json!("now")),
                ("project_rank", json!(99)),
                ("project_layout", json!("list")),
                ("project_listed", json!(true)),
                ("node_id", json!("spool")),
                ("archive", json!(true)),
                ("pin", json!(7)),
                ("unpin", json!(true)),
                ("parked_at", json!("now")),
                ("parked_by", json!("owner")),
                ("park", json!(true)),
                ("bring_back", json!(true)),
            ] {
                args[key] = value;
            }
            let out =
                handle_tool_call(&conn, &embedder, &json!({"name":name,"arguments":args})).unwrap();
            assert_eq!(out["isError"], false, "{name} {out}");
            assert_eq!(snapshot(), before, "{name}");
            assert_eq!(conn.query_row("SELECT count(*) FROM task_detail WHERE parked_at IS NOT NULL OR parked_by IS NOT NULL",[],|r|r.get::<_,usize>(0)).unwrap(),0,"{name}");
        }
        let log = gtd::task_events(&conn, None).unwrap();
        let projects: Vec<_> = log
            .iter()
            .filter(|e| e.kind == "project")
            .map(|e| (e.to.as_str(), e.actor.as_deref(), e.surface.as_deref()))
            .collect();
        assert_eq!(
            &projects[1..],
            &[
                ("applied", Some("model"), Some("mcp")),
                ("changed", Some("run"), Some("web"))
            ]
        );
    }

    #[test]
    fn board_and_echo_read_rank_only_for_listed_parents() {
        use mecha_graph_core::projects;
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("coil", "area", "Green spindle")).unwrap();
        let made = kg_task_create(&conn, &json!({"name":"Test coil","project":"coil"})).unwrap();
        assert_eq!(made["task"]["project_listed"], false);
        assert_eq!(made["task"]["project_id"], "coil");
        assert_eq!(made["task"]["project_rank"], Value::Null);
        projects::adopt(&conn, "coil").unwrap();
        projects::set_layout(&conn, "coil", "checklist").unwrap();
        projects::pin(&conn, "coil", 1).unwrap();
        let list = kg_task_list(&conn, &json!({})).unwrap();
        let row = &list["items"][0];
        assert_eq!(row["project_listed"], true);
        assert_eq!(row["project_rank"], 1);
        assert_eq!(row["project_layout"], "checklist");
        let edit = kg_task_update(
            &conn,
            &json!({"task":made["id"],"project":"","actor":"owner","surface":"web"}),
        )
        .unwrap();
        assert_eq!(edit["task"]["project_listed"], false);
        assert_eq!(edit["task"]["project_layout"], Value::Null);
        let e = gtd::task_events(&conn, None).unwrap().pop().unwrap();
        assert_eq!(
            (e.to.as_str(), e.actor.as_deref(), e.surface.as_deref()),
            ("cleared", Some("owner"), Some("web"))
        );
    }

    #[test]
    fn the_task_tools_do_not_offer_a_model_the_log_words() {
        let listed = tool_definitions().to_string();
        assert!(listed.contains("kg_task_update"), "the list is the tools'");
        for word in ["\"actor\"", "\"surface\""] {
            assert!(!listed.contains(word), "{word} is in a tool's schema");
        }
    }

    /// A change through the task tools is logged under this server's door,
    /// with the caller's words where it gave any, and a word that is not a
    /// plain label refuses the call before anything is written.
    #[test]
    fn the_task_tools_log_each_change_with_what_the_caller_said() {
        let conn = open_memory().unwrap();
        let id = kg_task_create(&conn, &json!({ "name": "Renew the domain" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        kg_task_update(
            &conn,
            &json!({ "task": id, "status": "next", "actor": "owner", "surface": "web" }),
        )
        .unwrap();
        // A call that changes no status writes no line.
        kg_task_update(&conn, &json!({ "task": id, "due": "2026-08-17" })).unwrap();
        let said: Vec<(String, Option<String>, Option<String>)> =
            gtd::task_events(&conn, Some(&id))
                .unwrap()
                .into_iter()
                .map(|e| (e.to, e.actor, e.surface))
                .collect();
        assert_eq!(
            said,
            vec![
                ("inbox".to_string(), None, Some("mcp".to_string())),
                (
                    "next".to_string(),
                    Some("owner".to_string()),
                    Some("web".to_string())
                ),
            ]
        );

        for bad in [json!("The Owner"), json!(7)] {
            let e = kg_task_update(
                &conn,
                &json!({ "task": id, "status": "done", "due": "2026-09-01", "actor": bad }),
            )
            .unwrap_err()
            .to_string();
            assert!(e.contains("nothing was changed"), "{e}");
            let e = kg_task_create(&conn, &json!({ "name": "x", "surface": bad }))
                .unwrap_err()
                .to_string();
            assert!(e.contains("no task was created"), "{e}");
        }
        let board = kg_task_list(&conn, &json!({})).unwrap();
        let items = board["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "a refused create made no task");
        assert_eq!(items[0]["status"], "next");
        assert_eq!(items[0]["due_at"], "2026-08-17");
    }

    #[test]
    fn task_fields_round_trip_and_filter() {
        let conn = open_memory().unwrap();
        let made = kg_task_create(&conn, &json!({
            "name": "Check the gauge", "status": "working", "notes": "  read twice\n", "now": true
        })).unwrap();
        let task = &made["task"];
        assert_eq!(task["status"], "working");
        assert_eq!(task["notes"], "  read twice\n");
        assert_eq!(task["now"], true);
        let other = kg_task_create(&conn, &json!({"name":"Check the latch"})).unwrap();
        assert!(other["task"]["notes"].is_null());
        assert_eq!(other["task"]["now"], false);
        let list = |args| kg_task_list(&conn, &args).unwrap()["items"].clone();
        assert_eq!(list(json!({})).as_array().unwrap().len(), 2);
        assert_eq!(list(json!({"statuses": []})), list(json!({})));
        assert_eq!(list(json!({"now": true})), json!([task]));
        assert_eq!(list(json!({"now": false})), json!([other["task"]]));
        let old = ["next", "inbox", "scheduled", "waiting", "done", "dropped"];
        assert_eq!(list(json!({"statuses": old})), json!([other["task"]]));
        let edit = kg_task_update(
            &conn,
            &json!({
                "task": made["id"], "status": "next", "notes": "", "now": false
            }),
        )
        .unwrap();
        assert_eq!(edit["task"]["status"], "next");
        assert!(edit["task"]["notes"].is_null());
        assert_eq!(edit["task"]["now"], false);
        assert_eq!(list(json!({"now":true})), json!([]));
    }

    #[test]
    fn task_shape_and_lane_round_trip_and_log_who() {
        let conn = open_memory().unwrap();
        let made = kg_task_create(
            &conn,
            &json!({
                "name":"Count lamps", "shape":"list-item", "lane":"yours",
                "actor":"lamp", "surface":"crate"
            }),
        )
        .unwrap();
        assert_eq!(made["task"]["shape"], "list-item");
        assert_eq!(made["task"]["lane"], "yours");
        let edit = kg_task_update(
            &conn,
            &json!({
                "task":made["id"], "shape":"look-up", "lane":"mecha"
            }),
        )
        .unwrap();
        assert_eq!(edit["task"]["shape"], "look-up");
        assert_eq!(edit["task"]["lane"], "mecha");
        let unchanged = kg_task_update(
            &conn,
            &json!({
                "task":made["id"], "shape":null, "lane":null
            }),
        )
        .unwrap();
        assert_eq!(unchanged["task"], edit["task"]);
        let board = kg_task_list(&conn, &json!({})).unwrap();
        assert_eq!(board["items"], json!([edit["task"]]));

        let events = gtd::task_events(&conn, None).unwrap();
        assert_eq!(events.len(), 5);
        for (i, kind, first, second) in [
            (1, "shape", "list-item", "look-up"),
            (2, "lane", "yours", "mecha"),
        ] {
            let initial = &events[i];
            assert_eq!(initial.kind, kind);
            assert_eq!(initial.from, None);
            assert_eq!(initial.to, first);
            assert_eq!(initial.actor.as_deref(), Some("lamp"));
            assert_eq!(initial.surface.as_deref(), Some("crate"));
            let correction = &events[i + 2];
            assert_eq!(correction.kind, kind);
            assert_eq!(correction.from.as_deref(), Some(first));
            assert_eq!(correction.to, second);
            assert_eq!(correction.actor, None);
            assert_eq!(correction.surface.as_deref(), Some("mcp"));
        }
    }

    #[test]
    fn task_board_distinguishes_unread_and_future_words() {
        let conn = open_memory().unwrap();
        let made = kg_task_create(
            &conn,
            &json!({"name":"Sort crates", "shape":null, "lane":null}),
        )
        .unwrap();
        for key in ["shape", "lane"] {
            assert_eq!(made["task"].get(key), Some(&Value::Null));
        }
        conn.execute("UPDATE task_detail SET shape = 'gasket', lane = 'lamp'", [])
            .unwrap();
        let board = kg_task_list(&conn, &json!({})).unwrap();
        assert_eq!(board["items"][0]["shape"], "unknown");
        assert_eq!(board["items"][0]["lane"], "unknown");
        // The board's own row sent back changes nothing.
        kg_task_update(
            &conn,
            &json!({"task":made["id"], "shape":"unknown", "lane":"unknown"}),
        )
        .unwrap();
        let kept: String = conn
            .query_row("SELECT shape FROM task_detail", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, "gasket");
        kg_task_update(&conn, &json!({"task":made["id"], "shape":"decide"})).unwrap();
        let old: String = conn
            .query_row(
                "SELECT from_status FROM task_event WHERE kind = 'shape'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old, "gasket");
    }

    #[test]
    fn task_fields_null_notes_preserve_owner_text_on_a_status_move() {
        let conn = open_memory().unwrap();
        let made = kg_task_create(
            &conn,
            &json!({"name":"Check latch", "notes":"Retest", "now":true}),
        )
        .unwrap();
        let edit = kg_task_update(
            &conn,
            &json!({"task":made["id"], "status":"next", "notes":null}),
        )
        .unwrap();
        assert_eq!(edit["task"]["status"], "next");
        assert_eq!(edit["task"]["notes"], "Retest");
        let edit = kg_task_update(
            &conn,
            &json!({"task":made["id"], "status":"working", "notes":null, "now":null}),
        )
        .unwrap();
        assert_eq!(edit["task"]["status"], "working");
        assert_eq!(edit["task"]["notes"], "Retest");
        assert_eq!(edit["task"]["now"], true);
        assert_eq!(gtd::task_events(&conn, None).unwrap().len(), 5);
    }

    #[test]
    fn task_fields_nulls_use_defaults_on_create_and_do_not_filter() {
        let conn = open_memory().unwrap();
        let made = kg_task_create(
            &conn,
            &json!({"name":"Check latch", "notes":null, "now":null}),
        )
        .unwrap();
        assert!(made["task"]["notes"].is_null());
        assert_eq!(made["task"]["now"], false);
        let board = kg_task_list(&conn, &json!({"now":null})).unwrap();
        assert_eq!(board["items"], json!([made["task"]]));
    }

    #[test]
    fn task_schemas_offer_the_same_statuses_as_the_board() {
        let tools = tool_definitions();
        for name in ["kg_task_create", "kg_task_update", "kg_task_list"] {
            let tool = tools
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == name)
                .unwrap();
            let props = &tool["inputSchema"]["properties"];
            assert_eq!(props["now"]["type"], json!(["boolean", "null"]));
            if name == "kg_task_list" {
                assert_eq!(
                    props["statuses"]["items"]["enum"],
                    json!(gtd::TASK_STATUSES)
                );
            } else {
                assert_eq!(props["status"]["enum"], json!(gtd::TASK_STATUSES));
                assert_eq!(props["shape"]["enum"], json!(gtd::TASK_SHAPES));
                assert_eq!(props["lane"]["enum"], json!(gtd::TASK_LANES));
                assert_eq!(props["notes"]["type"], json!(["string", "null"]));
            }
        }
    }

    #[test]
    fn task_field_errors_precede_writes_and_edits_use_the_status_actor() {
        let conn = open_memory().unwrap();
        let made = kg_task_create(&conn, &json!({"name":"Check latch"})).unwrap();
        for mut args in [
            json!({"now":"true"}),
            json!({"notes":42}),
            json!({"status":"later"}),
            json!({"shape":"crate", "lane":"shared"}),
            json!({"shape":"wait-for", "lane":"lamp"}),
            json!({"shape":true}),
            json!({"lane":[]}),
            json!({"lane":"unknown"}),
        ] {
            args["name"] = json!("Check panel");
            let refused = kg_task_create(&conn, &args).unwrap_err().to_string();
            assert!(refused.ends_with("no task was created"), "{refused}");
            args["task"] = made["id"].clone();
            args["due"] = json!("2030-01-01");
            let refused = kg_task_update(&conn, &args).unwrap_err().to_string();
            assert!(refused.ends_with("nothing was changed"), "{refused}");
        }
        assert!(kg_task_list(&conn, &json!({"now":1})).is_err());
        assert!(kg_task_list(&conn, &json!({"statuses":["later"]})).is_err());
        let board = gtd::list_tasks(&conn, true).unwrap();
        assert_eq!(board.len(), 1);
        assert!(board[0].due_at.is_none());
        kg_task_update(
            &conn,
            &json!({"task":made["id"], "status":"working",
            "notes":"Retest", "now":true, "actor":"agent", "surface":"test"}),
        )
        .unwrap();
        let events = gtd::task_events(&conn, None).unwrap();
        assert_eq!(events.len(), 4);
        for e in &events[1..] {
            assert_eq!(e.actor.as_deref(), Some("agent"));
            assert_eq!(e.surface.as_deref(), Some("test"));
        }
    }

    #[test]
    fn a_task_crosses_the_wire_and_comes_back_on_the_board() {
        let conn = open_memory().unwrap();
        let v = kg_task_create(
            &conn,
            &json!({ "name": "Renew the domain", "due": "2026-08-17", "context": "@email" }),
        )
        .unwrap();
        assert_eq!(v["status"], "created");
        assert_eq!(v["due_at"], "2026-08-17");
        let id = v["id"].as_str().unwrap().to_string();

        let board = kg_task_list(&conn, &json!({})).unwrap();
        let items = board["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], id.as_str());
        assert_eq!(items[0]["status"], "inbox", "capture lands uncommitted");
        assert_eq!(items[0]["context"], "@email");

        // done stamps completed_at; reopening clears it.
        let v = kg_task_update(&conn, &json!({ "task": id, "status": "done" })).unwrap();
        assert!(v["task"]["completed_at"].as_str().is_some());
        let v = kg_task_update(&conn, &json!({ "task": id, "status": "next" })).unwrap();
        assert!(v["task"]["completed_at"].is_null());

        // A closed task leaves the default board and returns with include_closed.
        kg_task_update(&conn, &json!({ "task": id, "status": "dropped" })).unwrap();
        let open = kg_task_list(&conn, &json!({})).unwrap();
        assert_eq!(open["items"].as_array().unwrap().len(), 0);
        let all = kg_task_list(&conn, &json!({ "include_closed": true })).unwrap();
        assert_eq!(all["items"].as_array().unwrap().len(), 1);
    }

    /// The board can now say *who* has the ball, which is what makes
    /// "waiting" mean something a person can act on.
    #[test]
    fn waiting_on_names_who_has_the_ball_and_refuses_a_stranger() {
        let conn = open_memory().unwrap();
        let id = kg_task_create(&conn, &json!({ "name": "get the signed copy" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // The agent node ships with the schema, so a task can be delegated on
        // a graph nobody has hand-populated.
        let v = kg_task_update(
            &conn,
            &json!({ "task": id, "status": "waiting", "waiting_on": "mecha" }),
        )
        .unwrap();
        assert_eq!(v["task"]["status"], "waiting");
        assert_eq!(
            v["task"]["waiting_on"], "mecha",
            "reported back, or a caller cannot tell a set from a no-op"
        );

        // Typo protection, exactly as `project` has: an unknown name is an
        // error rather than a new node. Without this, "waiting on Nadai"
        // quietly becomes a person.
        let err = kg_task_update(&conn, &json!({ "task": id, "waiting_on": "Nadai" }));
        assert!(err.is_err(), "an unknown name must not mint a node");
        assert!(format!("{:#}", err.unwrap_err()).contains("no node matches"));

        // The failed set left the previous answer standing rather than
        // half-clearing it.
        let board = kg_task_list(&conn, &json!({})).unwrap();
        assert_eq!(board["items"][0]["waiting_on"], "mecha");

        // "" clears, on the same tri-state the other fields speak.
        let v = kg_task_update(&conn, &json!({ "task": id, "waiting_on": "" })).unwrap();
        assert!(v["task"]["waiting_on"].is_null());
    }

    /// One live claim about who owes a task, however many times it moves.
    /// The old belief is invalidated rather than deleted — who *used* to have
    /// it is the history a bi-temporal store exists for.
    #[test]
    fn re_pointing_waiting_on_leaves_exactly_one_live_fact() {
        let conn = open_memory().unwrap();
        let id = kg_task_create(&conn, &json!({ "name": "t" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        let person = mecha_graph_core::graph::Node::new("person-x", "person", "Nadia");
        mecha_graph_core::graph::upsert_node(&conn, &person).unwrap();

        kg_task_update(&conn, &json!({ "task": id, "waiting_on": "Nadia" })).unwrap();
        kg_task_update(&conn, &json!({ "task": id, "waiting_on": "mecha" })).unwrap();

        let live: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fact
                  WHERE subject_id = ?1 AND predicate = 'waiting_on'
                    AND valid_to IS NULL AND invalidated_at IS NULL",
                mecha_graph_core::rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            live, 1,
            "two live claims about who owes this is not a state"
        );

        let all: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fact WHERE subject_id = ?1 AND predicate = 'waiting_on'",
                mecha_graph_core::rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(all, 2, "and the first one is history, not gone");
    }

    /// The link back to the conversation that worked a task — an attribute,
    /// because an edge to the session's episode would exist only for the runs
    /// the distiller judged worth remembering, and the runs it skips are
    /// exactly the ones a person half-remembers and wants to reopen.
    #[test]
    fn a_task_remembers_the_conversation_that_worked_it() {
        let conn = open_memory().unwrap();
        let id = kg_task_create(&conn, &json!({ "name": "t" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        assert!(
            kg_task_list(&conn, &json!({})).unwrap()["items"][0]["session"].is_null(),
            "a task nobody has worked names no conversation"
        );

        let v = kg_task_update(
            &conn,
            &json!({ "task": id, "session": "20260826T101804-476080dd" }),
        )
        .unwrap();
        assert_eq!(v["task"]["session"], "20260826T101804-476080dd");
        // And on the board, which is what a row renders from.
        let board = kg_task_list(&conn, &json!({})).unwrap();
        assert_eq!(board["items"][0]["session"], "20260826T101804-476080dd");

        // "" clears, like every other field on this tool.
        let v = kg_task_update(&conn, &json!({ "task": id, "session": "" })).unwrap();
        assert!(v["task"]["session"].is_null());
    }

    /// The way back to what asked for the task, across the wire.
    ///
    /// Capture and update both take it, because the two capture paths differ:
    /// `mecha mail task` knows the thread as it creates the task, while a run
    /// that discovers the source later fills it in.
    #[test]
    fn a_task_remembers_what_asked_for_it() {
        let conn = open_memory().unwrap();
        let mail = json!({
            "kind": "mail", "account": "ostrander", "id": "thread-19a2f",
            "label": "SAS 2027 award nominations", "at": "2026-08-11T14:02:00Z",
        });

        // Set at capture — the mail path, where the thread is in hand.
        let id = kg_task_create(
            &conn,
            &json!({ "name": "Decide on the nominations", "captured_from": mail }),
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let board = kg_task_list(&conn, &json!({})).unwrap();
        assert_eq!(board["items"][0]["captured_from"]["kind"], "mail");
        assert_eq!(board["items"][0]["captured_from"]["id"], "thread-19a2f");
        assert_eq!(board["items"][0]["captured_from"]["account"], "ostrander");

        // A task typed into the board carries nothing, and the row says so
        // with a null rather than a `{"kind": "manual"}` that opens nothing.
        let plain = kg_task_create(&conn, &json!({ "name": "buy milk" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let board = kg_task_list(&conn, &json!({})).unwrap();
        let plain_row = board["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == plain.as_str())
            .unwrap();
        assert!(plain_row["captured_from"].is_null());

        // Filled in later, and reported back — a caller cannot otherwise tell
        // a successful set from a silently-ignored one.
        let v = kg_task_update(
            &conn,
            &json!({ "task": plain, "captured_from": {"kind": "session", "id": "20260826T101804-476080dd"} }),
        )
        .unwrap();
        assert_eq!(v["task"]["captured_from"]["kind"], "session");

        // `""` clears, like every other field on this tool. `null` cannot:
        // an absent key deserialises to exactly that, so omitting the field
        // would wipe the pointer on every unrelated status change.
        let v = kg_task_update(&conn, &json!({ "task": id, "status": "next" })).unwrap();
        assert_eq!(
            v["task"]["captured_from"]["id"], "thread-19a2f",
            "moving a task must not forget where it came from"
        );
        let v = kg_task_update(&conn, &json!({ "task": id, "captured_from": "" })).unwrap();
        assert!(v["task"]["captured_from"].is_null());

        // A copy is refused at the tool boundary too — the graph holds a
        // pointer at other people's words, never the words.
        assert!(kg_task_create(
            &conn,
            &json!({ "name": "x", "captured_from": {"kind": "mail", "account": "a", "id": "t", "body": "Dear Ada, …"} })
        )
        .is_err());
    }

    /// `@owner` is how a harness hands work back without carrying the
    /// owner's name around — and a graph with no owner says so rather than
    /// silently naming nobody.
    #[test]
    fn owner_is_addressable_without_knowing_the_owners_name() {
        let conn = open_memory().unwrap();
        let id = kg_task_create(&conn, &json!({ "name": "t" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        let err = kg_task_update(&conn, &json!({ "task": id, "waiting_on": "@owner" }));
        assert!(err.is_err(), "no owner set is a named failure, not a no-op");
        assert!(format!("{:#}", err.unwrap_err()).contains("no owner set"));

        let me = mecha_graph_core::graph::Node::new("person-me", "person", "Ada");
        mecha_graph_core::graph::upsert_node(&conn, &me).unwrap();
        mecha_graph_core::graph::set_owner(&conn, "person-me").unwrap();

        let v = kg_task_update(&conn, &json!({ "task": id, "waiting_on": "@owner" })).unwrap();
        assert_eq!(v["task"]["waiting_on"], "Ada");
    }

    /// The agent is not a person, and the distinction is the point: a task
    /// waits on `mecha` without `mecha` turning up in every people-shaped
    /// view, because responsibility does not transfer to it.
    #[test]
    fn the_agent_node_ships_and_is_not_a_person() {
        let conn = open_memory().unwrap();
        let kind: String = conn
            .query_row(
                "SELECT node_type FROM nodes WHERE id = 'agent-mecha'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kind, "agent");
    }

    #[test]
    fn schedule_edits_are_tri_state_and_dates_bounce_garbage() {
        let conn = open_memory().unwrap();
        let v = kg_task_create(&conn, &json!({ "name": "t", "due": "2026-09-01" })).unwrap();
        let id = v["id"].as_str().unwrap().to_string();

        // Absent field: untouched. Empty string: cleared.
        let v = kg_task_update(&conn, &json!({ "task": id, "defer": "2026-08-20" })).unwrap();
        assert_eq!(
            v["task"]["due_at"], "2026-09-01",
            "due survives a defer-only edit"
        );
        assert_eq!(v["task"]["defer_until"], "2026-08-20");
        let v = kg_task_update(&conn, &json!({ "task": id, "due": "" })).unwrap();
        assert!(v["task"]["due_at"].is_null(), "\"\" clears");
        assert_eq!(v["task"]["defer_until"], "2026-08-20", "defer untouched");

        // parse_due guards both entry points: bounce, don't store garbage.
        assert!(kg_task_create(&conn, &json!({ "name": "x", "due": "someday" })).is_err());
        assert!(kg_task_update(&conn, &json!({ "task": id, "due": "someday" })).is_err());
        // And a bounced create leaves nothing behind.
        let board = kg_task_list(&conn, &json!({})).unwrap();
        assert_eq!(board["items"].as_array().unwrap().len(), 1);

        // Lifecycle guards: unknown status, unknown task.
        assert!(kg_task_update(&conn, &json!({ "task": id, "status": "finished" })).is_err());
        assert!(kg_task_update(&conn, &json!({ "task": "task-nope", "status": "done" })).is_err());
    }

    #[test]
    fn overdue_is_computed_against_today_not_stored() {
        let conn = open_memory().unwrap();
        kg_task_create(&conn, &json!({ "name": "late", "due": "2020-01-01" })).unwrap();
        kg_task_create(&conn, &json!({ "name": "future", "due": "2999-01-01" })).unwrap();
        let board = kg_task_list(&conn, &json!({})).unwrap();
        let items = board["items"].as_array().unwrap();
        let by_name = |n: &str| items.iter().find(|i| i["name"] == n).unwrap().clone();
        assert_eq!(by_name("late")["overdue"], true);
        assert_eq!(by_name("future")["overdue"], false);
    }

    /// An entity nobody has heard of is an ERROR, not an empty board.
    ///
    /// "No tasks for Ostrander" and "there is nobody here called Ostrander"
    /// are opposite findings, and the caller that cannot distinguish them
    /// will confidently report the first. Same shape as the unreadable store
    /// that must not read as an empty queue.
    #[test]
    fn an_unknown_entity_is_an_error_not_an_empty_board() {
        let conn = open_memory().unwrap();
        kg_task_create(&conn, &json!({ "name": "something" })).unwrap();
        let err = kg_task_list(&conn, &json!({ "entity": "Nobody At All" }));
        assert!(err.is_err(), "an unresolvable name must not answer with []");

        // And the real thing resolves, echoing who it resolved to so the
        // caller can see which of two same-named people it got.
        upsert_node(&conn, &Node::new("p-ostrander", "person", "Ostrander")).unwrap();
        let id = kg_task_create(&conn, &json!({ "name": "write it up" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        kg_task_update(&conn, &json!({ "task": id, "about_add": ["Ostrander"] })).unwrap();
        let board = kg_task_list(&conn, &json!({ "entity": "Ostrander" })).unwrap();
        assert_eq!(board["items"].as_array().unwrap().len(), 1);
        assert_eq!(board["entity"]["name"], "Ostrander");
        assert_eq!(board["items"][0]["about"][0]["name"], "Ostrander");
        assert_eq!(
            board["items"][0]["about"][0]["unreviewed"], false,
            "a direct MCP association retains its reviewed acceptance flag"
        );
    }

    /// The entity's card carries its board, split by whether it is still
    /// live — the second surface, and the one a "tell me about X" lands on.
    #[test]
    fn an_entity_card_carries_its_open_and_closed_tasks() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        let open = kg_task_create(&conn, &json!({ "name": "open one", "about": ["Wren"] }))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let done = kg_task_create(&conn, &json!({ "name": "done one", "about": ["Wren"] }))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        kg_task_update(&conn, &json!({ "task": done, "status": "done" })).unwrap();

        let card = kg_entity(&conn, &json!({ "name_or_id": "Wren" })).unwrap();
        let tasks = &card["tasks"];
        assert_eq!(tasks["open"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(tasks["closed"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(tasks["open"]["items"][0]["id"], open);
        assert_eq!(tasks["closed"]["items"][0]["id"], done);
        assert_eq!(tasks["open"]["truncated"], false);
        assert!(
            tasks["closed"]["items"][0]["completed_at"].is_string(),
            "a closed task carries when it closed"
        );
    }

    /// A bad `about` name creates no task at all.
    ///
    /// Resolving after the create returned an error carrying no id, for a
    /// task that existed — so the caller fixed the spelling, retried, and
    /// made a second one. The near-miss name is the common case, because the
    /// caller is guessing at spellings.
    #[test]
    fn an_unresolvable_about_name_creates_no_task() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        let before = gtd::list_tasks(&conn, true).unwrap().len();

        let err = kg_task_create(
            &conn,
            &json!({ "name": "write it up", "about": ["Wren", "Wrenn"] }),
        );
        assert!(err.is_err(), "a name that does not resolve fails the call");
        assert_eq!(
            gtd::list_tasks(&conn, true).unwrap().len(),
            before,
            "and leaves no orphan behind for the retry to duplicate"
        );

        // The good spelling works and associates both nothing-left-behind.
        kg_task_create(&conn, &json!({ "name": "write it up", "about": ["Wren"] })).unwrap();
        assert_eq!(gtd::list_tasks(&conn, true).unwrap().len(), before + 1);
    }

    /// A bare string where an array is specified fails, on both tools.
    ///
    /// `as_array()` returns None for it, and a `let … else` turned that into
    /// an empty list — so the commonest shape mistake here answered
    /// `created`/`updated` having written nothing.
    #[test]
    fn a_bare_string_where_an_array_belongs_is_refused_on_both_tools() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();

        assert!(
            kg_task_create(&conn, &json!({ "name": "x", "about": "Nadia" })).is_err(),
            "create refuses the shape"
        );
        assert!(
            gtd::list_tasks(&conn, true).unwrap().is_empty(),
            "and writes no task while doing so"
        );

        let id = kg_task_create(&conn, &json!({ "name": "x" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            kg_task_update(&conn, &json!({ "task": id, "about_add": "Nadia" })).is_err(),
            "and update refuses it identically"
        );
        assert!(gtd::task_about(&conn, &id).unwrap().is_empty());

        // The right shape still works.
        kg_task_update(&conn, &json!({ "task": id, "about_add": ["Nadia"] })).unwrap();
        assert_eq!(gtd::task_about(&conn, &id).unwrap().len(), 1);
    }

    /// Finishing a task and naming who owed it, in ONE call, still leaves
    /// nobody owing it.
    ///
    /// `status` was applied first, so the close ran before the claim existed
    /// and then the claim was asserted onto an already-finished task — with
    /// nothing left to close it, ever. The single call most likely to hit it
    /// is the natural one: recording who owed a thing at the moment you
    /// record that it is done.
    #[test]
    fn closing_and_naming_the_owed_party_in_one_call_leaves_no_live_claim() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let id = kg_task_create(&conn, &json!({ "name": "the thing" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        kg_task_update(
            &conn,
            &json!({ "task": id, "status": "done", "waiting_on": "Nadia" }),
        )
        .unwrap();

        let live: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fact_current
                  WHERE subject_id = ?1 AND predicate = 'waiting_on'",
                mecha_graph_core::rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            live, 0,
            "nobody owes a finished task, whatever the field order"
        );

        // And she still has it on her card, through the closed claim.
        let found = gtd::tasks_for_entity(&conn, "p-nadia", true).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].previously_waiting_on, vec!["Nadia".to_string()]);
    }

    /// Reopening a task and naming who owes it, in one call, leaves a LIVE
    /// claim — the mirror of the closing case.
    ///
    /// Both directions in one test on purpose. The two cases were fixed in
    /// separate rounds and the second fix broke the first, because each was
    /// an ordering tweak and the order can only satisfy one at a time.
    /// Asserting them together is what stops a third reorder passing.
    #[test]
    fn status_and_waiting_on_in_one_call_agree_in_both_directions() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let live = |id: &str| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM fact_current
                  WHERE subject_id = ?1 AND predicate = 'waiting_on'",
                mecha_graph_core::rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap()
        };

        // Closing direction: done + a name leaves nobody owing it.
        let a = kg_task_create(&conn, &json!({ "name": "a" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        kg_task_update(
            &conn,
            &json!({ "task": a, "status": "done", "waiting_on": "Nadia" }),
        )
        .unwrap();
        assert_eq!(live(&a), 0, "a finished task holds nobody");

        // Reopening direction, on a task that was already done: the claim
        // must survive, or you get an open `waiting` task nobody owes.
        let b = kg_task_create(&conn, &json!({ "name": "b" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        kg_task_update(&conn, &json!({ "task": b, "status": "done" })).unwrap();
        kg_task_update(
            &conn,
            &json!({ "task": b, "status": "waiting", "waiting_on": "Nadia" }),
        )
        .unwrap();
        assert_eq!(
            live(&b),
            1,
            "a reopened waiting task has somebody to wait on"
        );
        assert_eq!(
            gtd::get_task(&conn, &b)
                .unwrap()
                .unwrap()
                .waiting_on
                .as_deref(),
            Some("Nadia")
        );
    }

    /// A pre-flight check has to enforce everything the writer does, or it
    /// lets the write begin and then refuses.
    #[test]
    fn the_about_precheck_is_not_weaker_than_the_writer() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("wren-a", "person", "Wren")).unwrap();
        upsert_node(&conn, &Node::new("wren-b", "person", "Wren")).unwrap();
        let before = gtd::list_tasks(&conn, true).unwrap().len();

        // Ambiguous: resolvable, so the old resolve-only guard passed it.
        assert!(
            kg_task_create(&conn, &json!({ "name": "x", "about": ["Wren"] })).is_err(),
            "an ambiguous name must not get past the pre-check"
        );
        assert_eq!(
            gtd::list_tasks(&conn, true).unwrap().len(),
            before,
            "and must leave no task behind for the retry to duplicate"
        );

        // A task target: also resolvable, also refused by the writer.
        let t = kg_task_create(&conn, &json!({ "name": "a real task" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(kg_task_create(&conn, &json!({ "name": "y", "about": ["a real task"] })).is_err());
        assert_eq!(
            gtd::list_tasks(&conn, true).unwrap().len(),
            before + 1,
            "only the one legitimate task exists"
        );
        assert!(gtd::task_about(&conn, &t).unwrap().is_empty());
    }

    /// Re-stating the current holder changes nothing, however many times.
    #[test]
    fn re_setting_the_same_waiting_on_does_not_make_them_their_own_predecessor() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let id = kg_task_create(&conn, &json!({ "name": "the thing" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        for _ in 0..3 {
            kg_task_update(&conn, &json!({ "task": id, "waiting_on": "Nadia" })).unwrap();
        }
        let t = gtd::list_tasks(&conn, true).unwrap().remove(0);
        assert_eq!(t.waiting_on.as_deref(), Some("Nadia"));
        assert!(
            t.previously_waiting_on.is_empty(),
            "the current holder is not their own history, and repeats do not stack"
        );
    }

    /// The create echo uses the same association shape as every other
    /// surface, so a caller can distinguish direct links from title-scan guesses.
    #[test]
    fn create_echoes_about_in_the_shape_the_tool_descriptions_promise() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let out = kg_task_create(&conn, &json!({ "name": "x", "about": ["Nadia"] })).unwrap();
        assert_eq!(out["about"][0]["name"], "Nadia");
        assert_eq!(
            out["about"][0]["unreviewed"], false,
            "the title scan did not propose this link"
        );
    }

    /// The update response says what the associations now are, so a removal
    /// that removed nothing is visible.
    #[test]
    fn the_update_response_echoes_about() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        let id = kg_task_create(&conn, &json!({ "name": "x", "about": ["Nadia"] })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // Removing something that was never there resolves fine and does
        // nothing — the echo is the only way a caller finds out.
        let out = kg_task_update(&conn, &json!({ "task": id, "about_remove": ["Wren"] })).unwrap();
        let about = out["task"]["about"].as_array().unwrap();
        assert_eq!(about.len(), 1, "Nadia is still there");
        assert_eq!(about[0]["name"], "Nadia");

        let out = kg_task_update(&conn, &json!({ "task": id, "about_remove": ["Nadia"] })).unwrap();
        assert!(
            out["task"]["about"].as_array().unwrap().is_empty(),
            "and a removal that did happen shows as one"
        );
    }

    /// `created_at` and `position` reach the wire, not only `TaskItem` —
    /// `task_json` is all a consumer reads — and `position` is null rather
    /// than missing until the owner places a task, and is not something
    /// `kg_task_update` can set.
    #[test]
    fn every_task_surface_carries_created_at_and_position_on_the_wire() {
        let conn = open_memory().unwrap();
        let created = kg_task_create(&conn, &json!({ "name": "Book the room" })).unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        // Null, not missing, before a placement: a reader can tell "unplaced"
        // from "older server".
        assert!(created["task"].get("position").is_some_and(Value::is_null));
        assert!(created["task"]["created_at"].is_string());

        gtd::set_task_position(&conn, &id, Some(2.5)).unwrap();
        let listed = kg_task_list(&conn, &json!({})).unwrap();
        let row = listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id.as_str())
            .unwrap();
        assert_eq!(row["position"], 2.5);
        assert!(row["created_at"].is_string());

        let updated = kg_task_update(&conn, &json!({ "task": id, "status": "next" })).unwrap();
        assert_eq!(updated["task"]["position"], 2.5);
        // `position` is not something the model's update can set: a number is
        // refused before anything in the call is written.
        let refused = kg_task_update(
            &conn,
            &json!({ "task": id, "position": 9, "status": "waiting" }),
        );
        assert!(
            refused.is_err(),
            "a position on the model's update is refused, not skipped"
        );
        let row = kg_task_list(&conn, &json!({})).unwrap()["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id.as_str())
            .cloned()
            .unwrap();
        assert_eq!(
            row["status"], "next",
            "and nothing else in that call was written"
        );
        let again = kg_task_list(&conn, &json!({})).unwrap();
        let row = again["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id.as_str())
            .unwrap();
        assert_eq!(row["position"], 2.5);
        // A null position is absent: the row a consumer read can be sent back.
        let closed = kg_task_update(
            &conn,
            &json!({ "task": id, "status": "done", "position": null }),
        );
        assert!(closed.is_ok(), "{closed:?}");
        // And create refuses a placement rather than dropping it.
        // An echo of the stored value is not a change, and is accepted.
        let fresh = kg_task_create(&conn, &json!({ "name": "Echoed" })).unwrap();
        let fid = fresh["id"].as_str().unwrap().to_string();
        gtd::set_task_position(&conn, &fid, Some(2.5)).unwrap();
        let echoed = kg_task_update(
            &conn,
            &json!({ "task": fid, "status": "next", "position": 2.5 }),
        );
        assert!(echoed.is_ok(), "{echoed:?}");
        assert!(kg_task_update(&conn, &json!({ "task": fid, "position": 7 })).is_err());
        // A non-number is refused even where nothing is stored to compare.
        let unplaced = kg_task_create(&conn, &json!({ "name": "Unplaced too" })).unwrap();
        let uid = unplaced["id"].as_str().unwrap().to_string();
        for junk in [json!("first"), json!(true), json!([1]), json!({ "p": 1 })] {
            assert!(
                kg_task_update(
                    &conn,
                    &json!({ "task": uid, "position": junk, "status": "waiting" })
                )
                .is_err(),
                "{junk} must be refused"
            );
        }
        assert!(kg_task_create(&conn, &json!({ "name": "Placed", "position": 1 })).is_err());
        assert!(kg_task_create(&conn, &json!({ "name": "Unplaced", "position": null })).is_ok());
    }

    /// The consumer reads `project_id` off the wire, not off `TaskItem`:
    /// every task surface carries it, equal to the parent node's id, and
    /// the create echo carries it at the moment the citing consumer has it
    /// to record.
    #[test]
    fn every_task_surface_carries_the_project_id_on_the_wire() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("proj-tide", "project", "Tide pool study")).unwrap();
        let created = kg_task_create(
            &conn,
            &json!({ "name": "Ship the pilot", "project": "Tide pool study" }),
        )
        .unwrap();
        assert_eq!(created["task"]["project_id"], "proj-tide");
        assert_eq!(created["task"]["project"], "Tide pool study");
        let id = created["id"].as_str().unwrap().to_string();

        let listed = kg_task_list(&conn, &json!({})).unwrap();
        let row = listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id.as_str())
            .unwrap();
        assert_eq!(row["project_id"], "proj-tide");

        let updated = kg_task_update(&conn, &json!({ "task": id, "status": "next" })).unwrap();
        assert_eq!(updated["task"]["project_id"], "proj-tide");

        // Absent exactly when the name is — a null on the wire, not a
        // missing key, so a reader can tell "no project" from "older server".
        let alone = kg_task_create(&conn, &json!({ "name": "No project" })).unwrap();
        assert!(alone["task"]["project_id"].is_null());
        assert!(alone["task"].get("project_id").is_some());

        // The row can be re-filed through the update, by id or name, and
        // cleared; a refused parent leaves it where it was.
        let moved = kg_task_update(&conn, &json!({ "task": id, "project": "" })).unwrap();
        assert!(moved["task"]["project_id"].is_null());
        let moved = kg_task_update(&conn, &json!({ "task": id, "project": "proj-tide" })).unwrap();
        assert_eq!(moved["task"]["project_id"], "proj-tide");
        assert!(kg_task_update(&conn, &json!({ "task": id, "project": id })).is_err());

        // Clearing an already-clear parent over MCP marks a detachment
        // record reviewed, so the pending pile drains from this surface too.
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let t = kg_task_create(&conn, &json!({ "name": "For Nadia" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        conn.execute(
            "UPDATE task_detail SET parent_id = 'p-nadia' WHERE node_id = ?1",
            mecha_graph_core::rusqlite::params![t],
        )
        .unwrap();
        assert_eq!(gtd::repair_unfit_parents(&conn, true).unwrap().detached, 1);
        assert_eq!(gtd::detached_pending(&conn).unwrap().len(), 1);
        kg_task_update(&conn, &json!({ "task": t, "project": "" })).unwrap();
        assert!(
            gtd::detached_pending(&conn).unwrap().is_empty(),
            "reviewed over MCP"
        );

        // No name at all: the same clause as every other refusal here.
        let e =
            kg_task_create(&conn, &json!({ "due": "tomorrow" })).expect_err("a name is required");
        assert!(e.to_string().contains("no task was created"), "{e}");

        // An agent's idempotent re-send of the parent it read is not a vouch:
        // the survey row stays until a person says so from the terminal.
        upsert_node(&conn, &Node::new("pl-hall", "place", "Fixture Hall")).unwrap();
        let parked = kg_task_create(&conn, &json!({ "name": "Fix the projector" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        conn.execute(
            "UPDATE task_detail SET parent_id = 'pl-hall' WHERE node_id = ?1",
            mecha_graph_core::rusqlite::params![parked],
        )
        .unwrap();
        kg_task_update(
            &conn,
            &json!({ "task": parked, "due": "tomorrow", "project": "pl-hall" }),
        )
        .unwrap();
        assert!(
            !gtd::vouch_stands(&conn, &parked).unwrap(),
            "no mark from an echo"
        );
        assert!(gtd::repair_unfit_parents(&conn, false)
            .unwrap()
            .found
            .iter()
            .any(|u| u.task_id == parked));
        assert!(
            gtd::vouch_for_parent(&conn, &parked).unwrap(),
            "the explicit gesture"
        );
        assert!(gtd::vouch_stands(&conn, &parked).unwrap());

        // A list where a string belongs creates nothing either.
        let e = kg_task_create(
            &conn,
            &json!({ "name": "Send the figures", "due": ["2026-10-01"] }),
        )
        .expect_err("a non-string due is refused");
        assert!(e.to_string().contains("no task was created"), "{e}");
        assert!(
            !e.to_string().contains("nothing was changed"),
            "one outcome clause: {e}"
        );
        let e = kg_task_create(
            &conn,
            &json!({ "name": "Send the figures", "context": ["@lab"] }),
        )
        .expect_err("a non-string context is refused");
        assert!(e.to_string().contains("no task was created"), "{e}");

        // A refused provenance pointer creates nothing: the board is the
        // same size after the call as before, so a caller told "no task
        // was created" can retry without staging a duplicate.
        let before = kg_task_list(&conn, &json!({ "include_closed": true })).unwrap()["items"]
            .as_array()
            .unwrap()
            .len();
        let e = kg_task_create(
            &conn,
            &json!({ "name": "Ship it", "captured_from": { "kind": "mail", "id": "t9", "body": "…" } }),
        )
        .expect_err("a bad captured_from refuses the create");
        assert!(e.to_string().contains("no task was created"), "{e}");
        let after = kg_task_list(&conn, &json!({ "include_closed": true })).unwrap()["items"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(after, before, "and it created nothing");

        // A refused parent says so in the words the other refusals use.
        upsert_node(
            &conn,
            &Node::new("proj-tide2", "project", "Tide pool study 2"),
        )
        .unwrap();
        let e = kg_task_create(&conn, &json!({ "name": "x", "project": "Tide pool" }))
            .expect_err("an ambiguous name is refused");
        assert!(e.to_string().contains("no task was created"), "{e}");

        // The object the id came in, re-sent instead of the string, is
        // refused — never an unfiled task that answers `created`.
        let e = kg_task_create(
            &conn,
            &json!({ "name": "Ship it", "project": { "id": "proj-tide" } }),
        )
        .expect_err("a non-string project is refused");
        assert!(e.to_string().contains("must be a string"), "{e}");
        assert!(kg_task_update(&conn, &json!({ "task": id, "project": 7 })).is_err());
        assert_eq!(
            kg_task_update(&conn, &json!({ "task": id, "status": "next" })).unwrap()["task"]
                ["project_id"],
            "proj-tide",
            "and the row was not touched"
        );

        // A refused parent refuses the whole call before its first write:
        // the status change in the same call does not land (found on
        // review — it used to, retiring the live waiting_on claim on the
        // way, which reopening does not restore).
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        for bad in [
            json!("Wren"),
            json!("proj-nope"),
            json!({ "id": "proj-tide" }),
        ] {
            let e = kg_task_update(
                &conn,
                &json!({ "task": id, "status": "done", "project": bad }),
            )
            .expect_err("a refused parent refuses the call");
            let msg = e.to_string();
            assert!(msg.contains("nothing was changed"), "{msg}");
        }
        let row = kg_task_update(&conn, &json!({ "task": id, "context": "@lab" })).unwrap();
        assert_eq!(
            row["task"]["status"], "next",
            "the status change did not land"
        );
        assert_eq!(row["task"]["project_id"], "proj-tide");

        // A list where a string belongs refuses the call, and nothing is
        // written — `status: ["done"]` used to answer `updated` untouched.
        let e = kg_task_update(&conn, &json!({ "task": id, "status": ["done"] }))
            .expect_err("a non-string status is refused");
        assert!(e.to_string().contains("nothing was changed"), "{e}");
        let row = kg_task_update(&conn, &json!({ "task": id, "context": "@lab" })).unwrap();
        assert_eq!(row["task"]["status"], "next");

        // An unknown status is refused before the first write, with the
        // clause — a consumer keying its retry on the clause could not tell
        // this refusal from a mid-call failure (found on review).
        let e = kg_task_update(
            &conn,
            &json!({ "task": id, "status": "finished", "due": "tomorrow" }),
        )
        .expect_err("an unknown status is refused");
        assert!(e.to_string().contains("nothing was changed"), "{e}");
        let row = kg_task_update(&conn, &json!({ "task": id, "context": "@lab" })).unwrap();
        assert_eq!(row["task"]["status"], "next");
        assert!(
            row["task"]["due"].is_null(),
            "the due in the same payload never landed"
        );

        // A typo in waiting_on refuses the call before the status write —
        // the case that used to close the task and retire the live claim.
        let e = kg_task_update(
            &conn,
            &json!({ "task": id, "status": "done", "waiting_on": "Nadai" }),
        )
        .expect_err("an unknown waiting_on refuses the call");
        assert!(e.to_string().contains("nothing was changed"), "{e}");
        let row = kg_task_update(&conn, &json!({ "task": id, "context": "@lab" })).unwrap();
        assert_eq!(
            row["task"]["status"], "next",
            "the status change did not land"
        );

        // A date that does not parse refuses the call before the status
        // write, like every other pre-flight refusal.
        let e = kg_task_update(
            &conn,
            &json!({ "task": id, "status": "done", "due": "next thursday-ish, maybe" }),
        )
        .expect_err("an unparseable date refuses the call");
        assert!(e.to_string().contains("nothing was changed"), "{e}");
        let row = kg_task_update(&conn, &json!({ "task": id, "context": "@lab" })).unwrap();
        assert_eq!(
            row["task"]["status"], "next",
            "the status change did not land"
        );

        // And the other direction: a re-file in a call that fails on a later
        // field does not land either — the parent is written last.
        upsert_node(&conn, &Node::new("proj-other", "project", "Other")).unwrap();
        let e = kg_task_update(
            &conn,
            &json!({ "task": id, "project": "proj-other",
                     "captured_from": { "kind": "mail", "id": "t9", "body": "…" } }),
        )
        .expect_err("a bad captured_from refuses the call");
        assert!(e.to_string().contains("captured_from"), "{e}");
        let row = kg_task_update(&conn, &json!({ "task": id, "context": "@lab" })).unwrap();
        assert_eq!(
            row["task"]["project_id"], "proj-tide",
            "the re-file did not land"
        );
    }

    /// `kg_upsert` cannot write prose into a date column.
    #[test]
    fn valid_from_must_be_a_date() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        let bad = kg_upsert(
            &conn,
            &json!({
                "kind": "fact", "subject": "Nadia", "predicate": "works_on",
                "statement": "Nadia works on the pilot",
                "valid_from": "sometime in 2019", "confidence": 0.95
            }),
        );
        assert!(
            bad.is_err(),
            "prose in a date column is refused at the door"
        );

        // A real date, an RFC 3339 instant, and the space-separated form the
        // graph itself writes (`occurred_at`, `now_ts`) all land — an agent
        // copying an episode's own timestamp must not lose the fact.
        for v in ["2019-04-01", "2019-04-01T09:00:00Z", "2019-04-01 09:00:00"] {
            kg_upsert(
                &conn,
                &json!({
                    "kind": "fact", "subject": "Nadia", "predicate": "works_on",
                    "statement": format!("Nadia works on the pilot since {v}"),
                    "valid_from": v, "confidence": 0.5
                }),
            )
            .unwrap();
        }
        // And the repair pass has nothing to do afterwards, which is the
        // property that makes it a repair rather than a treadmill.
        let report = gtd::repair_unparseable_dates(&conn, false).unwrap();
        assert!(report.found.is_empty());
    }

    /// A person's `facts` block is about them, not about their to-do list.
    #[test]
    fn task_associations_do_not_crowd_the_entity_fact_block() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-nadia", "person", "Nadia")).unwrap();
        upsert_node(&conn, &Node::new("org-lab", "org", "The Lab")).unwrap();
        mecha_graph_core::fact::assert_fact(
            &conn,
            "p-nadia",
            "member_of",
            Some("org-lab"),
            None,
            "Nadia is a member of The Lab",
            None,
            None,
            1.0,
            "manual",
        )
        .unwrap();
        for i in 0..30 {
            kg_task_create(
                &conn,
                &json!({ "name": format!("task {i}"), "about": ["Nadia"] }),
            )
            .unwrap();
        }

        let waiting = kg_task_create(&conn, &json!({ "name": "owed thing" })).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        kg_task_update(&conn, &json!({ "task": waiting, "waiting_on": "Nadia" })).unwrap();

        // The SHARED reader, which the context pack, the boot digest, the TUI
        // and `mecha-graph entity` all use. Scoping the fix to one caller left
        // those four showing a block that was entirely her to-do titles.
        let shared = fact::facts_for_node(&conn, "p-nadia", 25, Quotes::Omit).unwrap();
        assert!(
            shared.iter().all(|f| f.predicate != "about"),
            "the fix reaches every caller, not just kg_entity"
        );
        assert!(
            shared.iter().any(|f| f.predicate == "waiting_on"),
            "while waiting_on stays — it was on those surfaces all along"
        );

        let card = kg_entity(&conn, &json!({ "name_or_id": "Nadia" })).unwrap();
        let facts = card["facts"].as_array().unwrap();
        assert!(
            facts.iter().all(|f| f["predicate"] != "about"),
            "30 task associations must not fill a 25-row block"
        );
        assert!(
            facts.iter().any(|f| f["predicate"] == "member_of"),
            "and the fact that says who she is survives"
        );
        // They are not lost — the tasks block is where they belong: the 30
        // `about` tasks plus the one she is waiting on.
        assert_eq!(card["tasks"]["open"]["total"], 31);
    }

    /// The card's task block is capped, and says so.
    ///
    /// The block exists because a silent 25-fact cut hid a person's tasks.
    /// Replacing it with an unbounded list would trade that for an entity
    /// card that grows forever on exactly the nodes worth asking about, so
    /// the cap is real and the truncation is reported rather than inferred.
    #[test]
    fn the_entity_cards_task_block_is_capped_and_says_so() {
        let conn = open_memory().unwrap();
        upsert_node(&conn, &Node::new("p-wren", "person", "Wren")).unwrap();
        for i in 0..20 {
            kg_task_create(
                &conn,
                &json!({ "name": format!("task {i}"), "about": ["Wren"] }),
            )
            .unwrap();
        }
        let card = kg_entity(&conn, &json!({ "name_or_id": "Wren" })).unwrap();
        let open = &card["tasks"]["open"];
        assert_eq!(open["items"].as_array().unwrap().len(), 15, "capped");
        assert_eq!(open["total"], 20, "and the real count is still reported");
        assert_eq!(open["truncated"], true, "a cut the reader can see");

        // The uncapped route is the one the card points at.
        let full = kg_task_list(&conn, &json!({ "entity": "Wren" })).unwrap();
        assert_eq!(full["items"].as_array().unwrap().len(), 20);
    }
}

#[cfg(test)]
mod serving_tests {
    use super::*;
    #[test]
    fn mcp_task_links_stay_on_the_board_without_confirming_themselves() {
        let conn = db::open_memory().unwrap();
        for name in ["Zellifin", "Kilnfixture", "Clayfixture"] {
            graph::upsert_node(&conn, &graph::Node::new(name, "person", name)).unwrap();
        }
        let created =
            kg_task_create(&conn, &json!({"name":"inspect kiln","about":["Zellifin"]})).unwrap();
        assert_eq!(created["about"][0]["unreviewed"], false);
        assert_eq!(created["about"][0]["evidence_tier"], "unverified");
        let args =
            json!({"task":created["id"],"waiting_on":"Clayfixture","about_add":["Kilnfixture"]});
        kg_task_update(&conn, &args).unwrap();
        let updated = kg_task_update(&conn, &args).unwrap();
        for board in [
            json!({}),
            json!({"entity":"Zellifin"}),
            json!({"entity":"Kilnfixture"}),
            json!({"entity":"Clayfixture"}),
        ] {
            let listed = kg_task_list(&conn, &board).unwrap();
            let task = &listed["items"][0];
            assert_eq!(task, &updated["task"]);
            assert_eq!(task["id"], created["id"]);
            assert_eq!(task["waiting_on"], "Clayfixture");
            assert_eq!(task["waiting_on_evidence"]["tier"], "reviewed");
            assert_eq!(task["waiting_on_evidence"]["evidence_tier"], "unverified");
            let about = task["about"].as_array().unwrap();
            assert_eq!(about.len(), 2);
            assert!(about
                .iter()
                .all(|a| a["evidence_tier"] == "unverified" && a["unreviewed"] == false));
        }
        let report = mecha_graph_core::evidence::report(&conn).unwrap();
        assert_eq!(report.tiers.by_route["agent_task"].unverified, 3);
        let unsupported: i64 = conn.query_row(
            "SELECT COUNT(*) FROM fact WHERE extractor = 'agent:task' AND observation_count = 0",
            [],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(unsupported, 3);

        kg_task_update(&conn, &json!({"task":created["id"], "status":"done"})).unwrap();
        let history = kg_task_list(
            &conn,
            &json!({"entity":"Clayfixture","include_closed":true}),
        )
        .unwrap();
        let closed = &history["items"][0];
        assert_eq!(closed["id"], created["id"]);
        assert_eq!(closed["previously_waiting_on"], json!(["Clayfixture"]));
        assert_eq!(
            closed["previously_waiting_on_evidence"][0]["tier"],
            "reviewed"
        );
        assert_eq!(
            closed["previously_waiting_on_evidence"][0]["evidence_tier"],
            "unverified"
        );
    }

    #[test]
    fn task_link_failures_reach_the_board_and_entity_envelopes() {
        let conn = db::open_memory().unwrap();
        graph::upsert_node(&conn, &graph::Node::new("kiln", "topic", "Kilnfixture")).unwrap();
        conn.execute_batch("ALTER TABLE fact_candidate RENAME COLUMN fact_uid TO unavailable_uid")
            .unwrap();
        let created = kg_task_create(
            &conn,
            &json!({"name":"inspect glaze","about":["Kilnfixture"]}),
        )
        .unwrap();
        let card = kg_entity(&conn, &json!({"name_or_id":"Kilnfixture"})).unwrap();
        assert_eq!(card["facts"], json!([]));
        let updated =
            kg_task_update(&conn, &json!({"task":created["id"], "status":"next"})).unwrap();
        for out in [
            created,
            updated,
            card,
            kg_task_list(&conn, &json!({})).unwrap(),
        ] {
            assert_eq!(out["evidence_off"], true, "{out}");
        }
    }

    #[test]
    fn as_of_distinguishes_unresolved_from_known_but_empty() {
        let conn = db::open_memory().unwrap();
        graph::upsert_node(&conn, &graph::Node::new("kiln", "topic", "Kilnfixture")).unwrap();
        let search = |name: &str| {
            let args = json!({"query":name, "as_of":"2001-01-01"});
            kg_search(&conn, &embed::Embedder::default(), &args).unwrap()
        };
        let known = search("Kilnfixture");
        assert_eq!(known["items"], json!([]));
        assert!(known.get("unresolved").is_none());
        let unknown = search("Absent Fixture");
        assert_eq!(unknown["items"], json!([]));
        assert_eq!(unknown["unresolved"], json!(["Absent Fixture"]));
    }

    #[test]
    fn fact_descriptions_explain_evidence_and_timeline_private_opt_in() {
        let tools = tool_definitions();
        for name in [
            "kg_search",
            "kg_entity",
            "kg_timeline",
            "kg_related",
            "kg_verify",
            "kg_shadow_queue",
        ] {
            let tool = tools
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == name)
                .unwrap();
            let description = tool["description"].as_str().unwrap();
            assert!(description.ends_with(FACT_EVIDENCE), "{name}");
            if name == "kg_timeline" {
                assert!(description.contains("include_private"));
            }
        }
        for term in [
            "evidence_tier",
            "quote",
            "evidence_off",
            "independent support",
            "whether the fact was accepted",
            "an unreviewed fact stays unreviewed",
            "cited passage",
            "unknown",
        ] {
            assert!(FACT_EVIDENCE.contains(term), "missing {term}");
        }
    }

    #[test]
    fn historical_reads_require_private_opt_in() {
        let conn = db::open_memory().unwrap();
        graph::upsert_node(&conn, &graph::Node::new("kiln", "topic", "Kilnfixture")).unwrap();
        conn.execute_batch("INSERT INTO episode (id,uid,source,source_id,body,occurred_at,content_hash,sensitivity)
            VALUES (1,'a','note','a','Restricted glaze','2026-01-01','a','private')").unwrap();
        episode::add_mention(&conn, 1, "kiln", "fixture", 1.0).unwrap();
        let uid = fact::assert_fact(
            &conn,
            "kiln",
            "uses",
            None,
            Some("glaze"),
            "Restricted glaze",
            Some(1),
            None,
            0.9,
            "llm",
        )
        .unwrap();
        let mut args = json!({"query":"Kilnfixture","entity":"Kilnfixture","as_of":"2099-01-01"});
        let search = |args: &Value| kg_search(&conn, &embed::Embedder::default(), args).unwrap();
        let timeline = |args: &Value| kg_timeline(&conn, args).unwrap();
        assert_eq!(timeline(&args)["facts"], json!([]));
        assert_eq!(timeline(&args)["episodes"], json!([]));
        assert_eq!(search(&args)["items"], json!([]));
        args["include_private"] = true.into();
        assert_eq!(search(&args)["items"][0]["id"], uid);
        assert_eq!(timeline(&args)["facts"][0]["uid"], uid);
        assert_eq!(
            timeline(&args)["episodes"][0]["preview"],
            "Restricted glaze"
        );
        assert_eq!(search(&args)["items"][0]["quote"], "Restricted glaze");
    }

    #[test]
    fn as_of_search_reports_overflow_and_labels_items() {
        let conn = db::open_memory().unwrap();
        graph::upsert_node(&conn, &graph::Node::new("kiln", "topic", "Kilnfixture")).unwrap();
        for i in 0..26 {
            let value = format!("sample {i}");
            fact::assert_fact(
                &conn,
                "kiln",
                "uses",
                None,
                Some(&value),
                &value,
                None,
                None,
                0.8,
                "manual",
            )
            .unwrap();
        }
        let args = json!({"query":"kilnfixture","as_of":"2099-01-01"});
        let pack = kg_search(&conn, &embed::Embedder::default(), &args).unwrap();
        assert_eq!(pack["truncated"], true);
        let items = pack["items"].as_array().unwrap();
        assert_eq!(items.len(), 25);
        assert!(items.iter().all(|item| item["entity"] == "Kilnfixture"));
    }

    #[test]
    fn missing_claim_has_no_evidence_tier() {
        let conn = db::open_memory().unwrap();
        let result = kg_verify(&conn, &json!({"fact":"absent"})).unwrap();
        assert_eq!(result["items"][0]["verdict"], "missing");
        assert!(result["items"][0].get("evidence_tier").is_none());
    }

    #[test]
    fn fact_projections_include_evidence_even_for_a_traversed_edge() {
        let conn = db::open_memory().unwrap();
        for name in ["Kilnfixture", "Clayfixture"] {
            graph::upsert_node(&conn, &graph::Node::new(name, "topic", name)).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO episode (id,uid,source,source_id,body,occurred_at,content_hash)
            VALUES (1,'a','note','a','Clay sample','2026-01-01','a')",
        )
        .unwrap();
        let uid = fact::assert_fact(
            &conn,
            "Kilnfixture",
            "uses",
            Some("Clayfixture"),
            None,
            "Kilnfixture uses clay",
            Some(1),
            None,
            0.9,
            "llm",
        )
        .unwrap();
        let args = json!({"name_or_id":"Kilnfixture","entity":"Kilnfixture","id":"Kilnfixture","query":"Kilnfixture","as_of":"2099-01-01","fact":uid});
        let search = kg_search(&conn, &embed::Embedder::default(), &args).unwrap();
        assert_eq!(search["items"][0]["entity"], "Kilnfixture");
        for row in [
            &kg_entity(&conn, &args).unwrap()["facts"][0],
            &kg_related(&conn, &args).unwrap()["items"][0]["via"],
            &kg_timeline(&conn, &args).unwrap()["facts"][0],
            &search["items"][0],
            &kg_verify(&conn, &args).unwrap()["items"][0],
        ] {
            assert_eq!(row["evidence_tier"], "unverified", "{row}");
            assert_eq!(row["quote"], "Clay sample");
        }
        assert!(search.get("evidence_off").is_none());
        conn.execute_batch(
            "UPDATE fact SET tier='shadow';
            INSERT INTO retrieval_touch (kind, ref_id, touches, first_at, last_at)
            SELECT 'fact', uid, 1, datetime('now'), datetime('now') FROM fact;
            INSERT INTO episode (id,uid,source,source_id,body,occurred_at,content_hash)
            VALUES (2,'b','mail','b','Clay shipment','2026-01-02','b')",
        )
        .unwrap();
        let id = fact::get_fact_by_uid(&conn, &uid).unwrap().unwrap().id;
        fact::record_observation(&conn, id, Some(2), "corroborated", "llm", None).unwrap();
        for row in [
            &kg_timeline(&conn, &args).unwrap()["facts"][0],
            &kg_search(&conn, &embed::Embedder::default(), &args).unwrap()["items"][0],
            &kg_shadow_queue(&conn, &args).unwrap()["surfaced"][0],
            &kg_related(&conn, &args).unwrap()["items"][0]["via"],
            &kg_verify(&conn, &args).unwrap()["items"][0],
        ] {
            assert_eq!(row["tier"], "shadow", "{row}");
            assert_eq!(row["evidence_tier"], "confirmed", "{row}");
        }
        conn.execute_batch(
            "DELETE FROM fact_observation WHERE episode_id=2; DROP TABLE fact_candidate",
        )
        .unwrap();
        for out in [
            kg_shadow_queue(&conn, &args).unwrap(),
            kg_entity(&conn, &args).unwrap(),
            kg_related(&conn, &args).unwrap(),
            kg_timeline(&conn, &args).unwrap(),
            kg_search(&conn, &embed::Embedder::default(), &args).unwrap(),
            kg_verify(&conn, &args).unwrap(),
        ] {
            assert_eq!(out["evidence_off"], true, "{out}");
        }
    }
}
