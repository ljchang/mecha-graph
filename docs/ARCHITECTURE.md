# Architecture — the mental model

One sentence: **episodes are evidence, nodes are things, facts are beliefs,
and the context pack is the product.** Everything in mecha-graph is machinery that
turns raw records of your life into a token-bounded, provenance-carrying
slice an agent can trust.

```
 SOURCES          EVIDENCE            WIRING              BELIEFS           PRODUCT
 (bee, cal,   ┌─────────────┐   ┌──────────────┐   ┌─────────────────┐   ┌─────────┐
  slack,   ──▶│  episodes   │──▶│   mentions   │──▶│ fact candidates │──▶│ context │
  github,     │ (append-    │   │ episode↔node │   │  → review →     │   │  pack   │
  sessions,   │  only raw   │   │   (M:N)      │   │  facts (bi-     │   │ (ranked,│
  reflect,    │  records)   │   │              │   │  temporal)      │   │ bounded)│
  mbox, …)    └─────────────┘   └──────┬───────┘   └─────────────────┘   └─────────┘
                                       │
                                ┌──────┴───────┐
                                │    nodes     │  people · projects · orgs ·
                                │  (entities)  │  topics · places · tasks · …
                                └──────────────┘
```

## The four layers

### 1. Episodes — evidence (append-only)

An episode is the raw record that *something happened*, before any
interpretation: one Bee conversation, one calendar event, one Slack
channel-day, one GitHub repo-day, one agent session, one Reflect note.

The read-only [Reflect Open folder](INTEGRATIONS.md#reflect-open) and
the one-off zip importer share `reflect.daily` and `reflect.note` episodes,
backlinks and alias matching. The folder importer can adopt an unclaimed
zip episode by unique title, preserving its row, UID and occurrence time.

- Keyed by `(source, source_id)` — re-ingest is **idempotent**; a
  `content_hash` detects edits (e.g. a re-exported Reflect note updates in
  place, never duplicates).
- `occurred_at` is when it happened in the world (not when we saw it —
  that's `ingested_at`; the distinction matters below).
- `sensitivity` tiers gate retrieval: `private` episodes (all Bee
  transcripts) are excluded from default search; callers opt in.
- Episodes are **never edited or deleted**. The two exceptions are
  deliberate: `mecha-graph redact` (true delete, §10) and nothing else. When a fact
  turns out wrong you supersede the fact — the episode that spawned it
  stays, because it's the answer to "where did we learn this?"
- For file-based sources the full original is archived to `episode_raw`
  *inside the encrypted DB*, verified, and only then is the plaintext file
  deleted (`capture_delete`). Stream sources never touch disk at all.

For new streamed Bee conversations, the summary and the spoken evidence
have different jobs. Search, embeddings, episode display and summaries
still use Bee’s short summary and summary in `episode.body`.
`bee::enrich_from_stream` still reads the original conversation item from
`episode_raw`. Migration `V032_EPISODE_UTTERANCE` stores the transcript
separately in the encrypted database, ordered by episode and sequence.
This lets extraction read the words people used and lets a reader check
a claim against those words. Reading Bee’s paraphrase a second time can
turn an error in the summary into both a fact and its apparent support.

`db::COPY_TABLES` carries the speech through encryption, forks and plaintext
exports. Treat decrypted copies as containing private conversations.
Edit and delete snapshots include the utterances for undo. Both
`redact::redact_uid` and `redact::redact_source` purge them along with
the raw record and undo copies.

### 2. Nodes — things (the entity layer)

People, projects, orgs, topics, places, goals/areas/tasks, events,
documents. A **closed type set** — extractors return null rather than
invent types, because open-ended types cause junk-node explosion.

Identity is layered, strongest first:

- `node_identifier` — deterministic keys (email, phone, slack_uid, url,
  cwd/path). Two sources asserting the same identifier ARE the same
  entity; this merges with no model and no review.
- `node_alias` — names and nicknames, indexed. Aliases that map to more
  than one node ("two Victors") **never auto-link**; ambiguity is
  surfaced to the caller, and a user's answer is written back as a
  permanent alias — resolution *learns*.
- `canonical_name` — the display name, scanned alongside aliases.

Event/document nodes are retrieval *targets*, never query anchors: a
meeting literally titled "Nadia" must not shadow the person.

An **entity merge** moves the duplicate's links to the kept node, keeps
its name as an alias and replaces the duplicate with a `node_redirect`
row in the same savepoint. A later merge points all earlier ids directly
at the survivor. A live id always wins, even if it was reused. Deleting
the target removes its redirects. **A merge still has no undo.**

The CLI's `entity` command and MCP's `kg_entity`, `kg_related`, `kg_timeline`,
`kg_verify`, `kg_pending` and `kg_task_list` try saved ids before names.
When they follow a redirect, JSON includes the current id and
`redirected_from`. Name resolution itself is unchanged. `graph::get_node`
checks only the exact id. Repairs (`merge`, `move-*`, `rename`, `retype`,
`alias`, `unalias` and `kg_upsert` with `kind=alias`) reject a merged id
and name its replacement so the caller can review the target before writing.

### 3. Mentions — the wiring (episode ↔ node, M:N)

`mention` rows connect episodes to the nodes they involve. This table is
load-bearing far beyond what it looks like:

- **Entity timelines** ("show me everything with June") are mention scans.
- **Filter-first retrieval** (§8.1): when a query names an entity, the
  candidate set collapses to episodes *mentioning* that node before any
  ranking runs. An episode whose text says "flowmail" but has no mention
  edge is invisible to a flowmail-anchored query — text match is not
  membership. (This is why linking quality matters more than ranking.)
- **Co-occurrence statistics** (NPMI) that propose edges read this table.

Mentions carry their `extractor` (attendee, alias, backlink, temporal_join,
reflect, manual) and a confidence — provenance all the way down.

### 4. Facts — beliefs (interpreted claims, bi-temporal)

A fact is a claim connecting nodes: `Nadia –works_at→ Bayview Institute`, with
a natural-language `statement` ("Nadia works at Bayview Institute.") because
sentences embed and retrieve well while triples traverse well — store
both, embed the sentence, walk the triple.

- **Two timelines per fact**: *valid time* (when it was true in the world:
  `valid_from`/`valid_to`) and *system time* (when we believed it:
  `ingested_at`/`invalidated_at`). You can ask "what was true in March"
  and "what did I believe in March" separately. Supersede, never delete.
- **Predicates are a controlled vocabulary** (with an alias table), or
  `works_on`/`working_on`/`is_working_on` become three relations.
- On assertion, fold or duplicate of a live fact, `observation_count`
  counts each supporting episode once. Assertions without an episode
  count individually unless the method marks agent or probe writing or is
  an aggregate derivation (`npmi`, `temporal_join`, `linker:*`, `rule:*`).
  This preserves the owner's `manual` and `user` assertions. The trail
  also records observations that supply no support. A node merge moves a
  colliding copy's trail onto the kept fact and raises the counter only by
  the independent support that trail adds.
- Episode-backed facts cite their source episode. A structured assertion
  from a node identifier, such as a mail-domain affiliation, records its
  extractor and observation without inventing an episode.
- **Beliefs have a polarity.** A negative fact ("Nadia does *not* work
  at NYU") is rejection memory: it records that something was asked and
  answered, so nothing re-proposes it. Traversal (`fact_current`, the
  `edges` view, linkers, GTD, stats) is positive-only — a negative edge
  would be a bug — while every *display* path serves both polarities,
  because the surfaces where you'd re-ask are exactly where a denial has
  to be readable.

**Four ways a belief stops being current**

| | Means | Sets |
|---|---|---|
| supersede | replaced by a better value | both timestamps |
| decay | true then, false now (the world moved) | valid time only |
| expiry | a shadow fact went too long without support or use | valid time only, with a `belief_expired` event |
| never-true | we were wrong to believe it at all | system time + a zero-length valid window |

Decay and expiry leave `invalidated_at` NULL. Both keep the earlier
period visible to `facts_as_of` without penalising the producer. A
never-true retraction collapses valid time to a point so no as-of date
serves it. All four remove the fact from live retrieval.
`kg_timeline` still shows the whole history.

## How episodes become facts: the trust ladder

Nothing skips the ladder. Each rung is cheaper-and-more-precise first
(§7), and the rung determines whether the result writes directly or must
be staged for review:

| Rung | Mechanism | Writes |
|---|---|---|
| Deterministic keys | email / slack_uid / cwd / attendee lists | direct (mentions, identity) |
| User-authored | TUI capture, Reflect typed notes, `b`-bind aliases | direct, high confidence |
| Alias/name scan | known names found in episode text | direct mentions (unambiguous only) |
| Temporal join | Bee recording overlaps calendar meeting | direct mentions, confidence < 1 |
| Statistical (NPMI) | frequency-corrected co-occurrence | direct `related_to`, capped confidence |
| Embedding kNN | mean-centered node centroids, similar contexts (removed 2026-12-14; what it staged stays in the queue) | **staged** as candidates |
| Structural (Adamic-Adar) | shared graph neighborhoods (removed 2026-12-14 with the Horn rules; what they staged stays in the queue) | **staged** as candidates |
| LLM extraction | gemma reads episodes, proposes facts | **staged** as candidates |

For episodes with utterances, `extract::extract_settled` sends one
request per window from `extract::transcript_windows`. Lines include the
speaker and elapsed time from the first utterance. Each window holds up
to 6,000 characters including newlines and repeats the previous two
utterances for context. If those would crowd out new speech, fewer are
repeated. An oversized line is clipped only for the model. The first 40
windows are eligible and the report counts the rest as dropped. The
transcript prompt warns against guessing who spoke or treating background
media as evidence.

Extraction ranks candidates by confidence across the episode. For multiple
windows it keeps the strongest version of each fact, matching normalized
subject, predicate and object (or statement when there is no object).
Commitments match on the normalized deliverable. Each window adds room for
eight facts and four commitments, up to provisional episode limits of 24
facts and 12 commitments. A single answer still allows eight facts and
four commitments. The extraction counts reflect candidates actually staged.
All windows must succeed before `extract::extract_episode` writes anything.
One failed window invokes the same canary and retry rules as a failed
single request. Episodes without utterances use the existing body path,
including while a transcript is pending. `PROMPT_VERSION` stays at 2.

The staging queue (`fact_candidate`) is the membrane between "a model
said so" and "the graph believes it": **extraction proposes, promotion
disposes.** `mecha-graph precheck` auto-triages that queue — duplicates of known
facts are rejected and recorded as a sighting (the counter moves only for
new independent support), in-queue repeats collapse,
conversational recaps ("X discussed Y") are dropped as bloat since the
episode already records them, contradictions on single-valued predicates
are flagged and always held for a human. With `--auto-accept`, only the
autonomy ladder can accept clean novel candidates. Trusted classes qualify
and sampled classes qualify except for the one-in-ten spot check. A vet
verdict of `supported` stays on file and has no effect on that decision.
The usual rules still mint eligible candidates as shadow facts or hold
them for review. With `--triage` (opt-in, set from the
owner's own verdict history), two more lanes run: a restatement of a live
fact — same subject, predicate and object, no longer, not negated, cosine
between the model's restatement and dup lines (0.90–0.97 on harrier) — is
folded into it as an observation, and a claim about a
subject the graph knows nothing about and that fewer than three claims
name is rejected as a one-off (minting and the lane count one pool, so the
third mention mints the node instead). What reaches the TUI review screen
is meant to be only what genuinely needs a decision.

Every cosine line belongs to one embedding model at one width
(`embed_model::KNOWN_MODELS`, docs/INTEGRATIONS.md): a model with none
measured, or stored vectors of another identity, switches the semantic
lanes off and precheck says `SEMANTIC TIERS OFF —`, rather than run on a
borrowed scale.

**A precheck that cannot look decides nothing.** With no embedding server,
another identity's vectors, no dup or flag threshold, live facts of which
none has a vector (an index never built: a fork, or a restored backup
before its first `embed`), or an embed call that
failed mid-run, it neither auto-accepts nor mints: the candidates stay
queued and it says `HELD BLIND — <n>`. The similar flag is the only thing
holding a near-twin out of both lanes, and on 2026-12-14 a pass that woke
the on-demand server into a full GPU accepted 855 and minted 1,699 without
it. The exact-text lanes, the one-off-subject reject and recurring-subject
node minting read no vector and still run. `--no-semantic` is the one way
to ask for a blind run that writes.

**One gap remains, on purpose.** When only some live facts lack a vector,
the pass is not blind: a candidate whose near-twin is one of those facts is
neither flagged nor held, and can be accepted or minted beside it. Holding
on any gap would hold every second pass of an ordinary night, because a
fact minted by one pass has no vector until the next `embed`. Each
nightly therefore embeds immediately before its precheck: `nightly.sh` as
part of its GPU-gated sweep, and `nightly-mecha.sh` before the 08:00 pass,
which until 2026-12-15 ran no `embed` and so compared candidates against a
graph missing everything the night pass had minted or accepted. In both,
a failed `embed` skips that run's precheck: a partial gap does not hold the
queue, so after a failed embed the pass would decide against up to a whole
night's missing facts. A failure a pause can cure (the on-demand server not
up yet) is retried once, embed and precheck together; a bad embedding URL
or another model's stored vectors are settings, raised as an ALERT and not
retried. The run
reports the count (`unvectored_live_facts`, printed as `<n> live fact(s)
have no vector yet`), and with an `embed` just before it a non-zero count
means that embed did not finish: both nightlies raise an ALERT on it, and on
the scan-cap line (`queue at or past the 10000-item scan cap`).

`mecha-graph evidence [--json]` opens the store with `db::open_read_only`.
In one snapshot, `evidence::report` uses the same `fact_current` view and
`retrieval_touch` keys as `stats::health`. It matches candidate decisions
to the founding episode and extractor, marking ambiguous routes
`undetermined`. It counts distinct episodes, source kinds and UTC dates from
each fact's citation and asserted or corroborated `fact_observation` rows.
The report also groups pending candidates by age and precheck flags and
applies `ladder::HUMAN_VERDICT_SQL` to past decisions, as `review --proposers`
does. Both formats show aggregates without fact text. Historical
`durable_supported` and `agent_kg_upsert` routes still describe past
decisions. Since migration 30 the ladder marks its own acceptances on
the candidate row (`accepted_by_ladder`), and a marked acceptance is
`precheck_auto` without a tie-break. The mark is on the row because
`_migrations` does not travel with a fork or snapshot. An unmarked `auto`
row is historical and keeps its ambiguity. The `works_at` section counts each live person-to-org fact
once against live `affiliated_with` links to org nodes. A matching org
wins even if there are other affiliations. The other buckets cover
only different orgs and no orgs. An address does not establish employment.

The report and serving call `trust::measure_facts` to classify a batch of
facts from their citations and observation trails. A Bee or Reflect summary shares an
origin with that family's records for the UTC day. Session imports share
an origin by session ID. Other sources use the episode key, so mail and
Slack quotes and forwards can still count separately. The prefix before
the first dot gives the source kind. Owner verification, structured
evidence (`trust::is_structured_extractor` or a calendar attendee observation)
or two source kinds confirm a fact. One kind needs
two dates and two origins for repeated support. The rest are unverified.
Aggregate derivations provide no sightings. The report also excludes
episodes stamped by `kg_upsert` and observations whose method or episode
source marks them as agent or probe writing (`episode::own_source`).
The report counts each acceptance route by evidence tier in
`tiers.by_route`. For example, `precheck_auto.unverified` counts facts
attributed to the ladder that still lack corroboration. The stored
`fact.tier` tracks acceptance. It supplies no evidence on its own.
Reading a fact leaves its support and acceptance unchanged. A logged
retrieval can postpone expiry.

`mecha-graph org-identity --ror <PATH> [--apply] [--json]` streams an
operator-supplied ROR v2 dump and counts distinct active registry ids.
Both modes require an existing database. The default opens the graph with
`db::open_read_only` and reports `would_write`. With `--apply`,
`db::open_existing` runs migrations and the same planner reads and writes
in one transaction. Both formats show only counts and fixed labels. The
match counts describe the graph before any changes.

An exact normalised name or alias can identify an organisation. Acronyms
alone never qualify. If several records match, the planner checks the
institutional mail domains of people with live `works_at` links to that
node. One agreeing candidate suffices. For several candidates, a unique
exact host or a single common ancestor among the candidates settles the
match, unless the two rules disagree. Text employers contribute only to
the report. Existing ROR keys stay put. When unkeyed nodes compete for
one id, the first in node id order gets it and the others count as
`ror_held_by_another_node`. Merging them is a separate decision.

The `mail_domains` report still counts people across all their addresses.
For affiliations the planner resolves each institutional domain separately,
using the same whole-label matching and tie breakers. It reuses the org
holding the ROR id, including one keyed in this plan. If no node holds the
id and it is a name or alias candidate of any existing org node (unresolved,
keyed to another record, or keyed in this plan), or an existing org node is
named by the record's display name or one of its acronyms, the planner skips
both node creation and affiliation and counts the pair under
`org_node_may_exist`. A unique name does not key a node whose own people
(through `works_at`) write only from hosts the record does not have
(`org_domain_disagrees`). Registering `affiliated_with` also puts it in the
extraction grammar, which lists every predicate; an extracted affiliation is
an ordinary candidate from extractor `llm` and gets no structured standing. Otherwise it creates the missing org with the registry
display name (falling back to a label) and no extra aliases.

The planner checks all `affiliated_with` rows in `fact` for each person–org
pair. A live positive counts as `affiliation_already_present` even if older
rows exist. With no live positive, any negative, invalidated or closed row
counts as `affiliation_decided_before`. Only pairs with no history reach
`fact::assert_fact`, so reruns add no observations and respect prior decisions.

The structured `maildomain` extractor confirms only the address claim
`affiliated_with`. Students and alumni can have institutional addresses,
and an address can be stale. V029 sets the annual change rate to 0.23 for
new and auto-registered `affiliated_with` predicates, matching the
re-verification rate for `works_at`. The command never changes or corroborates
`works_at`. A local alias that would redirect an affiliation to another
predicate stops the operation before any graph writes.

The agent write door, `kg_upsert` in `mecha-graph-mcp/src/main.rs`, stages
every fact proposal and returns a candidate id. The caller's confidence
is recorded on the proposal and cannot trigger acceptance.
Every episode the tool writes gets `meta.via = "kg_upsert"`
(`episode::VIA_KEY`, `episode::VIA_AGENT_DOOR`), overwriting the caller's
value. `trust::measure_facts` gives a stamped episode no credit whatever
`source` the caller named. For a fact proposal the door stores the
extractor through `trust::agent_label`: any label that is not already an
agent's becomes `agent:<label>`, so a caller can name neither a structured
importer nor an independent method. A fact an agent's or an aggregate method
founds starts at zero observations.
Every new agent write door must stamp episodes and label its proposer with
`trust::agent_label`.

`kg_task_create` and `kg_task_update` write task associations directly.
Neither tool takes a proposer label, so both use `agent:task` for new
`about` and `waiting_on` facts. These links start unverified and appear
under `agent_task` in the evidence report. The board uses the predicate
and the link's validity to file a task, independently of its evidence tier.
The owner's `task-about --add` uses `manual` and starts confirmed.
Existing links retain their original extractor.

The evidence report, fact assertions and confidence recomputation share
the sighting rules in `trust`. A stamped episode or an `agent:` or `probe`
prefix on either the episode source or the observation method excludes
the observation from support. The method check applies even without an
episode. The trail keeps the declared confidence, but it cannot set the
founding prior. A fact founded this way starts at zero observations and,
without user verification or a class prior, confidence 0.5.

Precheck records restatement folds and both exact and semantic duplicates
of live facts as corroborations. Duplicates keep the candidate's method.
Only a new eligible sighting increments the counter, and precheck
recomputes confidence from the trail. Redaction and undo use the same
filter when adjusting counts. On existing rows, `observation_count` is
historical and `mecha-graph recompute-confidence` does not backfill it.

### Expiry of unsupported shadow facts

Accepted facts (`fact.tier = 'reviewed'`) never expire by time, whatever
their evidence tier. We preserve acceptance history. For older facts the
graph cannot tell whether the owner accepted a fact by hand or a machine
accepted it automatically. Serving already discounts weaker evidence by
tier. Only shadow facts can lapse, including facts with an unknown
acceptance value, following `Fact::is_shadow`.

`expire` uses `trust::measure_facts` for both reviewed and shadow facts.
The provisional windows in `expiry.rs` are 90 days for Unverified shadows
and 365 days for Repeated shadows. Confirmed facts never expire by time.
The sweep requires no review and never changes trust. If measurement
fails, it exits with `evidence_off` and closes nothing. An unreadable
clock on a fact subject to expiry also stops the run before the first close.

The clock starts at the latest of ingestion, the last eligible sighting's
`fact_observation.observed_at` and the last fact retrieval in
`retrieval_touch.last_at`. All three are system times. Importing an old
message today starts a new clock today. The episode date still helps
determine the evidence tier. Only asserted and corroborated sightings
with an eligible episode and method reset the clock. Agent, probe and
aggregate observations cannot reset it. Retrieval is a conservative
stand-in for useful use until we can measure that directly. A result
can reach a context pack without helping the reader.

Denials preserve rejection memory. Corrections, aggregate derivations
(`fact::is_aggregate_method`) and all `gtd::TASK_ENTITY_PREDICATES` stay
out of expiry. The board derives previous waits from closed `waiting_on`
edges. The decay sweep rechecks NPMI independently.

`flag_shown` records past displays. The sweep protects both sides of
current single-valued node conflicts and contested positive and negative
claims using the live conditions in `flags.rs`. It also protects a live
fact with a disputed observation and any statement named by a pending
`precheck_contradicts` flag. Precheck records only the statement, so
every exact match stays protected until the proposal leaves the queue.

The report counts each protected fact once, under the first matching
reason in this order — `denial`, `aggregate`, `correction`, `task_association`,
`dispute`, `confirmed`, `accepted`. An accepted fact with Confirmed evidence
therefore counts under `protected.confirmed`. The report keeps the
`by_acceptance` shape with `reviewed` at zero and both `shadow` and `total`
equal to `eligible`. Every eligible fact has the same acceptance route,
so the sweep skips route classification.

If the cap leaves nothing to close or no fact qualifies, `--apply` returns
the report without creating a run. Otherwise it calls
`fact::close_valid_time` and writes `belief_expired`
events to `event_log` with the run id, tier and closing time. The
`expiry_run` event records the run id, time and counts. The closes and
events commit together. As with decay, the existing FTS and vector rows
stay in place and live reads filter them out. A later assertion starts
a separate fact with its own evidence trail.

Undo clears `valid_to` only for a closure still owned by that run.
It counts a live replacement or any dispute the sweep would protect as
a conflict and leaves that fact closed. It logs `expiry_undone` for
each reopened fact and `expiry_undo_run` for the totals. Ledger order
distinguishes runs even in the same second. Undo leaves the clock alone.
`evidence` counts facts still closed by expiry by their tier at closure.
`verify --fact` identifies an expired reference and `stats` excludes
expiries from the decay count. `ladder::class_utility` uses `expiry::ACTIVE`
to keep every fact still closed by expiry in its class's eligible count.
An earlier fact retrieval still counts as a hit. This keeps a sweep from
raising a class's retrieval rate by removing misses or pushing the class
below the minimum sample size. Undo returns the fact to the usual live
opportunity window.

## Retrieval — filter first, rank second

Embedding "when did I last meet June?" yields a vector about the
*question*, not about June. So the router (§8):

1. **Detects entities** in the query deterministically (alias +
   identifier scan — sub-millisecond, not an LLM), plus `#tag` filters
   and time expressions.
2. **Classifies intent**: LOOKUP ("when did I last…") is answered from
   the `person_interaction` rollup with no embeddings at all; AGGREGATE
   ("who do I interact with most") reads rollups/counts; RECALL does
   hybrid search.
3. **Filters first**: entity and tag filters collapse the candidate set
   via mentions *before* ranking.
4. **Ranks** with BM25 (porter-stemmed FTS5) + vector similarity fused by
   RRF, facts and episodes competing on one scale.
5. **Packs**: the result is a context pack — ranked items with kind,
   source, timestamps, and provenance ids, truncated to a token budget.
   If entity resolution was ambiguous, the pack says so and the consumer
   is expected to ask, not guess.

Only *live* beliefs are served: the search indexes cover every row ever
written, so retrieval filters retracted facts explicitly rather than
trusting the index to forget them.

Search, entity facts and boot memory multiply relevance by 1.0 for
confirmed facts, 0.95 for repeated facts and 0.8 for unverified facts.
These weights are provisional. Missing support counts as unverified.
Shadow facts get one additional multiplier of 0.8 (`SHADOW_WEIGHT`).
At equal relevance and evidence tier the accepted fact ranks higher.
A stronger shadow match can still reach the pack and earn review through
retrieval. The router adds demand and sorts again without reapplying
either weight. Accepted facts win ties in both sorts. Entity reads
measure up to three times the requested limit, selected by weight,
observation count and recency before reranking.

Served facts carry `evidence_tier`. A denial never carries a `quote`
because its citation may affirm the claim it rejects. Positive facts
below confirmed can carry a quote when available.
Prefer a linked candidate's excerpt if it occurs verbatim
in an eligible cited episode. Otherwise show up to 240 characters from
the citation, near the statement or object if found. The excerpt shows
what was cited. It does not establish that the statement is true.
Where utterances exist, `trust::quotes` checks the exact excerpt,
statement and object against individual utterance text. It prefixes the
matching speech with its speaker. An empty needle cannot match, and a
citation with no matching utterance contributes no quote, even if the
summary is short or contains the claim. `trust::measure_facts` still
counts the episode as one source of support.
`verify::check` reads the same utterances beside the body when it looks
for the sought term, so a fact taken from speech is not reported as
residue because the summary words it differently.
Search requires an explicit opt-in for private excerpts. Historical
reads show support on file today.

As-of search and timeline reads include only public and personal facts,
quotes and episode previews by default. Use `include_private: true` on
`kg_search` or `kg_timeline`, or `--private` on CLI `query --as-of` and
`entity --as-of`, to include private material.

For as-of search, CLI and MCP JSON identify each fact's group by the
resolved entity name in `entity`. Both return up to 25 facts per entity
and set `truncated` if any group has more. If no entity resolves,
`unresolved` contains the full query as its only element. A known entity
with no facts at that date yields empty `items` and omits `unresolved`.
The TUI entity list shows the evidence tier and omits quotes.

Node context keeps its `facts` strings and pairs them in order with
`fact_evidence`. Node context and router packs charge fact quotes to
their token budgets. The 500-token boot digest shows only the tier
alongside each fact to leave room for people and projects. The router
adds flags after budgeting, so each flag pairs its `fact_uids` with
tier-only `fact_evidence` in the same order. Probe targets pair their
existing tuples with `stale_evidence` and `verify_evidence`. Tasks
expose evidence on each `about` link and next to the current and past
`waiting_on` names.

The envelope omits each of the following fields when it has nothing to report.

- **`flags`** (≤2) — problems mecha-graph detected in what it is about to
  return: a contradiction on a single-valued predicate, a denial
  contesting a served belief, a fact past its predicate's half-life.
  mecha-graph detects with provenance; the consumer judges whether to act. Same
  division as ambiguity, generalized.
- **`scope`** — whether this pack could see facts, evidence, or both.
  A verifier has to know what an answer *could* have drawn on;
  `facts_only`/`evidence_only` are how two readers can be given
  deliberately blind halves of the same question.
- **`vector_search_off`** — why a recall was ranked by keywords alone: the
  stored vectors are another model's, or carry no recorded identity, and
  a query is never ranked against another geometry. In-band for the same
  reason as `scope`: a verifier must be able to tell a thin pack from a
  degraded retriever, and a stale index (unlike a down server) stays
  stale until someone re-embeds.
- **`evidence_off: true`** means evidence measurement or quote retrieval
  failed on this read. Facts stay visible. Unknown support defaults to
  `unverified`. A quote failure leaves measured tiers intact and omits
  excerpts. The marker appears on each affected JSON envelope, or on
  affected rows when a CLI command returns an array. Healthy reads omit
  it even when every fact is unverified. Each failure also warns on stderr.

## Time, privacy, and ops

- **Future episodes are not interactions**: a scheduled meeting is not
  "last met". Rollups exclude `occurred_at > now`.
- **At rest**: the DB is SQLCipher-encrypted (`~/.mecha-graph/db.key`, 0600);
  `capture_delete` removes transfer files after verified capture. Reflect
  Open always leaves the live files in place. Analytical
  snapshots come from `mecha-graph decrypt` and are transaction-pinned.
- **Nightly** (03:30 cron): source sync → `reflect-process` →
  linker cascade → decay → read-only expiry preview → GPU-gated embed +
  LLM extract → precheck → scope summaries → `MEMORY.md` boot context → health alerts. Everything is
  cursored and idempotent; a missed night just catches up.
- **Eval**: `~/.mecha-graph/eval/gold.jsonl` (outside the repo — it is mined
  from real episodes; `--gold` or `MECHA_GRAPH_GOLD` override) is a regression
  guard run after any
  router/linker change. Recall@10 = 1.00 is the floor, not a score.

## Boundaries — what lives here, what lives in the agent

mecha-graph and mecha (`~/Github/mecha`) are deliberately separate repositories
with **no compile-time dependency in either direction**. The entire
interface is the MCP tool namespace (`kg_search`, `kg_upsert`, …, which carry
their own `kg_` prefix, so a consumer registers them unprefixed); mecha's own eval suite tests against a *fixture* graph server, not
against mecha-graph itself. Settled 2026-08-12; the reasoning is worth keeping
because it will be re-litigated.

**The model's interface is MCP; the owner's pages also use the CLI.** mecha
reaches the graph two ways, and the split is deliberate. Everything a *model*
in a mecha run may read or write goes through the MCP tools above. mecha's
web server also runs the `mecha-graph` binary directly for the owner's own
pages — the curation lane (`merge`, `proposals …`, `rename`, `alias`,
`new-person`), the compose window's address book (`contacts`) and the task
board's manual order (`task-position`) — because those are things the owner
does or sees in a page and a model should not: an address book on the model's
surface is a bulk read of private contacts for any run that asks, and a merge
or a reorder there would let a run rearrange the owner's data. It is the same
binary, the same database (`$MECHA_GRAPH_DB` or the default path) and the
same key resolution the MCP server uses; `$MECHA_GRAPH_BIN` names it when it
is not on `PATH`, and a mecha that cannot spawn it says the binary is missing
(503) rather than answering empty.

**Two opt-in runtime dependencies: the board's closures and extraction's
holds** (the first ruled 2026-09-25, mecha's `APPRAISAL-WIRING-DESIGN.md`
row 1c, option A3; the second added 2026-09-28, below). A task
moved to `done` or `dropped`, or reopened, is a verdict mecha records on its
closure record and appraises; the TUI's status keys used to write it
straight here, where mecha never saw it. With `[board] close_through =
"mecha"` in `~/.mecha-graph/config.toml`, the TUI hands exactly those moves
to `mecha tasks set <task> --status <s> --surface graph-tui` (`--only-open`
on a close) and writes nothing itself; mecha's own graph server makes the
write through `kg_task_update`, and the TUI reads the row back to confirm it
landed here. What the opt-in changes, and what it does not:

- **Without it, nothing is different.** No code looks for mecha; standalone
  installs keep the direct write. Moves between open statuses stay direct
  even when opted in — they are not verdicts.
- **The CLI checks the same route** (`closure::route`). With the opt-in,
  `task-update` refuses a close or reopen, including any other edits
  in that command. Use `mecha tasks set <task> --status <status>` on the
  default board. `task-create` treats an initial `done` or `dropped` as a
  close and refuses it too. Create the task open first.
- **With it, the route never degrades.** A missing program, an unreadable
  config, or a board on any database but the default one (a fork, another
  `--db`) refuses the move with nothing written. The child runs without
  `MECHA_GRAPH_DB`, so the server it starts opens the default database — the
  one the TUI must be on. `done` ↔ `dropped` is refused too: it crosses no
  line, so mecha would record nothing, yet it changes a recorded closure's
  verdict — reopen, then close.
- **Still no compile-time dependency either way**, and `mecha-graph-core`
  still knows nothing about any agent: it parses a command string; the argv
  and the `graph-tui` surface live in the `mecha-graph` binary
  (`src/closure.rs`). The MCP server remains the write path mecha uses.
- **It is a config key, not an environment variable**, on the `[llm]
  model_path` precedent: a permission granted by being explicitly
  configured. The environment variables here name locations and secrets; an
  opt-in carried in the environment would be lost by the next shell that
  did not export it, and silently reverting to the direct write is the
  failure the opt-in exists to prevent.

**Task state lives on the board row** (`task_detail`). The owner moves a
task to `working` when work begins. It appears alongside `next` at the
front of the open board. Schema 33 adds optional free-text `notes` and a
separate `now` flag, initially false. Notes start no work. Schema 34 adds
`shape` for the kind of work and `lane` for who will do it. Both start
as NULL until someone reads the task. A shape of `unknown` means someone
read it and could not tell what kind of work it needs. Moving a task
leaves these fields alone.

**Owner projects** (schema 36). Only `project_detail.listed_at IS NOT NULL`
means the owner listed the node. Graph discovery and the weekly review
still work with unlisted nodes. A listing uses the same detail row for any
container type so a goal can keep its goal data and its tasks. The CLI
owns listing writes. Task readers join the listed parent for rank and
layout, including on closed tasks. Changing layout never writes task shape.
Archive extends `status` with `archived` because pausing or finishing work
has a different meaning. Restore sets `active`.

A listed node must stay a container, even when empty. Retyping between
containers preserves the listing. A merge transfers the listing to an
unlisted survivor. When both are listed the survivor keeps its own
layout, status and listing time and takes the best non-null pin. Automatic
repair skips a listed duplicate, including when the survivor is also
listed. The deletion helper refuses a listed node. Episode redaction
reports orphaned nodes and leaves them in place. Source upserts preserve
the listed identity and register incoming names as aliases, so another
ingest cannot undo an owner's rename or retype.

**Activity and pins** (schema 37). Existing ranks survive as pins because
the previous store cannot distinguish a drag from an assigned rank. New
listings have a null rank. Insert pins in increasing rank order into the
list of other projects sorted by descending activity, breaking ties by
newer detail row first. Pinning and unpinning leave activity alone. A
listing, rename, retype, layout or archive change counts, as do changes
on current tasks and departures recorded in the task log.

**Someday** (schema 37). The `task_activity` view reads creation,
completion, task events, task links and the last actual edit. Access
updates `nodes.updated_at`, so that timestamp cannot measure idleness.
Edit triggers cover changes such as scheduling and manual position that
lack log lines. The park writer checks this same activity value inside
the update. A return clears `parked_at` and `parked_by`, including on an
owner status change. The `someday` event records `active` to `parked` or
the reverse. Only status transitions can be closures. MCP actor claims
cannot authorize a return or override a filing correction.

**Every task keeps a log** (`task_event`, schema 31). Creation records
the initial status. Each move adds a line so time in each status can be
read from the log. Since schema 33, setting or clearing `now` records
the old and new boolean words. A note edit records only `notes` and
`changed`, including when the owner clears the text. A `shape` or `lane`
event records the previous word (NULL the first time) and the new word.
Writers check `gtd::TASK_SHAPES` and `gtd::TASK_LANES`. The board and log
show unfamiliar words from newer builds as `unknown`.

- **The line is written by the writer, in the same savepoint as the
  change.** `gtd::set_task_status_by` is the one writer of a task's
  status after creation. `gtd::create_task_with_fields` and extraction's
  commitment path are the two creators. A failed log write rolls back
  the change, including the whole acceptance during extraction.
  A test reads every source file of
  the three crates and counts the SQL that writes a board row, so a new
  writer fails it.
- **A parent change adds one `project` line** in the same transaction.
  The `to` word is `applied`, `changed` or `cleared`. Separate
  `from_project_id` and `to_project_id` fields preserve the original ids
  across redirects. Creation, direct filing, repair, merge and task
  conversion use the same writer. A vouch changes no parent. Adoption
  and pin edits change no task. The old id on an owner clear or change
  blocks subsequent automatic reapplication, following redirects for
  both tasks and projects.
- **Work events are the exception to that first rule** (schema 35).
  `gtd::record_work_event` appends an observation and changes nothing on
  the board: an offer made, shown, taken, declined or expired, a brief
  proposed or approved, an ask raised or answered. `kg_task_update` takes
  one as call metadata, never as an argument, and such a call names the
  task, optionally who is calling, and nothing else. The kinds and the changed field names are closed
  sets and the ids at most 64 plain characters, so a line is a poor place
  for text and no field is meant to hold any. `at` is
  the caller's claim of when the act happened, since a retry may come
  later; a time more than five minutes ahead is refused. A retry with the same event id
  and the same content is acknowledged and adds no line, and the same id
  with anything else is refused.
- **Unchanged fields add no lines.** `gtd::write_task_details` runs in
  the creation or edit savepoint. A task created with notes, a true
  flag, a shape or a lane gets those lines immediately after its creation.
- **`actor` and `surface` are what the caller said** (`gtd::Who`), stored
  as given and NULL when the caller said nothing, except that project
  and Someday events map absent and unfamiliar actors to `unknown`. The CLI task
  writers default to `graph-cli`. Direct filing, parking, returning and
  status edits on parked tasks default to `owner`. A filing that moved
  because a node was merged, retyped or repaired records `harness`, whoever
  asked: an `owner` line means the owner took that label off that task. The MCP tools take the words
  as optional arguments that their schemas do not list (a schema is what
  a model reads, and these are for the calling program) and fall back to
  `mcp` for the surface; the TUI
  writes `graph-tui` on its direct route; extraction writes `extract`. A
  close or reopen the TUI hands to mecha arrives through `kg_task_update`,
  and reads `mcp` with no actor until mecha passes the words on. A caller on the MCP
  surface can say anything, so `actor` is never evidence that the owner
  acted. Each word is one short plain label, so the log cannot carry
  text.
- **The log holds ids, short labels and times.** It has no foreign key to
  the task: a task that is retyped or deleted keeps its lines and gets no
  closing one, and a task merged into another keeps its lines under its
  old id, which `node_redirect` maps to the kept node.
- **Core still knows nothing about any agent.** Project actors use the
  closed words `owner`, `run`, `harness`, `model` and `unknown`.

**Extraction's holds** (2026-09-28, the owner's choice after a nightly
extraction undid a model switch). With `[llm] holds_dir =
"~/.mecha/holds"`, `extract` holds mecha's router one episode at a time,
in the file protocol mecha's `hold.rs` defines (`src/holds.rs`, pinned by
`the_files_are_the_ones_mecha_reads`). A switch then waits for the
episode in flight. The same rules as the TUI's opt-in:

- **Without it, nothing is different.** Nothing is held. Every request
  still follows the router's loaded model (`ChatClient::follow_settled`),
  which is agent-agnostic and needs no opt-in.
- **With it, the guard never degrades.** A missing directory or an
  unreadable config stops extraction with an error.
- **Still no compile-time dependency**, and `mecha-graph-core` knows only
  a gate (`extract_pending_gated`). The protocol lives in the binary.
- **A config key, not an environment variable**, for the reason above. The
  first draft was an environment variable, and a hand-run `extract` went
  unheld (found on review of #24).

### Why separate

**Durability asymmetry — the decisive argument.** mecha-graph holds an
encrypted, migration-versioned store of a life; it is irreplaceable if
corrupted. mecha holds agent behaviour, which is replaceable and
*should* be replaced as models and harnesses change. You do not fold a
durable asset into a disposable tool. Expect mecha-graph to outlive whatever
harness is currently in front of it.

**The boundary carries the security model.** mecha's taint interlock
treats a mecha-graph read as arming both taint legs, and mecha's eval has cases
asserting exactly that (`web-then-memory`: taint private+untrusted,
`blocked_sends: 0`). That analysis only works because reading mecha-graph is an
*external* act. Merge the two and "reading my own memory" versus
"reading mecha-graph" blurs precisely where it currently needs to be sharp.

**§2 is only enforceable across a crate boundary.** "mecha-graph-core knows
nothing about any agent" has repeatedly produced better designs by
pushing orchestration out — the `ask_ada` route, pack flags that
*describe* rather than decide, mecha-graph not writing into mecha's mailbox. In
one workspace that constraint erodes by convenience.

**Multiple consumers.** Claude Code and Hermes over MCP, and the `mecha-graph`
CLI; FlowMail is a future consumer on macOS. Even at
one real consumer the MCP surface costs nothing already being paid.

### The two invariants that keep the split clean

Both are current practice. Violating either is what would actually
create redundancy between the repos:

1. **mecha-graph's own interface stays non-conversational** — commands,
   tables, keystrokes. The moment mecha-graph grows a chat surface there are
   two harnesses.
2. **mecha never stores facts** — it produces episodes through
   `kg_upsert` and reads context packs. The moment mecha caches graph
   state there are two graphs and a sync problem.

### Two interfaces because there are two modes

The direct interface (`mecha-graph` CLI + TUI) is load-bearing, not a
convenience:

- it is the **unmediated correction channel** — if the only way to fix
  the graph is to ask an agent, there is no ground-truth path;
- it is the **audit surface for autonomy** — auto-accepting classes of
  fact is only safe if their output can be inspected without a model
  in between;
- **bulk work is keyboard work** — cluster review with a marked set
  beats conversing about a thousand candidates.

| Mode | Surface | For |
|---|---|---|
| conversational, in-context, reactive | mecha | point-of-use flags, questions, corrections in flow |
| direct, bulk, deliberate | `mecha-graph` CLI/TUI | cluster review, schema authoring, health, forks |

Most apparent duplication between the repos is nominal — the same word
for different jobs. mecha-graph's review queue holds *world facts*, mecha's
holds *behaviour rules*. mecha-graph's `sensitivity` is static classification
on a row; mecha's `taint` is dynamic flow control on a conversation.
mecha-graph's eval measures retrieval quality; mecha's grades agent traces.
Only two overlaps are real: the class/outcome ledger (same state
machine, different substrate — share the written mechanism, implement
twice) and scheduling (mecha's `cron.rs`/`trigger.rs` is the better
one; `scripts/nightly.sh` stays as the standalone fallback).

### mecha-graph is the agent's declarative memory

ACT-R — already borrowed for base-level activation (§11.5) — splits
**declarative** memory (chunks) from **procedural** memory (production
rules). That split answers "should mecha-graph be mecha's memory system?":

| Memory | Content | Home |
|---|---|---|
| **semantic** (declarative) | facts about people, projects, orgs | **mecha-graph** |
| **episodic** (declarative) | what happened, including the agent's own sessions | **mecha-graph** (`sources/sessions.rs`) |
| **procedural** | reflexion rules — "check the graph before searching the web" | mecha `~/.mecha/learning/` |
| **working** | the live conversation, compaction | mecha runtime (state, not memory) |
| **operational** | outbox, triggers, messages, liveness | mecha files (infrastructure) |

So mecha-graph already *is* mecha's declarative memory: the session-end
distiller writes episodes through `kg_upsert`, `sources/sessions.rs`
ingests sessions, and §8.3's boot digest supplies opening context.

The litmus for anything new is the one that already routes corrections:
**"would the user ask an assistant about this later?" → mecha-graph. "Should
the agent behave differently next time?" → the harness.**

Procedural memory stays out of mecha-graph even though bi-temporality,
provenance and supersede would all be useful for rules — it is not
world knowledge, it is model-specific, and a harness swap should not
inherit the previous harness's habits. Revisit only if rules reach the
hundreds.

The boundary that genuinely blurs: *agent* episodic memory with
retrieval ("what did I try last time this build failed?"). Session
*content* is often world knowledge and belongs here; the operational
residue ("tried X, it failed") is procedural and does not.

### One graph, not many

`MECHA_GRAPH_DB`/`--db` makes a second graph free today, and it is still
usually the wrong move: a second graph **splits the entity space**.
The same person in two graphs means schema drift, identity mismatch,
no cross-graph query, and a reconciliation problem needing machinery
this project deliberately declined to build.

Partition inside one graph instead — `sensitivity` tiers, annotation
tags, and the `scope_id` parent chain (§4.5) are the axes that already
exist. Note `scope_id` is hierarchical containment, not tenancy.

The one case where a separate graph is right is a **shared or team
graph** with genuinely different ownership and access. That is real
federation, and it is the condition under which the parked
peer-to-peer reconciliation work (Semantic Gossiping, cycle
consistency — covered in the internal research notes) becomes relevant again.

## A worked example

A Reflect note titled `Iris Calder` with `Type: #person`,
`Email: iris.calder@example.com`, `Company: Westfield`:

1. `mecha-graph ingest reflect` streams it from the export zip → **episode**
   (`reflect.note`, keyed by the note's stable id), raw markdown archived,
   zip deleted after verification.
2. `mecha-graph reflect-process` sees the type tag → resolves the email
   **identifier** → attaches to the *existing* Iris node rather than
   creating a duplicate; `Company: Westfield` becomes a **fact**
   (`works_at`, extractor `reflect`, pointing at this episode); the
   episode gets a **mention** of Iris.
3. `mecha-graph link` scans every episode for known names → more mentions;
   NPMI notices who co-occurs with Iris unusually often → `related_to`
   facts.
4. A query for "iris westfield" detects the entity, collapses to episodes
   mentioning her, ranks, and returns a pack whose items each carry the
   uid you'd need to trace any claim back to this note.
