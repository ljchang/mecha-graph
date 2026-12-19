# Integrations: configuration & authentication

Every source and consumer, what it needs, and where credentials live.
Principle (spec §10): local-first — no credential here grants a cloud service
access to graph contents; auth only flows toward *fetching* your own data.

## The `mecha-graph source` CLI

Integrations are managed through a registry at `~/.mecha-graph/config.toml` (chmod 600):

```bash
mecha-graph source list                                # table: kind, enabled, auth state, last ok, items
mecha-graph source add ics --url '<secret-ical>' --me you@example.edu
mecha-graph source add slack --token xoxp-…            # validated via auth.test before saving
mecha-graph source add imessage --db ~/.mecha-graph/chat.db --self-handles '+16035550123'
mecha-graph source add mbox --path ~/Takeout/mail.mbox --me you@example.edu
mecha-graph source add reflect-open --dir /path/to/notes-folder
mecha-graph source test [name]                         # auth/connectivity, no writes
mecha-graph source sync [name] [--full] [--retry-absent]
mecha-graph source enable|disable|remove <name>
```

`add` runs the connectivity test before saving (`--no-test` to skip);
`sync` is what the nightly runs. `bee` and `sessions` self-register — they
need zero config.

## Status at a glance

| Integration | Direction | Auth | Status |
|---|---|---|---|
| Bee | source | `bee login` (token in Bee CLI config) | ✅ authenticated, synced nightly |
| Calendar (ICS) | source | secret iCal URL (capability URL) | ⚠️ one `mecha-graph source add ics --url …` away |
| Hermes sessions | source | none (local file, read-only) | ✅ |
| Claude Code sessions | source | none (local files) | ✅ |
| Slack | source | user token `xoxp-…` (or bot `xoxb-…`) | ✅ built — `mecha-graph source add slack --token …` |
| SMS / iMessage | source | synced copy of chat.db (Mac: Full Disk Access) | ✅ built — `mecha-graph source add imessage --db …` |
| Email (mbox) | source | none — mbox export (Gmail Takeout etc.) | ✅ built — `mecha-graph source add mbox --path …` |
| Reflect Open | source | local Markdown folder, read-only | `mecha-graph source add reflect-open --dir …` |
| llama-server (embed + extract) | infra | none (localhost) | ✅ shared with mecha; :8080 chat, :8081 embed |
| Hermes (agent) | consumer | none (local stdio MCP) | ✅ wired |
| Claude Code (agent) | consumer | none (local stdio MCP) | ✅ wired |
| DB encryption | infra | local keyfile (auto) | ✅ SQLCipher, enabled 2026-08-02 |
| Email (live OAuth) | source | OAuth — lives in FlowMail/macOS | ⏳ FlowMail-side, by design |

## Sources

### Reflect Open

Point `dir` at the folder containing `daily/`, `notes/`, or both. Use an
absolute path so nightly can find the folder from any working directory.
Every part of that path must be a real directory: a symlink anywhere in it
is refused, so give the resolved path.

```bash
mecha-graph source add reflect-open --dir /path/to/notes-folder
mecha-graph source test reflect-open
mecha-graph source sync reflect-open
```

Only one `reflect-open` source can be configured: notes are keyed by their
id or their path inside the folder, so a second folder would overwrite the
first one's notes. `source add` refuses a second. If the config file holds
two, enabled or not, sync fails both and reads neither.

A **separate timer** runs `git pull`. Mecha-graph only reads the local
folder. It never writes, moves or deletes anything there, even with
`retention = "capture_delete"`. Nightly syncs enabled sources and then
runs `reflect-process` to promote structured notes.

- `source test` reads the folder's layout, not its files: it counts the
  Markdown files in place and names what the layout already rules out
  (unreadable entries, misplaced, oversize, symlinks, conflict copies). A
  file only its contents rule out (not UTF-8, empty) shows up at sync. The
  nightly raises an alert when a sync reports any file or folder
  unreadable, and the sync log names the first five with the reason. Sync reads regular
  `daily/YYYY-MM-DD.md` files and regular `*.md` files anywhere under
  `notes/`. It skips symlinks, dot-directories (including `.reflect/` and
  `.git/`), conflict copies (` (conflict ` followed by a date or hash, as sync tools
  write them) and files over 2 MiB. The report
  counts skipped directories without opening them.
- Each episode archives the original Markdown. Its searchable body omits
  YAML front matter. A note whose text does not open with a `#` line gets
  its file name as a `# ` heading, as the zip importer does: the app keeps
  a title in the file name, and `reflect-process`, title search and alias
  linking read it from the body. Fields other than `id`, including `pinned`, go in
  metadata. Wiki links and aliases use the same rules as zip imports.
- A `reflect.daily` episode uses the filename date at midnight and the
  zip importer's key, `daily:YYYY-MM-DD`, so a day read from the folder
  and the same day in an export are one episode and a deleted day stays
  deleted for both. A `reflect.note` uses
  the front-matter `id` or, if absent, a key such as `path:notes/Kiln.md`.
  A valid ULID supplies the creation time in UTC. Other new notes use
  their first sync time.
- Exact keys take priority. For a new key, sync first looks for the
  episode last read from the same path whose key no file now carries: the
  same file under a new key is the same note. Failing that, it compares
  the first `# ` heading or the filename stem, ignoring case and
  surrounding whitespace. One unclaimed matching episode and one new file
  with that title allow adoption. The episode keeps its identity and original time as its key
  changes. No match or an ambiguous match creates a new episode.
  Tombstoned keys stay deleted.
- An episode is never adopted away from a file that is still there. One
  whose file the scan met and could not take (unreadable, not UTF-8,
  oversize, empty, or beneath a folder that would not open) is no
  candidate, and neither is one a file's own path already claims, whatever
  order the files are read in. Such a note is not reported as gone either.
- An adopted note keeps its extraction state when it says the same words,
  spacing aside: the same note written slightly differently by another app
  is not read by the extractor again. One whose words changed since the
  export is read again.
- An empty file, a whitespace-only file and a note that is only front
  matter make no episode and are counted as empty.
- One file never stops the rest. A file or a folder under `notes/` that
  cannot be opened or read,
  that a pull removed mid-scan, that is not UTF-8, or whose name is not
  UTF-8 is skipped and counted as unreadable; a file sync could not read
  is not also reported as gone. A day file not named `YYYY-MM-DD.md`, and
  a folder inside `daily/`, are counted as misplaced. Only the folder
  itself, `daily/` or `notes/` failing to open, vanishing mid-scan or being a symlink, or the
  folder holding neither, fails the sync. Of two files carrying one `id`, the first by path is the note
  and the other is counted. A leading `---` block that is not a YAML
  mapping is the note's own text, so the whole file is the body and the
  note is known by its path.
- Deleting a folder note tombstones its key and its path, so the note
  stays deleted if the file later loses or gains an `id`. Undo lifts both.
  `tombstone rm` lifts one at a time.
- Edits update the same episode. Sync reports adopted, inserted, updated
  and unchanged episodes. It also counts previously imported files that
  are missing from the folder and keeps their episodes.

### Bee (ambient conversations)
- **Auth**: `bee login` (one-time browser flow). Check with `bee status`;
  re-auth with `bee logout && bee login`. Token is managed by the Bee CLI.
- **Auth needs a D-Bus session, which cron does not have.** The CLI keeps
  its token in the Secret Service keyring and reads it over the session
  bus, so under cron it fails with `Cannot autolaunch D-Bus without X11
  $DISPLAY` — a message that names neither the keyring nor the real fix.
  `nightly.sh` exports `DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$(id
  -u)/bus`, which persists across logout/reboot only because lingering is
  enabled (`loginctl enable-linger $USER`); the keyring must also have
  been unlocked by a login at least once. This silently broke bee
  ingestion until 2026-08-13. Second time cron's thinner environment has
  hit this source — the first was `PATH` missing `~/.local/bin`. **Any
  source shelling out to a user-installed CLI needs its environment
  reconstructed explicitly**, and `mecha-graph stats` staleness is what catches
  it (that alert is the reason this was found).
- **Config**: `mode = "stream"` (current setup) — conversations + dailies are
  pulled straight from the Bee API (`bee … --json`) into the encrypted DB;
  the full JSON record is archived to `episode_raw`. No plaintext mirror
  exists (the historical `~/bee-sync` markdown mirror was removed 2026-08-02
  after 1:1 archive verification; mirror mode remains available by omitting
  `mode`).
- **Conversation transcripts**. In stream mode `BeeStreamSource` fetches
  `bee conversations transcript <id> --json` for new `COMPLETED` conversations.
  `MECHA_GRAPH_BEE_BIN` selects the executable and defaults to `bee`.
  Speech stays in `episode_utterance` in the encrypted store. The episode
  body stays the short summary and summary, and `episode_raw` keeps the
  conversation item for native enrichment. Extraction uses speech when
  available. Quotes from such episodes require a matching utterance and
  include its speaker. Dailies and the markdown mirror are unchanged.
- **Retries**. A conversation still processing has `meta.transcript` set to
  `pending`. Empty speech and malformed or mismatched replies give `missing`.
  Each stream sync checks up to 20 such conversations, even behind the
  cursor, using `bee conversations get <id> --json`. Untried conversations
  go first, then the least recently tried, with ties by occurrence and ID.
  An unsuccessful retry increments `meta.transcript_tries` and records
  `meta.transcript_tried_at` in UTC. The mark becomes `absent` at five
  tries for `missing` or 30 for `pending`. Only `source sync --retry-absent`
  reopens retired conversations as `missing` and clears both counters.
  Success clears the mark, both counters and the episode’s `extract_state`
  so the next extraction reads speech. A full sync can refresh a changed
  summary without fetching speech for unmarked historical conversations.
- **Tool failures**. A Bee executable that cannot start stops transcript
  retries for that sync without using a try. A non-zero exit is ambiguous:
  the tool exits the same way for a conversation that no longer exists as
  for a lost login. Such a conversation moves to the back of the queue and
  the pass goes on, stopping after three refusals in a row. If the tool
  answered for any conversation in the pass, each refusal counts as a try
  for its conversation. If it answered for none, the pass asks about the
  newest conversation whose speech is already stored: served, the refusals
  count as tries; refused as well, or with no such conversation to ask
  about, no try is used and the sync reports a tool failure. Ingest reads
  the same signal more strictly: a conversation just listed exists, so a
  non-zero exit while fetching its speech is taken as a tool failure at
  once, and the rest of that sync's new conversations are marked `missing`
  untried for the retry pass. A refusal keeps the mark the conversation
  already has and counts against that mark's own limit; a conversation that
  changes mark starts the new limit from one. The diagnostic gives
  only the spawn error kind or exit status.
- **Monitoring**. `source sync` reports direct and retry stores, outstanding
  pending and missing counts, and retired marks as `given up`. Nightly alerts
  name failed sources and flag tool failures, missing transcripts, and a
  missing report when a Bee stream is enabled. Retired transcripts are
  logged as a count and not alerted. `source list --json`
  returns name, kind, enabled state and mode without probing credentials.
  `extract` reports transcript episodes, windows sent and windows dropped.
- **Privacy**: episodes land as sensitivity `private` — excluded from default
  retrieval; opt in per query (`--private` / `include_private: true`).
- **Read only, and conversations only.** Conversations and dailies are
  read. The device's own suggested facts are not, and nothing is written
  back to the device: no confirm, no delete. (A two-way facts sync existed
  until 2026-12-14; candidates it staged, proposer `bee:suggested`, remain
  in the review queue as ordinary candidates. Its pull had been off since
  2026-08-28: six live facts ever out of about 1,700 processed, a 38% human
  accept rate, and a misattribution bias toward the owner. Everything it
  staged is archived at
  `~/.mecha-graph/archive/bee-facts-2026-08-28.jsonl.gz`.)

### Calendar — the identity bridge (§5.1); highest-value config left to do
- **Auth**: a *secret iCal address* — a capability URL; anyone holding it can
  read your calendar, so it is treated as a credential.
  - Google: Calendar → Settings → (your calendar) → *Integrate calendar* →
    **Secret address in iCal format**. If leaked: *Reset* on that same page.
  - Outlook: Settings → Calendar → *Shared calendars* → Publish → ICS link.
- **Config**: put it in `~/.mecha-graph/nightly.env` (chmod 600, never in the repo):
  ```
  MECHA_GRAPH_ICS_URL=https://calendar.google.com/calendar/ical/.../basic.ics
  MECHA_GRAPH_SELF_EMAIL=you@example.edu
  ```
  (See docs/OPERATIONS.md — gitignored — for this machine's values.)
  The nightly fetches it to `~/.mecha-graph/calendar.ics` and ingests. Manual
  alternative: drop any exported `.ics` at `~/.mecha-graph/calendar.ics`, or run
  `mecha-graph ingest ics <file> --me <your-email>` directly.
- Multiple calendars: add more `mecha-graph ingest ics` lines in the nightly, or
  concatenate ICS files — events are idempotent by UID.

### Agent sessions (Hermes + Claude Code)
- **Auth**: none. `~/.hermes/state.db` is opened read-only;
  `~/.claude/projects/*/*.jsonl` are plain files. No writes ever.
- **Config**: paths overridable via `mecha-graph ingest sessions --hermes/--claude`.

## Infrastructure

### llama-server (embeddings + Tier-7 extraction)

Replaced ollama on 2026-08-20. Not for tidiness: ollama runs its own
`llama-server` underneath, so the choice was never about the engine — only
about who sets the flags. Running both meant **two copies of the same 35B
model** resident at once (57.5 GB of a 121 GB unified pool), at a different
quantisation, under a chatml template override, with `--context-shift` on and
`--reasoning-budget` absent, so reasoning ran unbounded. What exactly caused
the 300 s extraction timeouts is **not established** — the measured
contributor is contention (two copies on one GPU put generation at 28 tok/s
against a 79.8 baseline); unbounded reasoning is plausible and was never
isolated.

- **Auth**: none — localhost.
- **Two endpoints, because llama-server holds one model per process:**
  - chat/extraction — `MECHA_GRAPH_CHAT_URL` or `[llm] base_url`,
    default `http://127.0.0.1:8080`
  - embeddings — `MECHA_GRAPH_EMBED_URL` or `[llm] embed_url`,
    default `http://127.0.0.1:8081`; on the owner's box that port is a
    systemd socket that starts the model on first connection and stops it
    after ten idle minutes (mecha's `scripts/llama/`), so a first request can
    wait a cold start (~4 s) — `Embedder::health_within` waits it out, and a
    503, reset or 5xx is "there, not ready", never "absent"
- **Shared by default, never duplicated.** `Backend::resolve` probes
  `{base_url}/health`; if anything answers, it is used as-is (a 503 is a
  server loading a model, and is waited for, never spawned over) — as long as it
  is llama-server: `connect` refuses a server that answers `/health` but not
  `/props`, because on a router what it serves cannot otherwise be told, so a
  bare OpenAI-compatible endpoint (vLLM, a proxy) is not supported as the chat
  endpoint. Installed beside mecha that is mecha's own server, holding the
  model once. The client deliberately has no code that looks for mecha or
  reads its config. mecha-graph-core knows nothing about any agent (lib.rs
  rule 1), and a user running their own llama-server gets the shared path
  for the same reason. The one place mecha's files are touched is the
  binary's opt-in holds directory (below), which `nightly.sh` names only
  where mecha made it.
- **Behind a router, the client follows the loaded model.** Every request
  names whatever model the router has loaded at that moment, not the one
  loaded when the run began. A request that lands mid-swap waits up to 15 s
  for the router to settle. So a long run goes on with the model the owner
  picked, instead of loading its own back, and each episode is recorded
  under the model that extracted it.
- **`[llm] holds_dir`: holding a shared router per episode.** With
  `holds_dir = "~/.mecha/holds"` in `~/.mecha-graph/config.toml`, `extract`
  takes a hold there for each episode, in the file protocol a model switch
  waits on (`mecha-graph/src/holds.rs`). A switch then lets the episode in
  flight finish, and an episode doesn't start while one is pending.
  - It's a config key, not an environment variable, so every run honours it,
    not only the nightly (ARCHITECTURE.md's rule for an opt-in on mecha).
  - Unset, nothing is held. Set, it never degrades: a directory that isn't
    there, or a config that can't be read, stops extraction with an error
    instead of running unheld.
  - A switch still pending after 30 minutes, or a switch file that can't be
    read for 10, stops extraction for the night with an error. The episodes
    stay pending.
- **Starting a server is opt-in, gated on `[llm] model_path`.** A machine that
  has not named a GGUF cannot start one, which is the whole safety property:
  probe-and-spawn on its own would answer a transient outage of mecha's server
  by loading a second 20 GB copy — silently, at 03:30, for the rest of the
  night. Nothing ever spawns at a URL that already answers, and a managed
  server is killed when the process exits.
- **The served model is discovered, not asserted.** A single-model
  llama-server ignores a request's `model` field, so `GET /props` →
  `model_alias` is what gets recorded in `extract_state.model`. A mismatch
  against an explicitly pinned `[llm] model` warns rather than refuses: a
  nightly that dies the first time you try a different model in the TUI would
  make the graph's health depend on remembering to edit a second config.
- **A llama-server router is the exception** (mecha's :8080 since
  2026-09-27). Its bare `/props` is a placeholder (`role: "router"`,
  `model_alias: "llama-server"`) and the request's `model` field *selects*.
  So the served model is the one resident in `GET /models` (from a list whose
  every status is known); when that cannot be told, the configured model is
  used only if the router lists it, and otherwise `connect` refuses before the
  first request. Reading the placeholder as the model cost 100 extractions and
  30 summaries on 2026-09-27 — refused requests that extract marked attempted.
- **Embedding config**: `[llm] embed_model`, `embed_dims`, `embed_max_chars`
  (env: `MECHA_GRAPH_EMBED_MODEL`, `_DIMS`, `_MAX_CHARS`).
  `embed::ensure_vec_dims` reconciles the `vec0` tables to `embed_dims` by
  rebuilding them — destructive by necessity, since vectors of a different
  width or model are not convertible — and `embed_meta` records
  (model, dims, prompt wording, and the passage cap). A store recorded
  before the cap was has an unknown cap and is refused until
  `embed --rebuild`, once, after upgrading. `mecha-graph embed` refuses to add vectors
  to tables holding another identity at the same width, or vectors with no
  recorded identity at all (a snapshot older than `embed_meta`; readers
  treat that state the same way) —
  `embed --rebuild` re-embeds everything; `precheck` turns its semantic tiers (and
  auto-accept) off, `dedupe-facts` refuses, and vector search drops
  out — keyword search answers alone, with a warning, and the
  context pack carries `vector_search_off: "<why>"` — rather than compare
  across one. `embed` records the identity before the first vector
  lands, so an interrupted run resumes.
- **`evidence_off: true`** on a pack or other fact-bearing response means
  evidence measurement or quote retrieval failed. Treat unknown support
  as unverified. A missing excerpt can reflect that failure. Healthy
  responses omit the key. Each failure also produces a stderr warning.
- **The model name decides the prompt wording and the cosine thresholds**
  (`embed_model::KNOWN_MODELS`), matched exactly:

  | `embed_model` | dims | document | query (retrieval) |
  |---|---|---|---|
  | `harrier-oss-v1-0.6b` | 1024 | bare | `Instruct: {instruction}\nQuery: {text}` |
  | `embeddinggemma-2` | 768 | `title: none \| text: {text}` | `task: search result \| query: {text}` |
  | `wemm-embedding-omni-5b` | 2560 | `<\|im_start\|>user\n{text}<\|im_end\|><embedding>` | `<\|im_start\|>user\n{instruction}.\n{text}<\|im_end\|><embedding>` |

  Statement-vs-statement (`Dedup`) vectors use the same instruction on both
  sides for harrier and WeMM, and `task: sentence similarity | query:` for
  EmbeddingGemma — its one symmetric prompt. Any other name keeps harrier's
  wording and warns once.
- **Cosine thresholds follow the model, and an unmeasured one switches its
  stage off.** A cosine scale belongs to one model: measured on identical
  text, a same-claim pair scores 0.8650 on nomic and 0.6926 on
  Qwen3-Embedding-0.6B. Each threshold comes from its env var, else its
  `[llm]` key, else the model's table entry:

  | `[llm]` key / env var | what reads it | harrier | embeddinggemma-2 | wemm-embedding-omni-5b |
  |---|---|---|---|---|
  | `embed_dup_threshold` / `MECHA_GRAPH_EMBED_DUP_THRESHOLD` | precheck semantic dedup + rejection memory, `dedupe-facts` default | 0.97 | 0.975 | 0.976 |
  | `embed_flag_threshold` / `MECHA_GRAPH_EMBED_FLAG_THRESHOLD` | precheck similar-flag, review groups, `accept`/`reject --like` | 0.83 | 0.875 | 0.858 |
  | `embed_restatement_threshold` / `MECHA_GRAPH_EMBED_RESTATEMENT_THRESHOLD` | precheck `--triage` fold lane (band up to the dup line) | 0.90 | 0.921 | 0.921 |
  | `embed_global_group_threshold` / `MECHA_GRAPH_EMBED_GLOBAL_GROUP_THRESHOLD` | `review --groups --across-classes` | 0.90 | 0.921 | 0.921 |
  | `embed_knn_threshold` | nothing: removed 2026-12-14 with the kNN linker; a config that sets it still loads | — | — | — |

  The harrier column is harrier's own calibration. The other two were
  rate-matched to it on the owner's graph (2026-12-11): each line passes the
  same share of statements (by nearest neighbour, over 4,000 candidate
  statements) that harrier's does.
  Each column holds at its model's native width (1024, 768, 2560). A
  known model at any other `embed_dims` (a truncated width is another
  scale) counts as unmeasured, as below, unless you set the keys yourself; at any other cap it keeps its lines (they compare statements,
  which no cap reaches). `embed_dims` defaults to 768, so a config naming
  harrier needs `embed_dims = 1024` beside it to keep its thresholds, and
  one naming `wemm-embedding-omni-5b` needs `embed_dims = 2560`
  (`embeddinggemma-2`'s native width is the default). Naming one of the
  three at its native width and re-embedding puts all four lines **live**,
  `precheck --auto-accept` included. An unknown name, or a known one at
  another width, has all four **unset**. Unset and not overridden, the stage
  that reads it is **skipped, never run on harrier's number**: precheck
  drops the lanes that need it and prints `SEMANTIC TIERS OFF — …` naming the
  model and the key. **With the dup or flag line missing it also accepts and
  mints nothing**: the whole queue is held (`HELD BLIND — <n>`), every night,
  until the key is measured or the run is asked to be blind
  (`--no-semantic`) —
  nightly.sh raises an ALERT on it; the CLI's
  grouping and `--like` verbs refuse unless given `--threshold`; the TUI's
  group view says which key to set. A value outside [-1, 1] is ignored with
  a warning, and so is a flag or restatement line at or above the dup line
  (the dup arm is tested first, so such a lane could never fire). Measure on your own store (`dedupe-facts --threshold`,
  `calibrate-groups`, whose sweep starts at 0.80 for the three measured
  models and at 0.50 for any other) before setting one, and before
  `precheck --auto-accept`. `nightly.sh` and `nightly-mecha.sh` both raise an
  ALERT on `SEMANTIC TIERS OFF —`. An install that never set `embed_model`
  recorded its index as the placeholder `embed`; writing the real name in
  to get its thresholds costs one `embed --rebuild` (the placeholder could
  have been any model), and "put the old model back" means unsetting the
  key again.
- Serve an embedder with
  `llama-server -m <gguf> --port 8081 --embeddings --pooling last --embd-normalize 2`.
  `--pooling last` is for the causal (decoder-only) embedders — harrier and
  WeMM; a bidirectional one such as EmbeddingGemma takes the pooling its
  model card names, and llama-server must hold each of its inputs whole in
  one physical batch (`-ub`). The graph's own cap (`embed_max_chars`, 8,000
  characters for `embeddinggemma-2`) sits well inside that, and is part of
  what a stored vector is: a store records it, and a store written at
  another cap is refused like one written by another model. A passage the server refuses as too long
  (`too large to process … physical batch size`, or past the context) is cut
  and retried — in proportion to the sizes the refusal states, else by
  half, at most six times — and the cut is logged with the input's position
  and sizes (never its text); a multi-input batch splits first. A cut
  vector is stored as the passage's, so the row is no longer pending; the
  cut is recorded in `event_log` (kind `embed_cut`, ids and sizes only)
  for as long as that vector stands, and every `embed` ends with
  `EMBED CUT — <n> …` naming every such row — `nightly.sh` raises an ALERT
  on it each night until they are repaired. To re-embed one whole, raise
  `-ub` / `-c`, delete its row from `vec_episode` / `vec_fact` /
  `vec_rejected`, and run `embed`; the record clears itself.

mecha's `docs/LLAMA-SERVER.md` is the full operational reference: slot
geometry, KV arithmetic, the measured `-np` table, and the request contract.

### Database & encryption
- DB: `~/.mecha-graph/graph.db` (override `MECHA_GRAPH_DB` or `--db`). Dir is chmod 700.
- **SQLCipher-encrypted at rest.** Key resolution on every open:
  `MECHA_GRAPH_DB_KEY` env → `MECHA_GRAPH_DB_KEYFILE` → a local keyfile (0600) →
  plaintext; see docs/OPERATIONS.md (gitignored) for this machine's
  values. `mecha-graph encrypt` migrated the store in place with count
  verification; `mecha-graph decrypt --out <path>` writes an ephemeral plaintext
  snapshot for a tool that cannot read SQLCipher.
- **Back up the keyfile separately from the DB file** (e.g. a password
  manager) — without it the graph is unrecoverable; with only it, an
  attacker still needs the DB file.
### Retention & streaming — the lifecycle of raw data

**Decision (2026-08-02, revised): stream where possible; capture-then-delete
where files are unavoidable. Plaintext residue trends to zero.**

Reflect Open always archives the raw text and leaves the live folder untouched.
Other file sources support three retention modes (`--retention` on `mecha-graph source add`, or
`retention = "…"` in config.toml):

| Mode | What happens | When |
|---|---|---|
| `keep` (default) | files untouched | while building trust in extraction |
| `capture` | full raw archived to `episode_raw` *inside the encrypted DB*; files kept | transition |
| `capture_delete` | archived, then the plaintext file is deleted — only after the archive row is verified present | end state |

**Streaming beats all three when available** — plaintext never exists:
- **Bee**: `mode = "stream"` (current setup) pulls conversations + dailies
  straight from the Bee API (CLI `--json`); the full JSON record is always
  archived.
- **Calendar (URL)**: fetched and parsed in memory; no cache file.
- **Slack**: always streamed (API → DB).
- **iMessage / mbox**: inherently file-based (chat.db copy, Takeout export) —
  use `--retention capture_delete`; the transfer file is deleted after every
  episode's raw is archived, and the next sync re-creates it.

**Re-processing after deletion is guaranteed**: enrichment, embedding, and
Tier-7 extraction all read from the DB (`episode_raw` fallback where needed),
so prompt/schema improvements re-run against the archive — `mecha-graph raw <uid>`
shows the archived source item. Streamed Bee utterances are stored separately.
`mecha-graph redact` deletes both the archive row and the utterances.

### At-rest architecture (final, 2026-08-02)

The design converged on **stream-first + encrypted archive**, which made a
separate encrypted vault unnecessary (a gocryptfs vault was built, then
removed before ever being used — see git history if it's ever wanted again):

1. **SQLCipher on `~/.mecha-graph/graph.db` is the at-rest layer.** It holds the
   distilled graph AND the full raw archive (`episode_raw`) for every
   streamed/captured episode — the DB is the system of record.
2. **No long-lived plaintext exists.** Bee streams from its API; calendar
   URLs parse in memory; Slack is API-native; iMessage/mbox transfer files
   are `capture_delete` (archived → verified → deleted).
3. **The keyfile is the single secret.** Back it up in your password
   manager, separate from any DB backup. Threat model, honestly stated:
   this protects against DB-file leaks (stray copies, backups); a thief who
   images the whole disk gets the keyfile too — the mitigation for that
   class is OS-level disk encryption (LUKS), a reinstall-level decision.
4. **Plaintext remnants can exist outside mecha-graph**: agent session transcripts
   may quote graph content, and the distilled boot-context file (chmod 600)
   holds it by design. See docs/OPERATIONS.md (gitignored) for this
   machine's values.

Backups: copy `graph.db` (it's ciphertext at rest) + keep the keyfile in
the password manager. `mecha-graph decrypt --out` produces plaintext snapshots; treat
those as ephemeral.

## Consumers (MCP)

The server is `mecha-graph-mcp` — stdio transport, no network listener, no auth
surface; access = ability to execute the binary as you.

- **Hermes** — an entry under `mcp_servers` in `~/.hermes/config.yaml` whose
  `command` is `mecha-graph-mcp`; the key you give it is the name its tools
  appear under. Restart Hermes to pick it up.
- **Claude Code** — wired at user scope:
  `claude mcp add --scope user graph -- mecha-graph-mcp`.
  Verify with `claude mcp list`; remove with `claude mcp remove graph`.
- Any other MCP client: point it at the same binary, stdio transport.
- After `cargo install mecha-graph-mcp`, running servers keep the old binary
  until their host app restarts.

### Remote access — MCP over SSH (laptop → graph host)

The graph lives on one host; other machines get live access with zero local
state by running `mecha-graph-mcp` through SSH (Tailscale authenticates). See
docs/OPERATIONS.md (gitignored) for this machine's values:

```bash
# on the laptop — verify the transport first:
echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' | \
  ssh -T -o LogLevel=ERROR examplehost \
  '$HOME/.cargo/bin/mecha-graph-mcp'
# expect a single JSON line back ({"id":1,...serverInfo...})

# then register it:
claude mcp add --scope user graph -- ssh -T -o LogLevel=ERROR examplehost \
  '$HOME/.cargo/bin/mecha-graph-mcp'
```

The single quotes matter: they defer `$HOME` to the graph host's shell, so a
laptop with a different home path still names the host's binary.

Notes: `-T` + `LogLevel=ERROR` keep stdio clean (any motd/banner corrupts
JSON-RPC); use the absolute binary path (non-login shell, no PATH); writes
(`kg_upsert`) work identically — fact writes land in the graph host's staging
queue, episode writes (kind='episode') land as source-owned evidence whose
extracted facts stage on the next nightly.
Multiple simultaneous clients are fine (SQLite WAL + busy_timeout).
If full offline replicas are ever wanted instead, the uid-based `mecha-graph sync`
design is queued — the schema already carries sync identities.

## The credentialed sources in detail

### Slack
- **Get a token**: create an app at api.slack.com/apps → *OAuth & Permissions*
  → add **User Token Scopes**: `channels:history`, `groups:history`,
  `im:history`, `mpim:history`, `channels:read`, `groups:read`, `im:read`,
  `mpim:read`, `users:read`, `users:read.email` → *Install to Workspace* →
  copy the `xoxp-…` token. (A bot `xoxb-…` token also works but can't see
  your DMs or channels it isn't invited to.)
- `mecha-graph source add slack --token xoxp-…` — validated via `auth.test` first.
- What it does: `users.list` seeds every workspace member as a person with
  `slack_uid` **and** email identifiers (merges with calendar/email people
  deterministically); messages land one episode per channel-day. DMs are
  sensitivity `private`; channels `personal`.
- Tunables in config.toml: `max_channels` (default 50), `max_pages`/channel.
- Revoke: uninstall the app from the workspace, or rotate the token.

### SMS / iMessage
- **No API — a file**: sync a *copy* of the Mac's `chat.db` over Tailscale:
  `rsync mac:~/Library/Messages/chat.db ~/.mecha-graph/chat.db`
  (grant the Mac-side terminal Full Disk Access once; add the rsync to the
  nightly or a Mac-side launchd job). The DB is only ever opened read-only.
- `mecha-graph source add imessage --db ~/.mecha-graph/chat.db --self-handles '+1603…,you@x.com'`
- Identity: `handle.id` (E.164 phone or email) → deterministic
  `node_identifier`. Phone-only contacts get named after the number until a
  richer source supplies the real name — the identifier makes the merge
  automatic later. All episodes `private`.
- v1 limitation: messages whose body lives only in `attributedBody`
  (typedstream) rather than `text` are skipped.

### Email (mbox)
- **No credentials**: point at any mbox export — Gmail Takeout
  (takeout.google.com → Mail), Apple Mail export, mutt archives.
- `mecha-graph source add mbox --path ~/Takeout/mail.mbox --me you@example.edu`
- One episode per thread (References/In-Reply-To chains); bulk mail
  (List-Unsubscribe / List-Id / Precedence: bulk) is dropped at ingest (§5.3).
- Live sync remains FlowMail's job on macOS (it holds the Gmail/Outlook
  OAuth, spec §3); this path is for corpus backfill without new credentials.

## Credential hygiene

- `~/.mecha-graph/nightly.env` is chmod 600 and outside the repo; nothing secret is
  ever committed (`.gitignore` also excludes `*.db`).
- The ICS URL and the Bee token are the only two credentials in the pipeline
  today; both are revocable at their source (Google reset / `bee logout`).
- MCP server binds nothing: stdio only (§10's "loopback only" satisfied by
  not opening a socket at all).
