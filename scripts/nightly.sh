#!/usr/bin/env bash
# Nightly pipeline (spec §5.4): cheap ingestion always; expensive enrichment
# (embed + Tier-7 extract) gated on the GPU being free so the graph never
# fights research work for the UMA box.
#
# Install:  crontab -e  →  30 3 * * *  $HOME/Github/personalized_knowledge_graph/scripts/nightly.sh
# Optional config in ~/.mecha-graph/nightly.env:
#   MECHA_GRAPH_ICS_URL=https://calendar.google.com/.../basic.ics   # secret iCal address
#   MECHA_GRAPH_SELF_EMAIL=you@example.edu
#   EXTRACT_LIMIT=100        # Tier-7 episodes per night
#   EXTRACT_MODEL=gemma4:e4b
#   EXTRACT_EXCLUDE="calendar.event"  # sources kept OUT of LLM extraction
#                            # (space-separated; empty string = extract all)
#   SUMMARIZE_LIMIT=30       # scope summaries refreshed per night (§4.5)
#   PRECHECK_AUTO_ACCEPT=0   # 0 disables ladder auto-accept
#   PRECHECK_TRIAGE=0        # 0 disables the calibrated triage lanes (fold
#                            # restatements, reject one-off subjects)
#   PRECHECK_RETRY_WAIT=150  # seconds before the one retry of a precheck
#                            # that held blind on an embedding outage. Read
#                            # from the ENVIRONMENT by nightly-mecha.sh,
#                            # which does not source this file
#   GPU_BUSY_THRESHOLD=30    # skip embed/extract above this % utilization
#   UTILITY_FLOOR=0.05       # retrieval-rate floor: demote + gate classes
#                            # under it (unset = report-only; set only after
#                            # fact_usage has weeks of data at the new rate)

set -uo pipefail
umask 077   # everything this script creates (logs, MEMORY.md) is private

# Cron's PATH lacks ~/.local/bin, where the bee CLI and node live — without
# this the bee source dies with "bee CLI not runnable" every night.
export PATH="$HOME/.local/bin:$PATH"

# The bee CLI keeps its API token in the Secret Service keyring, which it
# reaches over the D-Bus SESSION bus. cron inherits no session, so the
# lookup tries to autolaunch one and dies with "Cannot autolaunch D-Bus
# without X11 $DISPLAY" — which is what silently broke bee ingestion (the
# `bee stale` alert on 2026-08-13). The user's bus socket persists because
# lingering is enabled (`loginctl enable-linger`); point at it when it
# exists, and say so in the log when it doesn't, rather than failing
# nightly with a message about X11.
BUS_SOCK="/run/user/$(id -u)/bus"
if [ -S "$BUS_SOCK" ]; then
    export DBUS_SESSION_BUS_ADDRESS="unix:path=$BUS_SOCK"
else
    BEE_BUS_MISSING=1
fi

# $HOME/pkg was this store's location before the pkg -> mecha-graph rename.
# It survived here after the live copy moved, and on 2026-08-17 a run from this
# repo created a fresh, EMPTY graph.db there — schema initialised, zero rows —
# which then sat beside the real 186 MB store looking like a second database
# somebody might need to migrate. Nothing was lost; the risk was the opposite,
# that the empty one gets mistaken for real.
MECHA_GRAPH_DIR="${MECHA_GRAPH_DIR:-$HOME/.mecha-graph}"
REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PKG="$REPO_DIR/target/release/mecha-graph"
LOG_DIR="$MECHA_GRAPH_DIR/logs"
LOG="$LOG_DIR/nightly-$(date +%Y%m%d).log"

mkdir -p "$LOG_DIR"
# Keep 30 days of logs.
find "$LOG_DIR" -name 'nightly-*.log' -mtime +30 -delete 2>/dev/null

# A nightly.env that exists but will not source is not an absent one. It is
# skipped whole (a partial source applies half an intent; an aborting one
# would kill this run), and the precheck toggles fail CLOSED — the triage
# lane makes permanent rejects, and its off-switch may be what sits unread.
# nightly-mecha.sh applies the same rule through the same helper.
. "$REPO_DIR/scripts/nightly-env.sh"
NIGHTLY_ENV="$MECHA_GRAPH_DIR/nightly.env"
NIGHTLY_ENV_STATUS="$(nightly_env_status "$NIGHTLY_ENV")"
# The precheck toggles come from the shared helper, not from the live
# source below: sourced here, a line conditional on this shell's own
# environment could turn triage off at 03:30 and leave it on at 08:00. They
# are resolved BEFORE that source, which could otherwise reach the helper's
# clean environment (a `HOME=` line) in this half only — nightly-mecha.sh
# never sources the file — and assigned AFTER it, so the live source cannot
# overwrite them either.
PRECHECK_AUTO_ACCEPT_RESOLVED="$(nightly_env_toggle "$NIGHTLY_ENV" "$NIGHTLY_ENV_STATUS" \
    PRECHECK_AUTO_ACCEPT "${PRECHECK_AUTO_ACCEPT:-}")"
PRECHECK_TRIAGE_RESOLVED="$(nightly_env_toggle "$NIGHTLY_ENV" "$NIGHTLY_ENV_STATUS" \
    PRECHECK_TRIAGE "${PRECHECK_TRIAGE:-}")"
[ "$NIGHTLY_ENV_STATUS" = "ok" ] && . "$NIGHTLY_ENV"
PRECHECK_AUTO_ACCEPT="$PRECHECK_AUTO_ACCEPT_RESOLVED"
PRECHECK_TRIAGE="$PRECHECK_TRIAGE_RESOLVED"
EXTRACT_LIMIT="${EXTRACT_LIMIT:-100}"
EXTRACT_MODEL="${EXTRACT_MODEL:-gemma4:e4b}"
# Holding mecha's router one episode at a time is `[llm] holds_dir` in
# ~/.mecha-graph/config.toml, not an environment variable set here: an
# opt-in carried in the environment is lost by any run this script does not
# start, and a hand-run `extract` went unheld (found on review;
# docs/INTEGRATIONS.md).
# Calendar is 65% of the corpus and its bodies are titles + attendee lists
# the deterministic tiers already extracted; LLM-extracting them was the
# single largest manufacturer of review-queue trivia. Opt back in with
# EXTRACT_EXCLUDE="" in nightly.env — which is why this is `-`, not `:-`:
# the colon form treats empty as unset and would silently re-apply the
# default, making the documented opt-out a no-op.
EXTRACT_EXCLUDE="${EXTRACT_EXCLUDE-calendar.event}"
SUMMARIZE_LIMIT="${SUMMARIZE_LIMIT:-30}"
GPU_BUSY_THRESHOLD="${GPU_BUSY_THRESHOLD:-30}"

log() { echo "[$(date '+%F %T')] $*" >>"$LOG"; }
# Every failed step is also collected for the header's ALERTS line: a step
# that refuses (fail-closed) does nothing, and "nothing" must not read as a
# clean night in the one line people scan (found on review, 2026-09-27).
FAILED_STEPS=()
run() {
    log "\$ $*"
    "$@" >>"$LOG" 2>&1 || {
        local rc=$?
        log "FAILED (exit $rc): $*"
        FAILED_STEPS+=("$(basename "$1")${2:+ $2}")
    }
}
case "$NIGHTLY_ENV_STATUS" in
    ok | absent) ;;
    *) log "ALERT: $NIGHTLY_ENV is $NIGHTLY_ENV_STATUS — skipped; precheck toggles forced OFF" ;;
esac

log "=== nightly start ==="
# Keys this script once read. An old nightly.env may still set one: it is
# accepted and ignored, and the log says so once a night.
[ -n "${BEE_PULL_LIMIT+x}" ] && \
    log "BEE_PULL_LIMIT is set and ignored: the Bee suggested-facts lane was removed (nothing is pulled, no verdict is sent to the device)"
[ -n "${LINK_PROPOSE+x}" ] && \
    log "LINK_PROPOSE is set and ignored: the candidate-staging linker tiers (kNN, structural, rules) were removed (link runs alias, temporal and NPMI only)"
if [ -n "${BEE_BUS_MISSING:-}" ]; then
    log "WARNING: no D-Bus session socket at $BUS_SOCK — the bee source will \
fail to read its keyring token. Fix: loginctl enable-linger $USER (and log in \
once so the keyring is unlocked)."
fi

# ── Cheap ingestion (always) ─────────────────────────────────────────────────
# All configured integrations (~/.mecha-graph/config.toml): bee (streamed), sessions,
# calendar, slack, imessage, mbox — whatever is enabled.
# Manage with `mecha-graph source list|add|test`.
SYNC_LOG_FROM=$(( $(wc -l <"$LOG") + 1 ))
run "$PKG" source sync
# A source may fail while sync itself exits successfully. Read only this
# invocation and keep diagnostic text out of the alert header.
SYNC_ALERTS=()
BEE_REPORTED=0
BEE_MISSING=0
BEE_ABSENT=0
while IFS= read -r line; do
    case "$line" in
        *": FAILED — "*) SYNC_ALERTS+=("source ${line%%: FAILED — *} failed") ;;
        "Bee transcripts: "*)
            BEE_REPORTED=1
            if [[ $line =~ ([0-9]+)\ missing ]]; then
                BEE_MISSING=$((BEE_MISSING + BASH_REMATCH[1]))
            fi
            if [[ $line =~ ([0-9]+)\ given\ up ]]; then
                BEE_ABSENT=$((BEE_ABSENT + BASH_REMATCH[1]))
            fi ;;
    esac
    case "$line" in
        "Bee tool failed:"*|*": FAILED — Bee tool failed:"*) SYNC_ALERTS+=("Bee tool failed") ;;
    esac
    # A notes folder the reader could partly not read is not a clean night.
    if [[ $line =~ ^([^:]+):\ .*\ ([0-9]+)\ unreadable, ]] && [ "${BASH_REMATCH[2]}" -gt 0 ]; then
        SYNC_ALERTS+=("${BASH_REMATCH[2]} unreadable in source ${BASH_REMATCH[1]}")
    fi
done < <(tail -n +"$SYNC_LOG_FROM" "$LOG")
if [ "$BEE_REPORTED" = 0 ]; then
    # Configuration only, without auth checks. An unreadable list cannot
    # establish that a silent sync was expected.
    if ! BEE_ENABLED="$("$PKG" source list --json 2>>"$LOG" | python3 -c '
import json, sys
print(any(s["enabled"] and s["kind"] == "bee" and s.get("mode") == "stream"
          for s in json.load(sys.stdin)))
' 2>>"$LOG")" || [ "$BEE_ENABLED" = True ]; then
        SYNC_ALERTS+=("Bee transcript backlog unknown: sync did not report")
    fi
fi

# Promote structured Reflect notes after the source sync.
run "$PKG" reflect-process

# ── Linkers (cheap, CPU-only) ────────────────────────────────────────────────
# Deterministic tiers (alias, temporal, NPMI): the mention substrate decay
# and the rollups read.
run "$PKG" link

# Phantom repair, BEFORE decay and AFTER link, and the order is the whole
# point. `link` learns aliases — that an address belongs to a person — and
# consolidating mentions onto the person is what strands the co-occurrence
# belief between a person and their own email. Those beliefs were never true;
# they are artifacts of pre-alias over-linking, so they take a system-time
# retraction rather than decay's valid-time close.
#
# It was written as a one-shot repair, but the condition recurs every time
# alias-learning improves, and nothing ran it: the alarm count went 0 → 48 →
# 193 across three nights while decay dutifully refused to touch any of them.
# Running it here keeps decay's alarm list meaning "something is genuinely
# wrong" instead of becoming a standing pile nobody reads. The 2026-08-15
# repair cleared 140 and took the alarms to 46.
#
# It never touches a user-verified belief, and it leaves partial collapses
# alone — those are ambiguous between drift and data loss, which is exactly
# what decay's alarm is for.
run "$PKG" invalidate-phantoms

# Survey, never apply: tasks filed under a node that is never a parent —
# rows from before the write guard, which the board renders as `project_id`
# for mecha's goal record to cite until somebody looks. The finding lands in
# this log the way the phantom repair's does; detaching is an operator's
# `repair-parents --apply`, after reading which filings are plausible.
# `--text`, because this command answers JSON off a terminal and the log
# is not one — the other passes print prose unconditionally (found on
# review).
run "$PKG" repair-parents --text

# Decay sweep (§11.5): re-derive co-occurrence beliefs against the mentions
# the linkers just rebuilt, close the collapsed ones (valid time only) and
# refresh drifted numbers. Capped per run, so a backlog drains gradually and
# visibly via `mecha-graph stats`. MUST follow link: it reads the fresh mention table.
run "$PKG" decay

# Preview unsupported facts only. Log the counts without closing anything.
run "$PKG" expire --text

# D3 corrections backfill: kg_upsert processes meta.corrections inline;
# this drains anything that arrived another way or failed mid-flight.
run "$PKG" corrections

# ── Expensive enrichment, gated on GPU idleness (§5.4) ───────────────────────
#
# The gate waits before it gives up. It used to be one instantaneous sample:
# if the GPU happened to be busy at the moment cron fired, embed, extract,
# precheck and summarize were all skipped until the next night. That was
# tolerable at 03:30, when the box is reliably asleep. The cron moved to 01:30
# on 2026-08-15 (qwen3.6 extraction runs 45s/episode, so 400 episodes need ~5h
# to finish before the morning briefing), and 01:30 is a time somebody is
# plausibly still working — turning a one-shot check into a coin flip on
# whether the graph learns anything that night.
#
# So: poll every 5 minutes for up to GPU_WAIT_MINUTES (default 30) and start
# when it frees. The wait is bounded rather than open-ended because the point
# of the whole schedule is to be done before the briefing — 30 minutes is what
# the 01:30 slot can spare and still land by ~07:00 in the worst case. Waiting
# is logged, so a night that started late says so rather than looking slow.
GPU_WAIT_MINUTES="${GPU_WAIT_MINUTES:-30}"
gpu_util() {
    local u
    u="$(nvidia-smi --query-gpu=utilization.gpu --format=csv,noheader,nounits 2>/dev/null | head -1 | tr -dc '0-9')"
    # No nvidia-smi, or unreadable: treat as idle, exactly as the old
    # `${GPU_UTIL:-0}` did. Failing open here is deliberate — a box without a
    # usable GPU query should still do its nightly work.
    echo "${u:-0}"
}

GPU_UTIL="$(gpu_util)"
waited=0
while [ "$GPU_UTIL" -gt "$GPU_BUSY_THRESHOLD" ] && [ "$waited" -lt "$GPU_WAIT_MINUTES" ]; do
    log "GPU busy (${GPU_UTIL}% > ${GPU_BUSY_THRESHOLD}%): waiting 5m (${waited}/${GPU_WAIT_MINUTES}m elapsed)"
    sleep 300
    waited=$((waited + 5))
    GPU_UTIL="$(gpu_util)"
done
[ "$waited" -gt 0 ] && [ "$GPU_UTIL" -le "$GPU_BUSY_THRESHOLD" ] && \
    log "GPU free after ${waited}m wait (${GPU_UTIL}%) — proceeding"

if [ "$GPU_UTIL" -le "$GPU_BUSY_THRESHOLD" ]; then
    # Where embed's output starts, for the cut alarm below.
    EMBED_FROM=$(( $(wc -l <"$LOG") + 1 ))
    EMBED_FAILS_BEFORE=${#FAILED_STEPS[@]}
    run "$PKG" embed
    EMBED_FAILED=0
    [ "${#FAILED_STEPS[@]}" -gt "$EMBED_FAILS_BEFORE" ] && EMBED_FAILED=1
    # A passage the server refused whole is cut and its vector stored as the
    # passage's; the row is no longer pending. embed re-reports every cut
    # still standing (recorded in event_log) on every run, so this ALERT
    # repeats until they are repaired. Pinned to main.rs's `EMBED CUT — <n> `.
    EMBED_CUT="$(tail -n +"$EMBED_FROM" "$LOG" \
        | sed -n 's/^EMBED CUT — \([0-9]*\) .*/\1/p' | tail -n 1)"
    EXTRACT_ARGS=(--limit "$EXTRACT_LIMIT" --model "$EXTRACT_MODEL")
    for src in $EXTRACT_EXCLUDE; do EXTRACT_ARGS+=(--exclude-source "$src"); done
    EXTRACT_FROM=$(( $(wc -l <"$LOG") + 1 ))
    run "$PKG" extract "${EXTRACT_ARGS[@]}"
    # An episode charged as its own failure exits 0 — the poison-episode rule
    # working — but each is marked attempted for good, and a night that
    # charges many is 2026-09-27's loss by a route the canary cannot see. So
    # tonight's count goes in the one line people scan, read from tonight's
    # report line only (found on review of #22).
    # Either line: a run that charged some and then stopped prints only its
    # `extract: stopping —` line, and must not read like one that never ran.
    EXTRACT_CHARGED="$(tail -n +"$EXTRACT_FROM" "$LOG" \
        | sed -n -e 's/^extracted \([0-9]*\) episodes.*(\([0-9]*\) errors)$/\2 of \1/p' \
                 -e 's/^extract: stopping — \([0-9]*\) episode(s) tried, \([0-9]*\) charged.*/\2 of \1/p' \
        | tail -n 1)"
    # Auto-triage the fresh candidates: duplicates die, contradictions get
    # flagged, and --auto-accept uses the autonomy ladder. --triage
    # adds the lanes calibrated on the owner's verdicts (precheck.rs):
    # restatements fold into their fact, one-off subjects are rejected.
    # A failed embed leaves a partial gap, which does not make precheck
    # blind (it holds only on an empty index), so precheck would accept and
    # mint against facts it cannot see. Retry the embed once for a cause a
    # pause can cure; if it still failed, skip precheck tonight. A skipped
    # precheck writes nothing and the queue waits for the next run.
    if [ "$EMBED_FAILED" = "1" ] \
        && embed_failure_waits "$(tail -n +"$EMBED_FROM" "$LOG")"; then
        log "embed failed — one retry in ${PRECHECK_RETRY_WAIT:-150}s before precheck"
        sleep "${PRECHECK_RETRY_WAIT:-150}"
        EMBED_FAILS_BEFORE=${#FAILED_STEPS[@]}
        run "$PKG" embed
        EMBED_FAILED=0
        [ "${#FAILED_STEPS[@]}" -gt "$EMBED_FAILS_BEFORE" ] && EMBED_FAILED=1
    fi
    PRECHECK_SKIPPED=0
    if [ "$EMBED_FAILED" = "1" ]; then
        PRECHECK_SKIPPED=1
        log "precheck skipped: embed failed, and it would decide against facts it cannot see"
    else
        PRECHECK_ARGS=()
        [ "$PRECHECK_AUTO_ACCEPT" = "1" ] && PRECHECK_ARGS+=(--auto-accept)
        [ "$PRECHECK_TRIAGE" = "1" ] && PRECHECK_ARGS+=(--triage)
        # Where this run's precheck output starts: the blindness alarms read
        # only from here, so a same-day re-run after the operator restarts the
        # embedding server is judged on its own output, not the morning's.
        PRECHECK_LOG_FROM=$(( $(wc -l <"$LOG") + 1 ))
        run "$PKG" precheck "${PRECHECK_ARGS[@]}"
        # A blind run now holds everything it would have accepted or minted
        # (precheck.rs `require_semantic`), so a second try is safe and costs
        # nothing. The usual cause cures itself: the on-demand embedding server
        # failed to start under a full GPU and systemd restarts it in seconds
        # (2026-12-14). Once, after a pause, and only for a cause a pause can
        # cure: an unset threshold or another model's vectors holds blind too
        # (`SEMANTIC TIERS OFF —`), and waiting changes neither.
        # PRECHECK_LOG_FROM stays where it is: the blindness alarms below must
        # still see the first pass, or a retry that worked reads as a clean
        # night and the server crash behind it goes unreported.
        PRECHECK_FIRST="$(tail -n +"$PRECHECK_LOG_FROM" "$LOG")"
        if grep -q "^HELD BLIND —" <<<"$PRECHECK_FIRST" \
            && grep -qE "SEMANTIC TIERS SKIPPED|embedding server unreachable" <<<"$PRECHECK_FIRST"; then
            log "precheck held its queue blind — one retry in ${PRECHECK_RETRY_WAIT:-150}s"
            sleep "${PRECHECK_RETRY_WAIT:-150}"
            run "$PKG" precheck "${PRECHECK_ARGS[@]}"
        fi
    fi
    run "$PKG" summarize --limit "$SUMMARIZE_LIMIT" --model "$EXTRACT_MODEL"
else
    log "GPU still busy (${GPU_UTIL}%) after ${GPU_WAIT_MINUTES}m: skipping embed/extract tonight"
fi

# ── Entity maintenance (cheap, CPU-only, no model) ───────────────────────────
# The entity-layer counterpart of extract+precheck: six detectors file
# proposals for a person to decide. It runs OUTSIDE the GPU gate because it is
# pure SQL — 1.5s over 14k nodes — and a night when the GPU stayed busy is
# exactly a night when the cheap checks should still happen.
#
# It repairs nothing. The repair direction is usually not derivable from the
# data, and a decided proposal is never re-filed, so this is idempotent and
# silent once the queue is drained.
run "$PKG" audit

# ── The utility loop (review-on-use §3, CPU-only) ────────────────────────────
# One loud line per night: which classes the query stream is voting against,
# what the precision gate blocks from extraction, and — once UTILITY_FLOOR is
# set in nightly.env (leave unset until fact_usage has weeks of tenure) —
# applied ladder demotions.
if [ -n "${UTILITY_FLOOR:-}" ]; then
    run "$PKG" utility --floor "$UTILITY_FLOOR" --apply
else
    run "$PKG" utility
fi

# ── Boot context + health ────────────────────────────────────────────────────
run "$PKG" memory-md --out "$MECHA_GRAPH_DIR/MEMORY.md"
"$PKG" stats >>"$LOG" 2>&1

# Surface §11.4 alert signals into the log header for quick scanning.
STALE="$("$PKG" stats 2>/dev/null | python3 -c "
import json,sys
try: h=json.load(sys.stdin)
except: sys.exit(0)
alerts=[]
if h['merge_queue_depth']>10: alerts.append(f\"merge queue {h['merge_queue_depth']}\")
if h['isolated_pct']>25: alerts.append(f\"isolated {h['isolated_pct']:.0f}%\")
if h['live_contradictions']>0: alerts.append(f\"{h['live_contradictions']} contradictions\")
if h.get('unfit_parents',0)>0: alerts.append(f\"{h['unfit_parents']} task(s) under a non-parent\")
for s in h['ingest_state']:
    if s['stale']: alerts.append(f\"{s['source']} stale\")
print('; '.join(alerts))
")"
# A precheck run whose embedding died mid-way prints its blindness marker
# into this very log; surface it as an alert rather than leaving zeros
# that read like a clean queue (grep target kept in step with main.rs).
# Unset when precheck did not run tonight (GPU busy): nothing to judge.
PRECHECK_OUT="$([ -n "${PRECHECK_LOG_FROM:-}" ] && tail -n +"$PRECHECK_LOG_FROM" "$LOG")"
if grep -q "SEMANTIC TIERS SKIPPED" <<<"$PRECHECK_OUT"; then
    STALE="${STALE:+$STALE; }precheck ran blind: embedding failed mid-run"
elif grep -q "embedding server unreachable" <<<"$PRECHECK_OUT"; then
    # Down before precheck started, so semantic_skipped was never set —
    # and with --triage on, "folded 0" is blindness, not a clean queue.
    STALE="${STALE:+$STALE; }precheck ran blind: embedding server unreachable"
fi
# Tiers switched off before the run began: the embedding model has no
# calibrated threshold for them, or the stored vectors are another model's.
# Not a failure to retry — a setting to measure and write — but just as
# blind, so just as loud. Pinned to main.rs's `SEMANTIC TIERS OFF — <reason>`
# summary line; the em dash keeps it apart from precheck.rs's mid-run
# "… — SEMANTIC TIERS OFF for the rest of this run", which the grep above owns.
if grep -q "SEMANTIC TIERS OFF —" <<<"$PRECHECK_OUT"; then
    STALE="${STALE:+$STALE; }precheck semantic tiers OFF ($(grep -c "SEMANTIC TIERS OFF —" <<<"$PRECHECK_OUT") reason(s) in the log: uncalibrated embedding thresholds or a stale index)"
fi
# Candidates too long for the embedding server whole: no semantic lane saw
# them, and they come back each night. Pinned to main.rs's
# `CUT STATEMENTS — <n>` line.
if grep -q "^CUT STATEMENTS —" <<<"$PRECHECK_OUT"; then
    STALE="${STALE:+$STALE; }precheck held statements too long for the embedding server whole ($(grep "^CUT STATEMENTS —" <<<"$PRECHECK_OUT" | head -1 | sed 's/^CUT STATEMENTS — \([0-9]*\).*/\1/') of them: raise its -ub / -c)"
fi
# The queue reached precheck's scan cap: the lowest-confidence tail was
# not triaged, and a shrunken scan reads like a drained queue. Pinned to
# precheck.rs's `queue at or past the <n>-item scan cap` (stderr, which
# `run` sends to this log too).
if grep -q "^precheck: queue at or past the [0-9]*-item scan cap" <<<"$PRECHECK_OUT"; then
    STALE="${STALE:+$STALE; }precheck queue at or past its scan cap (the lowest-confidence tail was not triaged)"
fi
# Some live facts had no vector when precheck started: a candidate near one
# of those was neither flagged nor held (a partial gap does not hold the
# queue; docs/ARCHITECTURE.md). The last pass's count. Pinned to main.rs's
# `precheck: <n> live fact(s) have no vector yet`.
PRECHECK_UNVECTORED="$(sed -n 's/^precheck: \([0-9]*\) live fact(s) have no vector yet.*/\1/p' <<<"$PRECHECK_OUT" | tail -n 1)"
if [ -n "$PRECHECK_UNVECTORED" ]; then
    STALE="${STALE:+$STALE; }precheck did not compare candidates with $PRECHECK_UNVECTORED live fact(s) that have no vector yet (run \`mecha-graph embed\`)"
fi
case "$NIGHTLY_ENV_STATUS" in
    ok | absent) ;;
    *) STALE="${STALE:+$STALE; }nightly.env $NIGHTLY_ENV_STATUS (precheck toggles forced off)" ;;
esac
if [ -n "${EMBED_CUT:-}" ]; then
    STALE="${STALE:+$STALE; }${EMBED_CUT} stored vector(s) are of shortened passages (the \`EMBED CUT —\` line in the log names the rows and the repair)"
fi
for alert in ${SYNC_ALERTS[@]+"${SYNC_ALERTS[@]}"}; do
    STALE="${STALE:+$STALE; }$alert"
done
# Given-up transcripts are a settled count, logged by sync and not alerted:
# an alert that stands every night with nothing to do stops being read.
[ "$BEE_ABSENT" -gt 0 ] && log "Bee transcripts given up (reopen with source sync --retry-absent): $BEE_ABSENT"
if [ "$BEE_MISSING" -gt 0 ]; then
    STALE="${STALE:+$STALE; }$BEE_MISSING Bee transcript(s) missing"
fi
case "${EXTRACT_CHARGED:-}" in
    "" | "0 of "*) ;;
    *) STALE="${STALE:+$STALE; }extract charged $EXTRACT_CHARGED episode(s) as their own failure (\`mecha-graph extract --charged\` lists them with why; \`extract --episode <id>\` re-runs one)" ;;
esac
if [ "${PRECHECK_SKIPPED:-0}" = "1" ]; then
    STALE="${STALE:+$STALE; }precheck skipped: embed failed (the FAILED line in the log says why; the queue waits for the next run)"
fi
if [ -n "${FAILED_STEPS[*]-}" ]; then
    STALE="${STALE:+$STALE; }failed: $(IFS=,; echo "${FAILED_STEPS[*]}" | sed 's/,/, /g')"
fi

if [ -n "$STALE" ]; then
    log "ALERTS: $STALE"
else
    log "health: no alerts"
fi

log "=== nightly done ==="
