# The CLI

One binary, `mecha-graph`, with subcommands grouped here by the job you are
doing. Everything honours three global flags:

```
--db <DB>    Database path (default: ~/.mecha-graph/graph.db, or $MECHA_GRAPH_DB)
--json       Machine-readable output (the default when piped)
--text       Human-readable output (the default on a terminal)
```

That last pair means every command is scriptable as-is: pipe it and you get
JSON, no flag needed.

## Set up and feed

| Command | What it does |
|---|---|
| `init` | Initialize the database (runs migrations; safe to re-run). |
| `source add <kind>` | Register an integration — `ics --url … --me you@…`, `mbox --path … --retention capture_delete`, `slack --token …`, and the self-registering kinds. Config lands in `~/.mecha-graph/config.toml`. |
| `source add reflect-open --dir <path>` | Register a [read-only Reflect Open folder](INTEGRATIONS.md#reflect-open). A separate timer keeps the checkout current. |
| `source test [name]` | Check connectivity. For `reflect-open`, check the folder layout and count daily and note files without importing them. |
| `source sync reflect-open` | Scan the entire folder, adopt unique title matches and update edited notes. Missing files are reported and their episodes kept. |
| `source list [--json]` | Show source status and counts. With `--json`, list name, kind, enabled state and mode without connectivity checks. |
| `source sync [name] [--full] [--retry-absent]` | Ingest enabled sources or one named source. `--full` ignores cursors. For Bee streams, `--retry-absent` resets retired transcripts to missing and clears their retry history. |
| `source remove <name>` | Unregister; already-ingested episodes are kept (`redact` purges). |
| `ingest` | One-off ingestion of a single source, for scripting around `sync`. |
| `link` | Re-run the deterministic linkers and rollups over existing episodes — alias scan, temporal join, NPMI — after new aliases land, entities pick up their mentions. The candidate-staging tiers (kNN, structural, rules) and `--propose` were removed on 2026-12-14 (4–14% human accept); what they staged stays in the queue. |
| `org-identity --ror <PATH> [--apply] [--json]` | Preview ROR identifiers, new organisations and mail-domain affiliations from a local ROR v2 JSON dump. The default is read-only. `--apply` writes the same plan in one transaction, leaves employment unchanged and skips existing affiliations. Both formats show counts only, including skips by reason. |
| `embed` | Embed pending episodes and facts via the llama-server embedding endpoint (:8081). Rebuilds the `vec0` tables if `[llm] embed_dims` changed, which discards every stored vector — see docs/INTEGRATIONS.md. Refuses when the stored vectors are another model's (or another prompt wording's) at the same width; `--rebuild` drops them and re-embeds everything. Batch it when the GPU is free; nothing else waits on it. |
| `extract` | LLM extraction over pending episodes → fact *candidates* for review. The expensive tier, deliberately separate from ingestion. |

## Ask

| Command | What it does |
|---|---|
| `query "<question>"` | The main event: returns a context pack (JSON) — token-bounded, provenance-carrying, freshness-stamped. `#tag` tokens filter to episodes carrying all those tags; a tag alone lists them newest-first. |
| `entity "<name>"` | Everything about an entity: identifiers, aliases, facts with provenance, timeline. |
| `facts` | Browse facts; `--tag` revisits what you marked in the TUI. |
| `episodes` | Browse episodes. |
| `raw <uid>` | The archived raw content behind an episode, from inside the encrypted store. |
| `stats` | Health stats: episodes by source, nodes by type, live facts, enrichment/embedding coverage. |
| `evidence [--json]` | Read-only report on fact origins, evidence tiers by acceptance route (`tiers.by_route`), corroboration, employment coverage, review queues and human verdicts. `expired` counts facts still closed by expiry, in total and by evidence tier at closure. For live person-to-org `works_at` facts, `affiliation_agrees` counts a live `affiliated_with` link to the same org, `affiliation_differs` counts links only to other orgs and `affiliation_none` counts no org link. An address does not establish employment. Shows aggregate counts and rates without fact text. |
| `evidence-compare --queries <PATH> [--k 10]` | Compare the old and new fact rankings read-only. Supply one query per line. Blank lines are skipped. |
| `summarize` | Refresh generated entity-scope summaries. |
| `memory-md` | Generate the boot-injection memory file (~500 tokens) — a digest an agent can load at session start. |
| `tags` | Every tag in use. |
| `contacts <prefix>` | Address-book lookup for a recipient field: contacts whose name, alias or address starts with the prefix (any word start of a name, after a space or hyphen), those beginning with it first, then your busiest correspondents, no-reply addresses left out. `--limit` counts contacts (default 8, max 50), each with every address on file. Names and addresses only. `--json`: `[{node_id, node_type, name, email, interaction_count, last_email_at, last_seen_at}]`. |

Fact results include `evidence_tier` (`confirmed`, `repeated` or
`unverified`). Repeated and unverified facts can include a supporting
`quote`. The existing `tier` field still describes acceptance. A ladder
acceptance alone leaves a fact unverified. See
`evidence --json` under `tiers.by_route.precheck_auto.unverified` for the count.

`query --as-of` returns up to 25 facts per resolved entity. JSON lists
them in `items`, with the entity name in each item's `entity` field.
`truncated` is true if any group had more facts. When no entity resolves,
the CLI warns on stderr and includes the query in the JSON `unresolved`
array. A resolved entity with no facts at that date yields empty `items`
without the warning or the `unresolved` field.

`evidence-compare` uses keyword search on the default sensitivity setting.
Both rankings use the same candidate pool, before the router adds demand
or mixes in episodes. Each output row corresponds to one query in file
order. `old` and `new` count the evidence tiers among the first k facts.
`positions_changed` counts slots containing a different fact, including
replacements. `entered` and `left` count changes in membership. The command
prints no queries, names, ids or statements and records no retrievals.
It skips quote retrieval. If measurement fails for a query, its row carries
`evidence_off=true` and the unverified counts represent unknown support.

## Curate — the review loop

Since review-on-use (docs/REVIEW-ON-USE.md), extraction output no longer
queues for review at birth: clean candidates go live as **shadow facts** —
retrievable, rank-discounted, labeled `unreviewed` — and earn a human
verdict when they are about to matter. What still queues is what cannot
exist as a fact without a human: commitments, precheck-flagged
contradictions and near-duplicates, and unresolvable subjects.

| Command | What it does |
|---|---|
| `shadow` | The surfaced-verdict queue: live shadow facts that are about to matter — contradicting a reviewed fact, actually served in a context pack, or spot-checked by a sampled class. `--confirm <uid>` promotes to reviewed; `--refute <uid> [--reason …]` retracts as never true (the reason feeds rejection memory). At most ten at a time: the human is the scarce resource. |
| `shadow-convert` | One-shot: bulk-convert the standing pending backlog to shadow facts under the same held-classes rule the ingest path applies. |
| `calibrate-groups` | Measure the cascade thresholds against the recorded human verdicts: at each cosine floor, how often two decided statements that close carried the same verdict — split same-class vs cross-class, Document vs Dedup space. The 2026-08-29 run: same-class ~89% flat across floors, cross-class ~63% at every usable floor — which is why cross-class cascades warn and the TUI group view never crosses. |
| `utility` | The utility loop's report: per-class retrieval record (facts old enough to have had a chance, and whether any query ever pulled them), what the precision gate blocks from extraction, and — with `--floor`, `--apply` — utility ladder demotions. One grep-able summary line for the nightly log. |
| `review` | The pending fact-candidate queue. `--clusters` groups it by (proposer, predicate); `--proposers` rolls it up by proposing mechanism with each one's **human** accept rate — machine rejects are reported beside the rate, never inside it, and a mechanism nobody has judged shows a dash, not 0%. `--proposer` / `--predicate` filter, and `--sample N [--seed S]` draws uniformly at random from what the filters left: the queue is ordered, every order is correlated with something, and judging the first N measures the ordering. The seed is printed so a sample can be redrawn and checked. |
| `accept` / `reject` | Decide candidates by id, or in bulk by filter (`reject` records the reason). |
| `precheck` | Auto-triage the queue: drop duplicates (against the graph and within the queue, exact and paraphrase — the embedded rejection memory catches a rejected claim rewritten), flag contradictions, use `--auto-accept` only for classes the ladder has promoted (a `supported` vet verdict has no effect), and mint the clean rest as shadow facts — unless the semantic lanes could not look (no embedding server, a stale index, live facts of which none has a vector, an uncalibrated dup or flag threshold, a failed embed), when it accepts and mints nothing, leaves the queue as it found it and prints `HELD BLIND — <n>`; `--no-semantic` runs blind on purpose. Run it before reviewing by hand. The semantic lanes read the embedding model's own cosine thresholds; one the model has no calibrated value for switches its lanes off and prints `SEMANTIC TIERS OFF` — see docs/INTEGRATIONS.md. |
| `corrections` | The corrections ledger — what arrived from agents saying the graph was wrong, and what was done about it. |
| `note` | Quick note capture; entities are auto-linked. |
| `annotate` | Tag or note an existing episode. |
| `merge <keep> <dup>` | Merge two entities; `dups` lists same-name candidates first. |
| `fix-person-names` | Promote a human alias to the display name where a person node is named by an email address — the address keeps resolving; only what renders changes. |
| `dedupe-facts` | Collapse duplicate facts. |
| `owner <name\|email>` | Declare who "I" is, so self-references resolve. |
| `reflect-process` | Promote structured notes (`Type: #person/#company/#book…`) to entities with identifiers and facts. Nightly runs this after source sync. |

## Owner projects

Every command accepts `--json`. A graph node becomes an owner's project
only through `projects create` or `projects adopt`. A task can still have
an unlisted parent.

| Command | Result |
|---|---|
| `projects [list]` | All listings in display order, including archived ones. Each row gives `node_id`, `name`, `node_type`, `listed_at`, `last_activity_at`, `rank`, `position`, `layout`, `status` and `open_tasks`. The count excludes done, dropped and parked tasks. |
| `projects suggest <name>` | Up to ten matching containers, exact matches first. Each match gives `node_id`, `name`, `node_type` and `listed`. |
| `projects create <name> [--insist]` | Create an unpinned project and return its row. An exact name, alias or identifier hit returns `{"matches":[...]}` without writing, even for a non-container. Use `adopt` for a container or `--insist` to make a separate node. |
| `projects adopt <id>` | List a project, goal, area, topic or org by node id. Keeps the type and all tasks. Repeating it returns the same listing. |
| `projects rename <id> <name>` | Rename the graph node and retain its previous name as an alias. |
| `projects pin <id> <position>` | Drag one listing to a one-based position in the full list. Only the dragged row gains a pin. Dropping onto a pin exchanges their positions. |
| `projects unpin <id>` | Release the pin and return the listing to activity order. |
| `projects set-layout <id> <layout>` | Choose `list` (default) or `checklist`. Each checklist entry is an ordinary task. |
| `projects archive <id>` / `projects restore <id>` | Archive or reactivate the project. Rank, layout, tasks and history stay in place. |

Single-project edits return the resulting project row. A non-null `rank`
reserves a slot. Projects with `rank: null` fill the gaps, newest activity
first. `position` is the resulting one-based place. For example, a pin
at 2 leaves the first slot for the most recently active unpinned project.
After a merge, pins beyond the end fit at the tail in rank order.

Use `project_id`
on a task to select its main parent. `tasks --json` and `kg_task_list`
keep `project` and `project_id` for any parent and add `project_listed`,
`project_rank`, `project_position` and `project_layout`. An unlisted or
absent parent gives `false` and three nulls. Archived projects still
count as listed. `repair-node-ids [--dry-run]` (also `repair-id-payloads`)
reports skipped pairs in `listed_skipped` as [duplicate id, survivor id]
when the duplicate is listed. Only an owner merge can move its listing.

## Tasks

| Command | What it does |
|---|---|
| `gtd` | Weekly review of stalled projects, waiting-on claims, inbox tasks and goals without projects. |
| `tasks` | List open tasks, including `working` and `next`. Narrow with `--entity`, `--status working,next`, `--now` or `--now=false`. Add `--all` to include closed tasks and `--include-parked` to include Someday. These flags are independent. |
| `task-park-candidates --now <ISO-date-or-timestamp> [--days <n>]` | Preview eligible tasks as `node_id` and `last_activity_at`, oldest first. Defaults to 60 days. |
| `task-park <task> --last-activity-at <timestamp>` | Pass the exact activity value from the preview or board. The write fails for a stale value, or a task that is waiting, closed or already parked. |
| `task-bring-back <task>` | Clear the Someday mark, restarting the idle period. Repeating this on an active task does nothing. |
| `task-create <name> [--project <parent>]` | Capture a task. Defaults to `inbox`, no notes, no shape or lane and an unset flag. Accepts `--status`, `--notes`, `--now`, `--shape` and `--lane`. |
| `task-update <task>` | Change the supplied fields by task id using the same field flags as `task-create` except `--project`. Use `--notes ""` to clear notes and `--now=false` to clear the flag. |

The preview selects open, unparked tasks idle for at least the requested
interval, with no future due or defer date, live waiting-on link, now flag
or numeric task position. The harness checks runs and asks before parking.
Parking preserves status. Board rows include `last_activity_at`, `parked_at`
and `parked_by`. A return clears both parking fields. Any owner status
change also returns the task, and anyone else's is refused while it is
parked. A wait, a due or defer date, or the now flag returns it whoever sets
it. Each transition writes a `someday` line
between `active` and `parked`, separate from any `status` line.

`task-create`, `task-update`, `task-project`, `task-park` and `task-bring-back`
accept `--actor` (alias `--who`) and `--surface`. The surface defaults to
`graph-cli`. Filing, parking, returning and changing a parked task's status
directly default to `owner`; a project given to `task-create` is logged as
`unknown` unless `--actor` says who. Automated callers should pass their actor. A
`project` log line records `applied`, `changed` or `cleared` in `to`,
with `from_project_id` and `to_project_id` when present. Its actor is
`owner`, `run`, `harness`, `model` or `unknown` for an absent or
unrecognized claim. Repeating the current filing adds no line.
A project cleared or replaced by the owner cannot be reapplied by the
harness, a model or an MCP call. The owner can reapply it by id or name.

`--shape` describes the work. Choose `list-item`, `reach-someone`,
`assemble-and-draft`, `look-up`, `decide`, `wait-for`, `owner-only` or
`unknown`. Leave it unset until you read the task. Use `unknown` if you
read it and still cannot tell. `--lane` says who will do the work.
Choose `yours`, `mecha` or `shared`. The board shows both fields in JSON
with `null` for each unset field.

The board order is `working`, `next`, `inbox`, `scheduled`, `waiting`,
`done`, `dropped`. The MCP equivalents are `kg_task_list` (optional
`statuses` array, `now` and `include_parked` booleans), `kg_task_create`
and `kg_task_update`. MCP cannot pin, unpin, park, return or change the
status of a parked task.
An empty `statuses` array leaves the board unfiltered by status. Both
writers return the row under `task`. A JSON `null` for `notes`, `now`, `shape` or `lane`
acts like an omitted field. Use `notes: ""` to clear the text and
`now: false` to clear the flag.

By default the CLI and TUI write status changes directly. Set
`[board] close_through` to `"mecha"` or its path in
`~/.mecha-graph/config.toml` to have mecha record and appraise closures.
The TUI sends closes (`d`, `x`) and reopens through `mecha tasks set …
--surface graph-tui`. The CLI refuses the entire edit for those moves.
Use `mecha tasks set <task> --status <status>` on the default board.
For a new task, create it open first. To switch between `done` and
`dropped`, reopen it first. Moves between open statuses stay direct.
See docs/ARCHITECTURE.md, "Boundaries".

## Maintain and repair

| Command | What it does |
|---|---|
| `expire [--limit N] [--apply]` | Preview unsupported shadow facts in an existing graph. Apply closes the oldest clocks first, up to 500 by default. Nightly runs the preview only. |
| `expire --undo <run-id>` | Reopen facts still closed by that run. A live replacement or an open dispute blocks reopening and counts as a conflict. |
| `decay` | Re-derive every co-occurrence belief; close the ones whose statistic collapsed (valid time only — decay is not error), refresh drifted numbers, alarm on input-set collapse. Nightly. |
| `verify` | The deterministic verifier tier: dereference a claim's provenance and report what the rows actually say. A lexical miss is residue for a model to judge — never a refutation by itself. |
| `probe-targets` | Rank entities by demand × slot-gaps × staleness (SQL only). Feeds the gossip harness. |
| `recompute-confidence` | Re-derive stored confidence from the observation history. The command does not backfill historical `observation_count` values on existing rows. |
| `invalidate-phantoms` | One-shot repair: retract co-occurrence beliefs with zero remaining support. |
| `repair-parents` | Survey tasks filed under a node that is never a parent (a person, the agent, a place, another task, a parent whose row is gone), marking a filing under a place or an event *plausible*, and list tasks detached earlier and not re-filed. `--apply` detaches the slips, recording where each was on the task node, and keeps the plausible ones unless `--include-plausible`; `task-project <task> <its parent's id>` marks a plausible filing as meant and takes it off the survey. Nightly as a survey; `stats` alerts on the slips. |
| `task-project <task> [<parent>] [--actor <word>] [--surface <word>]` | Re-file a task under a container by name or node id, clear its parent with `""`, or with no parent print where it is filed and every detachment recorded on it. |
| `task-log [task]` | Print creation and changes to project, status, notes, the now flag, shape and lane, in the order recorded, with the caller's actor and surface labels. The time on an offer, brief or ask is when it happened, which a late retry can put before the line above it. Shape and lane changes show the old and new words. Offers, briefs and asks show their item, their ask and the fields the owner changed. Note, message and brief text stay out of the log. Omit the id for all tasks. `--json` gives the same rows and adds each event's own id. Tasks predating the log have no lines until a tracked field changes. An unknown id with no lines is an error. |
| `task-position <task> [position]` / `--clear` | Place a task in the owner's manual order (any finite number, lower first); with no position, print where it is; `--clear` takes it back out. Owner-only: a board drag calls it, and `kg_task_create` / `kg_task_update` refuse a `position` (a `null` reads as absent), so no model rearranges the list. `kg_task_list` reports `position` (null when unplaced) and `created_at` on every task. |
| `backfill-derivation` | Retrofit provenance onto derived facts written before derived-fact provenance existed. |
| `tombstone` | Deletion tombstones — what re-ingest is blocked from resurrecting; `tombstone rm` lifts one. |
| `undo` / `undo --discard [--vacuum]` | Undo the most recent TUI episode delete/edit (Ctrl-Z inside the TUI). All or nothing; an undo that cannot be applied — another episode now holds its id, or its source and source id — is refused rather than restored onto the wrong one, and `--discard` drops that entry — for a delete, purging what it left behind as a redaction would (the episode stays deleted); for an edit, only the pre-edit snapshot (the episode keeps its current text). A discard zeroes freed pages where the build allows and warns where it does not; `--vacuum` then rewrites the file as `redact --vacuum` does, since a later redact finds nothing left to purge and would skip it. |
| `eval` | Run the gold-set eval against your graph (`eval/synthetic/run.sh` in a checkout is the no-data variant). |

### Expiry

```sh
mecha-graph expire --text
mecha-graph expire --apply --limit 100 --json
mecha-graph expire --undo "$RUN_ID"
```

The preview opens the graph read-only. Use the same `--db` for all
three commands if you selected a database. If apply closes any facts, it
prints the undo command on stderr and includes the same random `run_id`
in the JSON report. Use that id for `RUN_ID`. Previews and applies that
close nothing omit `run_id` and print no undo command. Both `--text` and
`--json` keep stdout free of fact text, names and fact UIDs. Undo writes
immediately. It skips later closures and invalidations and reports
conflicts separately. Reopened facts keep their old clocks and can
qualify for expiry again.

Accepted (`reviewed`) facts never expire by time, regardless of evidence
tier. Only shadow facts can lapse. Unknown acceptance values count as
shadow. The provisional windows are 90 days for Unverified shadows and
365 days for Repeated shadows. Count from the latest ingestion, eligible
recorded sighting or logged fact retrieval. If evidence cannot be
measured, the command exits non-zero without expiring anything.

Each protected fact counts once, under the first matching reason in
order of denial, aggregate derivation, correction, task association,
open dispute, Confirmed evidence and acceptance. `protected.accepted`
counts reviewed facts that match none of the earlier protections.

The report counts all eligible facts before the cap by evidence tier,
acceptance, the 15 most common predicates and
elapsed days (90 to under 180, 180 to under 365, and 365 or more).
`by_tier.confirmed` is always zero because Confirmed facts are protected.
The `by_acceptance` object keeps its three fields for consistency.
`reviewed` stays at zero and both `shadow` and `total` equal `eligible`.
`remaining` counts eligible facts left live. `within_limit` is what an
apply at this limit would close, so a preview shows the cap. `kept_by_retrieval` counts
facts that would otherwise have expired.

## Data safety

| Command | What it does |
|---|---|
| `encrypt` / `decrypt` | Move between encrypted and plaintext copies. `decrypt --out <path>` writes a plaintext snapshot any SQLite tool can open; keep it inside `~/.mecha-graph/` and delete it after. |
| `fork` | A full encrypted copy under a fresh key — the test bed for experiments that must not touch the live store. |
| `redact <uid>` / `redact --source <S> --source-id <ID>` | True delete: the episode (by uid, or every one with that provenance — a mecha session is `--source agent:mecha --source-id <session id>`), its raw archive, mentions, embeddings, FTS rows and index tokens, enrichment, facts it founded and candidates with their vectors (a derived co-occurrence belief it merely anchored is re-derived from the episodes that remain, and deleted only if none do — `rederived`), its sightings of other facts (re-derived without it), undo snapshots, telemetry naming it, and the rollups and summaries it fed. A `(source, source_id)` tombstone stays so re-ingest cannot resurrect it. No live match is success with `redacted: 0` — **but not a read-only probe**: an undo snapshot left under that uid or identity by an earlier TUI delete is still purged, with the telemetry, pointers and rollups it named (reported as `undo_snapshots`); and `--tombstone-absent` (with `--source`), which writes the tombstone anyway so an ingest still in flight lands as a no-op; for callers holding an exact id, since a mistyped one would block a future item for good. The TUI's undoable delete leaves rollups and summaries for undo to find; this path re-derives them, including for nodes an old undo snapshot mentioned. `--vacuum` then checkpoints the WAL and rewrites the file so no free page keeps the text. `--json`: `{v, redacted, uids, facts, candidates, observations, undo_snapshots, events, touches, summaries_cleared, fts_optimized, orphaned_nodes, rederived, derived_closed, tombstoned_absent, secure_delete, vacuumed, wal_checkpoint?}`. |

For the interactive counterpart to the review loop, see [the TUI](TUI.md).
