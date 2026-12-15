#!/usr/bin/env bash
# The mecha-side half of the nightly: everything that needs the CHAT model on
# llama-server, run after mecha-graph's own sweep has finished with ollama.
#
#   1. vet    — judge pending candidates in the auto-accept classes
#   2. embed, then precheck --auto-accept --triage — bank the verdicts vet
#      just filed, against a graph that includes last night's facts
#   3. gossip — probe one or more entities, rotating
#
# Install:  crontab -e  →  0 8 * * *  .../scripts/nightly-mecha.sh
#
# Precheck toggles are shared with nightly.sh and read from the same file,
# ~/.mecha-graph/nightly.env: PRECHECK_AUTO_ACCEPT=0, PRECHECK_TRIAGE=0.
# (was gossip-nightly.sh; renamed 2026-08-16 when vet moved in.)
#
# ── Why vet is here and not in nightly.sh ────────────────────────────────────
#
# Because it is the missing link in the auto-accept lane, and the 2026-08-16
# run proved it: extraction added 397 candidates and precheck auto-accepted
# ZERO, because the durable lane requires a per-candidate vet witness and
# nothing had filed one. The queue went 3800 → 4275 in a night. vet ran only
# when a human typed it, so the lane ran on fuel nobody was pouring.
#
# It lives here rather than in mecha-graph's nightly for the same reason gossip does:
# vet is a mecha agent run needing llama-server (8080), while mecha-graph's extraction
# needs ollama, and on unified memory those two contend. This script is the
# seam between the repos — mecha-graph's nightly stays pure mecha-graph.
#
# Order matters: vet FILES verdicts, precheck CONSUMES them. Running precheck
# first would bank nothing, which is exactly last night's result.
#
# ── Why gossip rotates, and why that needed fixing ───────────────────────────
#
# The Selector ranks by demand × slot-gaps × λ-staleness, where demand is
# `retrieval_touch` — "bumped for every item that enters a returned pack".
# Gossip reads the graph about its target, so probing an entity RAISES that
# entity's demand: one target went touches=2 (score 2.20) to touches=28
# (score 6.73) after one probe, and won the next night by a wider margin. A
# self-reinforcing loop, on a pool of only nine viable targets.
#
# The clean fix is upstream — gossip's own reads should not count as demand —
# but that is a change to mecha-graph's touch accounting with a schema question
# attached. This is the cheap correct one: skip anything probed in the last
# GOSSIP_COOLDOWN_DAYS, and it fails open (no history ⇒ nothing excluded).
#
# ── Why the cooldown is keyed on the ATTEMPT, not the output ─────────────────
#
# It used to read the gossip JSONL, on the reasoning that "the JSONL already
# records entity and timestamp" — which is true of every probe that produced
# a row, and silently false of every probe that did not. Gossip needs two
# independent sources ("one witness cannot gossip"); an entity with a single
# source is refused, exits 0, and writes nothing. So it never entered the
# cooldown, while the Selector went on ranking it highly for exactly the
# missing slots gossip is structurally unable to fill.
#
# One entity was therefore re-probed every night from 2026-08-28 to
# 2026-09-01 (and on 2026-08-20), burning one of three nightly slots forever:
# the log said `probed:` three times a night and the audit said
# `gossip audit across 2 run(s)`, which is where the gap was visible.
#
# The ledger below records the ATTEMPT, so a refusal ages exactly like a
# success. Same shape as the Bee push failure fixed alongside it: an outcome
# that leaves no record cannot be aged, so it repeats forever.
set -uo pipefail
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PKG="${MECHA_GRAPH_BIN:-$REPO_DIR/target/release/mecha-graph}"
MECHA="${MECHA_BIN:-$HOME/.cargo/bin/mecha}"
LOG_DIR="$HOME/.mecha-graph/logs"
LOG="$LOG_DIR/mecha-nightly-$(date +%Y%m%d).log"
GOSSIP_OUT="$LOG_DIR/gossip-$(date +%Y%m%d).jsonl"
# Every probe attempt, whatever it produced. Read by the cooldown.
PROBE_LEDGER="$LOG_DIR/probed-$(date +%Y%m%d).jsonl"
VET_OUT="$LOG_DIR/vet-durable-$(date +%Y%m%d).jsonl"

ENTITIES="${GOSSIP_ENTITIES:-3}"
COOLDOWN="${GOSSIP_COOLDOWN_DAYS:-7}"
VET_LIMIT="${VET_LIMIT:-40}"
WORKSPACE="${GOSSIP_WORKSPACE:-$LOG_DIR}"

# The classes the auto-accept lane can actually admit (DURABLE_CLASSES in
# precheck.rs, llm-proposed). Vetting anything else files opinions that no
# lane consumes — useful for a human, but not for draining the queue. Keep
# this list in step with precheck.rs or vet spends the night on classes whose
# verdicts change nothing.
DURABLE_PREDICATES=(uses works_on works_at authored collaborates_with
                    member_of located_in related_to contains discussed_during)

umask 077
mkdir -p "$LOG_DIR"

# ── Retention, and the trap in it ────────────────────────────────────────────
#
# Nothing prunes this directory today: `nightly.sh`'s `find -name
# "nightly-*.log"` does not match `mecha-nightly-*.log`, `gossip-*.jsonl`,
# `probed-*.jsonl` or `vet-durable-*.jsonl`. Growth is a few hundred KB a
# night and the cooldown re-parses the whole history each run, so it is not
# urgent — but it is unbounded, which is a slow way to become urgent.
#
# **The trap is for whoever adds the prune, so it is written down before
# they do.** `probed-*.jsonl` is not a log: it IS the cooldown ledger. A
# prune that deletes a file inside GOSSIP_COOLDOWN_DAYS silently forgets
# those attempts, the entities in them look fresh again, and the nightly
# re-probes a target it probed this week — the exact bug this branch exists
# to fix, reintroduced by a housekeeping change that looks unrelated.
#
# Any retention here must keep `probed-*.jsonl` for strictly longer than
# GOSSIP_COOLDOWN_DAYS, and should key on the same cutoff the reader uses
# rather than a second hard-coded number that can drift from it.
log() { echo "[$(date '+%F %T')] $*" >>"$LOG"; }

log "=== mecha nightly start ==="
for bin in "$PKG" "$MECHA"; do
    [ -x "$bin" ] || { log "FATAL: $bin not executable — nothing ran"; exit 1; }
done
if ! curl -sf -m 5 http://127.0.0.1:8080/health >/dev/null 2>&1; then
    log "llama-server on :8080 not answering — skipping tonight"
    exit 0
fi

# ── 1. vet ───────────────────────────────────────────────────────────────────
# kg_pending's `unjudged_by` means a rerun EXTENDS coverage rather than
# re-judging the same oldest N, so a class with nothing new costs one cheap
# call and moves on.
for pred in "${DURABLE_PREDICATES[@]}"; do
    if timeout 30m "$MECHA" vet --proposer llm --predicate "$pred" \
        --limit "$VET_LIMIT" --record --out "$VET_OUT" >>"$LOG" 2>&1; then
        log "vetted: llm/$pred"
    else
        log "vet FAILED (exit $?): llm/$pred — continuing"
    fi
done

# ── 2. bank the verdicts ─────────────────────────────────────────────────────
# mecha-graph's nightly already ran precheck hours ago, before these verdicts existed.
# This second pass is what turns them into accepts.
# Same flags as mecha-graph's nightly, under the same toggles, read from the file
# nightly.sh sources (same path resolution) — cron exports nothing, so an
# off-switch written in the documented place must reach both halves or it
# only half works. Only these two are taken, each in a subshell, so nothing
# else in nightly.env leaks into this script; the file wins, as it does in
# nightly.sh.
#
# A file that exists but will not source fails closed — both toggles off,
# loudly — through the helper nightly.sh uses, so one file cannot get two
# answers from the two halves.
. "$REPO_DIR/scripts/nightly-env.sh"
NIGHTLY_ENV="${MECHA_GRAPH_DIR:-$HOME/.mecha-graph}/nightly.env"
NIGHTLY_ENV_STATUS="$(nightly_env_status "$NIGHTLY_ENV")"
case "$NIGHTLY_ENV_STATUS" in
    ok | absent) ;;
    *) log "ALERT: $NIGHTLY_ENV is $NIGHTLY_ENV_STATUS — precheck toggles forced OFF" ;;
esac
PRECHECK_AUTO_ACCEPT="$(nightly_env_toggle "$NIGHTLY_ENV" "$NIGHTLY_ENV_STATUS" \
    PRECHECK_AUTO_ACCEPT "${PRECHECK_AUTO_ACCEPT:-}")"
PRECHECK_TRIAGE="$(nightly_env_toggle "$NIGHTLY_ENV" "$NIGHTLY_ENV_STATUS" \
    PRECHECK_TRIAGE "${PRECHECK_TRIAGE:-}")"
PRECHECK_ARGS=()
[ "$PRECHECK_AUTO_ACCEPT" = "1" ] && PRECHECK_ARGS+=(--auto-accept)
[ "$PRECHECK_TRIAGE" = "1" ] && PRECHECK_ARGS+=(--triage)
# This pass is the only consumer of tonight's vet verdicts; without
# --auto-accept they are filed and never banked. Say so, or the night reads
# exactly like a banking one.
[ "$PRECHECK_AUTO_ACCEPT" = "1" ] || \
    log "precheck without --auto-accept: tonight's vet verdicts will not be banked"
# The blindness alarm nightly.sh has: with --triage on, a precheck that ran
# without vectors reports "folded 0" beside real one-off rejects, and that
# zero is blindness, not an absence of restatements.
# Output streams into the log as it runs (tee), so a hang still leaves a
# record; pipefail makes the substitution's status precheck's own, so the
# exit code is kept and FAILED lands after the output that explains it.
run_precheck() {
    local out rc=0
    out="$("$PKG" precheck "${PRECHECK_ARGS[@]}" 2>&1 | tee -a "$LOG")" || rc=$?
    [ "$rc" -eq 0 ] || log "precheck FAILED (exit $rc)"
    # For the retry below: this run's own output, not a window of the log.
    PRECHECK_HELD_BLIND=0
    # Only for a cause a pause can cure: an outage, never an unset
    # threshold or another model's vectors (`SEMANTIC TIERS OFF —`).
    printf '%s' "$out" | grep -q "^HELD BLIND —" \
        && printf '%s' "$out" | grep -qE "SEMANTIC TIERS SKIPPED|embedding server unreachable" \
        && PRECHECK_HELD_BLIND=1
    if printf '%s' "$out" | grep -qE "SEMANTIC TIERS SKIPPED|embedding server unreachable"; then
        log "ALERT: precheck ran blind — no embeddings; its semantic lanes (fold, dedup) did nothing"
    fi
    # Off before the run began, with the server up: the embedding model has
    # no calibrated threshold for a lane, or the stored vectors are another
    # model's. A setting to measure and write (or `embed --rebuild`), not a
    # server to restart — so its own alert. Pinned to main.rs's
    # `SEMANTIC TIERS OFF — <reason>` lines (the em dash keeps the mid-run
    # failure line, matched above, out of it).
    if printf '%s' "$out" | grep -q "SEMANTIC TIERS OFF —"; then
        log "ALERT: precheck semantic lanes OFF before the run — $(printf '%s' "$out" | grep -c "SEMANTIC TIERS OFF —") reason(s) above: uncalibrated embedding thresholds ([llm] embed_*_threshold) or a stale index (embed --rebuild); auto-accept may not have banked tonight's vet verdicts"
    fi
    # Candidates the embedding server would take only shortened skip every
    # semantic lane and are held for review, every night until it takes
    # them whole. Pinned to main.rs's `CUT STATEMENTS — <n>` line.
    if printf '%s' "$out" | grep -q "^CUT STATEMENTS —"; then
        log "ALERT: precheck held candidate statements too long for the embedding server whole: $(printf '%s' "$out" | grep "^CUT STATEMENTS —" | head -1)"
    fi
    # The queue reached the scan cap, so the lowest-confidence tail was not
    # triaged. Pinned to precheck.rs's `queue at or past the <n>-item scan
    # cap` (stderr, folded into `out` above).
    if printf '%s' "$out" | grep -q "^precheck: queue at or past the [0-9]*-item scan cap"; then
        log "ALERT: precheck queue at or past its scan cap — the lowest-confidence tail was not triaged"
    fi
    # Live facts with no vector at the start of the pass: the embed step just
    # above should have left none, so a count here means it did not finish,
    # and a candidate near one of those facts was neither flagged nor held.
    # Pinned to main.rs's `precheck: <n> live fact(s) have no vector yet`.
    if printf '%s' "$out" | grep -q "^precheck: [0-9]* live fact(s) have no vector yet"; then
        log "ALERT: $(printf '%s' "$out" | grep "^precheck: [0-9]* live fact(s) have no vector yet" | head -1)"
    fi
}
# Vectors for what the night pass minted or accepted. nightly.sh embeds
# BEFORE its own precheck, so every fact that pass writes has no vector
# until the next night; without this step the morning precheck compared
# candidates against a graph missing all of them, and a near-twin of last
# night's fact was neither deduped nor flagged (review of #34).
#
# The embed and the precheck are one step. A failed embed skips the
# precheck: a partial gap does not make precheck blind (it holds only on an
# empty index), so after a failed embed it would accept and mint against a
# graph missing up to the whole of last night's output. A skipped pass
# writes nothing and the queue waits for the next run; vet's verdicts stay
# filed. The retry below re-runs the embed with the precheck, because the
# usual cause of either failure is an embedding server that could not start
# under a full GPU and is up again within seconds (2026-12-14).
embed_then_precheck() {
    local from rc=0 cut
    EMBED_FAILED=0
    EMBED_WAITS=0
    PRECHECK_HELD_BLIND=0
    PRECHECK_RAN=0
    log "embed (last night's facts, before the morning precheck)"
    from=$(( $(wc -l <"$LOG") + 1 ))
    "$PKG" embed >>"$LOG" 2>&1 || rc=$?
    # A passage the server refused whole is stored as a shortened vector;
    # embed re-reports every standing cut on each run. Pinned to main.rs's
    # `EMBED CUT — <n> `, as in nightly.sh.
    cut="$(tail -n +"$from" "$LOG" | sed -n 's/^EMBED CUT — \([0-9]*\) .*/\1/p' | tail -n 1)"
    [ -n "$cut" ] && \
        log "ALERT: $cut stored vector(s) are of shortened passages (the \`EMBED CUT —\` line above names the rows and the repair)"
    if [ "$rc" -ne 0 ]; then
        EMBED_FAILED=1
        embed_failure_waits "$(tail -n +"$from" "$LOG")" && EMBED_WAITS=1
        if [ "$EMBED_WAITS" = "1" ]; then
            log "embed FAILED (exit $rc) — precheck skipped: it would decide against a graph missing last night's facts"
        else
            log "ALERT: embed FAILED (exit $rc) on a setting, not an outage (see above: the embedding URL, or another model's vectors) — no precheck this morning; waiting will not fix it"
        fi
        return
    fi
    log "precheck (banking tonight's verdicts)"
    PRECHECK_RAN=1
    run_precheck
}
embed_then_precheck
# A blind run, and a skipped one, write no accepted or minted fact, so
# trying again is safe (a blind run's exact-text lanes and one-off rejects
# do run, and it may mint a recurring subject's node, which the second pass
# then resolves). Once, after a pause, and only for a cause a pause can cure.
if [ "${PRECHECK_HELD_BLIND:-0}" = "1" ] || [ "${EMBED_WAITS:-0}" = "1" ]; then
    FIRST_PRECHECK_RAN=$PRECHECK_RAN
    log "embed or precheck could not see the graph — one retry in ${PRECHECK_RETRY_WAIT:-150}s"
    sleep "${PRECHECK_RETRY_WAIT:-150}"
    embed_then_precheck
    if [ "${EMBED_FAILED:-0}" = "1" ]; then
        if [ "$FIRST_PRECHECK_RAN" = "1" ]; then
            log "ALERT: the retry's embed failed — this morning's only precheck was the first, held blind: nothing accepted or minted, but its exact-text lanes and one-off rejects ran"
        else
            log "ALERT: embed failed twice — no precheck this morning; the queue and vet's verdicts wait for the next run"
        fi
    fi
fi

# ── 3. gossip, rotating ──────────────────────────────────────────────────────
# One line per probe attempt. `entity` matches the gossip output's own key so
# the cooldown reader treats both files identically.
# Exits non-zero if the row does not land. The caller skips the probe on a
# failure, because a probe whose attempt cannot be recorded is a slot spent
# on something that will be top-ranked again tomorrow.
record_attempt() {
    python3 - "$PROBE_LEDGER" "$1" "${2:-}" <<'LEDGER' 2>>"$LOG"
import json, os, sys, datetime
path, entity = sys.argv[1], sys.argv[2]
node_id = sys.argv[3] if len(sys.argv) > 3 else ""
# **`node_id` beside the name, and it is the durable half.** `display` is
# derived — `best_label` prefers a human alias over an email-shaped name, so
# promoting an alias or renaming a node changes it, and a cooldown keyed on
# the label alone silently forgets that node was probed yesterday. Names are
# still written and still matched, because every row from before this change
# has only a name.
row = {"entity": entity,
       "node_id": node_id,
       "at": datetime.datetime.now(datetime.timezone.utc).isoformat()}
# Flush and fsync: an append buffered in the page cache is not a record if
# the box goes down between the write and the probe.
with open(path, "a") as fh:
    fh.write(json.dumps(row) + "\n")
    fh.flush()
    os.fsync(fh.fileno())
LEDGER
}

# **Failing open is right for ABSENT history and wrong for an unreadable
# one.** No ledger yet means nothing to exclude, which is correct on a fresh
# install. An unreadable log dir means the cooldown silently excludes nobody
# and every entity looks fresh — the repeat this branch exists to stop, in
# the one state where nothing would notice. Status is read below.
RECENT="$(python3 - "$LOG_DIR" "$COOLDOWN" <<'PY' 2>>"$LOG"
import glob, json, os, sys, time, datetime
log_dir, days = sys.argv[1], int(sys.argv[2])
cutoff = time.time() - days * 86400
# **glob() cannot tell you it failed.** On a missing or unreadable directory
# it returns [] exactly as it does for an empty one, so "no history" and
# "cannot read the history" arrive identically — and the second silently
# excludes nobody, making every entity look fresh. Ask the directory
# directly, and exit non-zero so the caller can refuse rather than probe
# everything.
# W_OK as well as R_OK: the ledger is appended to in this same directory,
# and a readable-but-not-writable dir passes the read check and then loses
# every attempt silently — the half of the cooldown that has no reader to
# notice it.
if not os.path.isdir(log_dir) or not os.access(log_dir, os.R_OK | os.X_OK | os.W_OK):
    print(f"cooldown: {log_dir} is not a readable AND writable directory", file=sys.stderr)
    sys.exit(1)
# entity -> most recent probe, as an epoch. A MAP, not a set: when every
# ranked target is on cooldown the night must still probe something, and
# "least recently probed" is the only sensible order to fall back to.
seen = {}
# `probed-*` is the attempt ledger (every probe, refusals included);
# `gossip-*` is the output, kept so history written before the ledger
# existed still counts toward the cooldown.
paths = glob.glob(os.path.join(log_dir, "probed-*.jsonl"))
paths += glob.glob(os.path.join(log_dir, "gossip-*.jsonl"))
for path in paths:
    mtime = os.path.getmtime(path)
    for line in open(path):
        line = line.strip()
        if not line:
            continue
        try:
            row = json.loads(line)
        except Exception:
            continue          # a truncated line must not cost the rotation
        ent = row.get("entity")
        if not ent:
            continue
        # Key on the id where a row has one, else the name. Both are emitted
        # so a rename does not orphan the history, and rows written before
        # ids were recorded still match by name.
        key = row.get("node_id") or ent
        # The row's own stamp where it has one, else the file's mtime. The
        # ledger writes `at` per row; the older gossip output does not.
        when = mtime
        at = row.get("at")
        if at:
            try:
                when = datetime.datetime.fromisoformat(at).timestamp()
            except Exception:
                pass
        seen[key] = max(seen.get(key, 0.0), when)
        if key != ent:
            seen[ent] = max(seen.get(ent, 0.0), when)
for ent, when in sorted(seen.items()):
    print("%s\t%d\t%d" % (ent, when, 1 if when >= cutoff else 0))
PY
)"
RECENT_STATUS=$?
if [ "$RECENT_STATUS" -ne 0 ]; then
    log "cooldown reader FAILED (exit $RECENT_STATUS) — refusing to gossip rather than \
probing everything as if nothing were recent; see the stderr above in this log."
    log "=== mecha nightly done (cooldown unreadable) ==="
    exit 1
fi
[ -n "$RECENT" ] && log "cooldown (${COOLDOWN}d) excludes: $(echo "$RECENT" | awk -F'\t' '$3==1{printf "%s ", $1}')"

# Ask for more than needed, then filter — the excluded ones are usually the
# top-ranked, being the ones a previous probe inflated.
# `python3 -c`, NOT `python3 - <<'PY'`: the JSON arrives on stdin, and a
# heredoc would claim stdin for the program text instead — the filter then
# reads nothing, silently returns no targets, and the night looks like "all
# entities are on cooldown". Cost one debugging round on 2026-08-16.
# `--min-sources 2` is gossip's own precondition: two independent sources or
# it refuses. Without it the Selector keeps offering nodes gossip cannot read,
# and since a refusal fills no slots they score just as highly the next night.
TARGETS="$("$PKG" probe-targets --limit 25 --min-sources 2 --json 2>>"$LOG" | python3 -c '
import json, sys
# entity -> (last_probed_epoch, on_cooldown)
hist = {}
for line in sys.argv[1].splitlines():
    parts = line.split("\t")
    if len(parts) == 3:
        hist[parts[0]] = (int(parts[1]), parts[2] == "1")
want = int(sys.argv[2])
try:
    rows = json.load(sys.stdin)
except Exception:
    rows = []
# name and id together: the id is what the ledger keys on, the name is
# what `gossip --entity` takes.
pairs = [((r.get("display") or r.get("name")), r.get("node_id") or "") for r in rows]
pairs = [(n, i) for n, i in pairs if n]
# **Two nodes can share one display label**, and ARCHITECTURE says that
# state is real ("two Victors"). That collapsed twice over: the label
# appeared in `names` once per node, and `dict(pairs)` kept only the last
# id — so one label could take two of the three nightly slots while the
# other node never aged, and both attempts would be recorded under
# whichever id the dict happened to keep.
#
# Deduplicated on the LABEL, keeping the highest-ranked node, because the
# label is the address: `gossip --entity` takes a name, so a second node
# sharing one is not reachable from here whatever we do. One label, one
# slot. The node that loses is not probed tonight and keeps its rank for
# tomorrow, which is the honest outcome — the alternative is spending a
# slot on a probe that would resolve to the other node anyway.
#
# Disambiguating them is upstream work (gossip already refuses an ambiguous
# entity and prints the candidates); this only stops one label consuming
# the night.
seen_label = set()
uniq = []
for n, i in pairs:
    if n in seen_label:
        continue
    seen_label.add(n)
    uniq.append((n, i))
names = [n for n, _ in uniq]
ids = dict(uniq)

# **Look the id up first.** The ledger records `node_id` precisely because
# `display` is derived — `best_label` prefers a multi-word human alias, so
# promoting one is a rename in practice. An earlier draft recorded the id,
# emitted it and parsed it, then still matched on the label only: a node
# probed last night under its old label landed in `fresh`, and `fresh` is
# taken first, so it was re-probed one night into a seven-day cooldown.
# An attempt recorded under a key nobody looks up is an attempt that never
# happened — which is the bug this whole branch exists to fix, reintroduced
# one layer up.
def seen_at(name):
    """(last_probed_epoch, on_cooldown), by id where we have one."""
    nid = ids.get(name) or ""
    if nid and nid in hist:
        return hist[nid]
    return hist.get(name, (0, False))

fresh = [n for n in names if not seen_at(n)[1]]
if len(fresh) >= want:
    print("\n".join(f"{n}\t{ids.get(n,'')}" for n in fresh[:want]))
else:
    # **The pool can be smaller than the cooldown holds.** GOSSIP_ENTITIES=3
    # a night over GOSSIP_COOLDOWN_DAYS=7 ages 21 distinct entities, and the
    # ranked pool under `--min-sources 2` is 20 — so at steady state every
    # target is on cooldown and the night probes NOTHING. That is a
    # composition of the two halves of this branch: excluding un-gossipable
    # entities from the pool is right, and ageing every attempt is right,
    # but together they drain the pool monotonically. Skipping the night
    # would trade a wasted slot for no slot at all.
    #
    # So the cooldown is a PREFERENCE, not a gate: take the fresh ones
    # first, then fill from the least-recently-probed. Rotation is what the
    # cooldown was ever for, and oldest-first is rotation even when nothing
    # is strictly fresh.
    stale = [n for n in names if n not in fresh]
    stale.sort(key=lambda n: seen_at(n)[0])
    print("\n".join(f"{n}\t{ids.get(n,'')}" for n in (fresh + stale)[:want]))
' "$RECENT" "$ENTITIES" 2>>"$LOG")"
# **A Selector that could not RUN is not an empty queue.** `set -o pipefail`
# is on, so this is the pipeline's status: a locked database, an unreadable
# keyfile or a mid-flight migration all make `probe-targets` exit non-zero,
# the filter reads nothing, and `TARGETS` comes back empty — identical to a
# night where every target was genuinely on cooldown. Reported as the
# cooldown, gossip stops silently and the log names the one cause an
# operator will not look behind, because it is the cause that really does
# produce that line.
#
# Unknown is never clean, and this file has already paid a debugging round
# for the same conflation one comment up (the heredoc that ate stdin). That
# instance is fixed; the class was not.
TARGETS_STATUS=$?

if [ "$TARGETS_STATUS" -ne 0 ]; then
    log "probe-targets FAILED (exit $TARGETS_STATUS) — NOT a cooldown; skipping gossip. \
Check the graph store is readable and not mid-migration; see the stderr above in this log."
elif [ -z "$TARGETS" ]; then
    # Not "all on cooldown" any more: since the cooldown became a
    # preference, a full cooldown falls through to least-recently-probed and
    # still returns targets. An empty TARGETS now means the RANKER returned
    # nothing — typically `--min-sources 2` emptying the pool, or no node
    # having any gap left. Naming the old cause would be the same conflation
    # this file polices two comments above.
    log "no probe targets ranked — the Selector returned none (with --min-sources 2, \
that usually means no node has two witnessing sources AND an open slot). Not a cooldown."
else
    while IFS= read -r line; do
        [ -n "$line" ] || continue
        entity="${line%%$'\t'*}"
        node_id="${line#*$'\t'}"
        [ "$node_id" = "$line" ] && node_id=""
        log "probing: $entity"
        # Written BEFORE the probe, not after: a run killed by the 30m
        # timeout, or by the box going down mid-probe, has still consumed the
        # slot and must still age. Recording on success only is the bug this
        # ledger exists to fix, one level down.
        # **The write side must fail as loudly as the read side.** The
        # cooldown reader refuses the night when it cannot read; this is the
        # write it depends on, and its status was never checked. A full disk
        # or a non-writable $LOG_DIR gives no row, a consumed slot, and the
        # same entity top-ranked again tomorrow — indefinitely. That is the
        # exact repeat this branch exists to end, restored by the fix for it.
        if ! record_attempt "$entity" "$node_id"; then
            log "ledger write FAILED for $entity — skipping the probe rather than \
consuming a slot that will not age. Check $LOG_DIR is writable."
            continue
        fi
        # `< /dev/null`: the loop is fed by a here-string, so without it
        # gossip inherits the REMAINING entity lines as its own stdin and can
        # eat them — the loop then probes one target and reports the rest as
        # never selected. Same class as the `python3 -c` note above, which
        # cost a debugging round when a heredoc claimed stdin.
        if timeout 30m "$MECHA" gossip --entity "$entity" --yes \
            --workspace "$WORKSPACE" --out "$GOSSIP_OUT" >>"$LOG" 2>&1 </dev/null; then
            log "probed: $entity"
        else
            log "gossip FAILED (exit $?): $entity — continuing"
        fi
    done <<<"$TARGETS"
fi

# ── summary, because a transcript nobody reads surfaces nothing twice ────────
[ -f "$GOSSIP_OUT" ] && python3 - "$GOSSIP_OUT" >>"$LOG" 2>&1 <<'PY'
import json, sys
from collections import Counter
# Per-line, guarded — the cooldown reader over these same files already
# skips a torn line rather than dying on it, and a summary that raises takes
# the whole night's log with it. A nightly appends while this may run.
rows = []
for l in open(sys.argv[1]):
    l = l.strip()
    if not l:
        continue
    try:
        rows.append(json.loads(l))
    except Exception:
        continue
# `.get`, not `[...]`: the parse is guarded per line above, but one audit
# entry missing a key would still take the whole summary — and the summary
# is the surface that made the original nightly repeat visible at all.
c = Counter(
    a.get("verdict", "(no verdict)")
    for r in rows
    for a in r.get("audit", []) or []
    if isinstance(a, dict)
)
print(f"  gossip audit across {len(rows)} run(s): {dict(c)}")
for r in rows:
    for a in r.get("audit", []) or []:
        if isinstance(a, dict) and a.get("verdict") in ("contradicted", "unsupported"):
            claim = a.get("claim") or a.get("statement", "")
            print(f"  ⚑ {r.get('entity', '(unknown)')}: {str(claim)[:110]}")
PY

log "=== mecha nightly done ==="
