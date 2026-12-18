//! Human-readable rendering for CLI output. Machine consumers get JSON:
//! by default the choice is automatic (TTY → human, pipe → JSON), with
//! --text / --json forcing either way. MCP always speaks JSON envelopes.

use mecha_graph_core::router::ContextPack;
use mecha_graph_core::stats::HealthStats;

/// ANSI helpers — only applied when writing to a TTY.
pub struct Style {
    pub enabled: bool,
}

impl Style {
    pub fn bold(&self, s: &str) -> String {
        if self.enabled {
            format!("\x1b[1m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    pub fn dim(&self, s: &str) -> String {
        if self.enabled {
            format!("\x1b[2m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    pub fn accent(&self, s: &str) -> String {
        if self.enabled {
            format!("\x1b[36m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}

pub fn render_pack(pack: &ContextPack, style: &Style) -> String {
    let mut out = String::new();

    let intent = format!("{:?}", pack.intent).to_lowercase();
    out.push_str(&format!(
        "{} {}\n",
        style.bold(&pack.query),
        style.dim(&format!("[{intent}]"))
    ));

    if !pack.entities.is_empty() {
        let names: Vec<String> = pack
            .entities
            .iter()
            .map(|e| format!("{} ({})", e.name, e.node_type))
            .collect();
        out.push_str(&style.dim(&format!("entities: {}\n", names.join(", "))));
    }

    // Point-of-use flags (≤2, answer-changing only): the pack says what is
    // wrong with what it serves; the reader judges.
    for f in &pack.flags {
        out.push_str(&format!(
            "{} {}\n",
            style.bold(&format!("⚑ {}", f.kind)),
            f.detail
        ));
    }

    // Ambiguity is a feature (§8.1): surface it prominently.
    for amb in &pack.ambiguous {
        out.push_str(&format!(
            "\n{}\n",
            style.bold(&format!(
                "\"{}\" is ambiguous — which did you mean?",
                amb.matched
            ))
        ));
        for c in &amb.candidates {
            out.push_str(&format!(
                "  · {} {}\n",
                c.name,
                style.dim(&format!(
                    "({} interactions{})",
                    c.interaction_count,
                    c.last_seen
                        .as_deref()
                        .map(|s| format!(", last seen {}", &s[..10.min(s.len())]))
                        .unwrap_or_default()
                ))
            ));
        }
    }

    if pack.items.is_empty() && pack.ambiguous.is_empty() {
        out.push_str(&style.dim("no results\n"));
        return out;
    }

    for (i, item) in pack.items.iter().enumerate() {
        match item.kind.as_str() {
            // Lookup answers are one-liners — show them plainly.
            "person_interaction" | "aggregate" => {
                out.push_str(&format!("\n{} {}\n", style.accent("→"), item.text));
            }
            "fact" => {
                // An unreviewed (shadow) fact never renders unlabeled —
                // the reader is the review trigger, so the label is load-
                // bearing, not decoration.
                let label = if item.tier.is_some() {
                    "[fact · unreviewed]"
                } else {
                    "[fact]"
                };
                out.push_str(&format!(
                    "\n{}. {} {}\n",
                    i + 1,
                    item.text,
                    style.dim(label)
                ));
                if let Some(ev) = &item.evidence {
                    out.push_str(&format!("   {}\n", ev.label()));
                }
            }
            _ => {
                let when = item
                    .occurred_at
                    .as_deref()
                    .map(|s| s[..16.min(s.len())].to_string())
                    .unwrap_or_default();
                let src = item.source.as_deref().unwrap_or("?");
                let tags = if item.tags.is_empty() {
                    String::new()
                } else {
                    format!(" #{}", item.tags.join(" #"))
                };
                out.push_str(&format!(
                    "\n{}. {} {}\n",
                    i + 1,
                    style.bold(first_line(&item.text)),
                    style.dim(&format!("[{when} · {src}{tags}]"))
                ));
                // Body preview: a few lines, indented, without the title line.
                for line in item
                    .text
                    .lines()
                    .skip(1)
                    .filter(|l| !l.trim().is_empty())
                    .take(3)
                {
                    let line: String = line.chars().take(110).collect();
                    out.push_str(&format!("   {line}\n"));
                }
                out.push_str(&style.dim(&format!("   id: {}\n", item.id)));
            }
        }
    }

    if pack.truncated {
        out.push_str(&style.dim(&format!(
            "\n(truncated to ~{} tokens; raise with --budget)\n",
            pack.budget_tokens
        )));
    }
    out
}

fn render_tiers(out: &mut String, tiers: &mecha_graph_core::evidence::ComputedTiers) {
    use mecha_graph_core::evidence::TierCounts;
    use std::fmt::Write;

    fn table<'a>(
        out: &mut String,
        title: &str,
        rows: impl IntoIterator<Item = (&'a str, &'a TierCounts)> + Clone,
    ) {
        let width = rows
            .clone()
            .into_iter()
            .map(|(label, _)| label.chars().count())
            .max()
            .unwrap_or(0)
            .max(22);
        writeln!(
            out,
            "{title:<width$} {:>12} {:>10} {:>10}",
            "unverified", "repeated", "confirmed"
        )
        .unwrap();
        for (label, n) in rows {
            writeln!(
                out,
                "{label:<width$} {:>12} {:>10} {:>10}",
                n.unverified, n.repeated, n.confirmed
            )
            .unwrap();
        }
    }
    table(
        out,
        "stored tier",
        [
            ("total", &tiers.total),
            ("reviewed", &tiers.reviewed),
            ("shadow", &tiers.shadow),
        ],
    );
    out.push('\n');
    table(
        out,
        "acceptance route",
        tiers.by_route.iter().map(|(&k, v)| (k, v)),
    );
    out.push('\n');
    table(
        out,
        "extractor family",
        tiers.by_extractor.iter().map(|(&k, v)| (k, v)),
    );
    out.push('\n');
    table(
        out,
        "top predicates",
        tiers.top_predicates.iter().map(|(k, v)| (k.as_str(), v)),
    );
    writeln!(
        out,
        "Conflicting single-valued pairs · {} same tier, {} different tiers",
        tiers.conflicts.same_tier, tiers.conflicts.different_tiers
    )
    .unwrap();
}

pub fn render_org_identity(report: &mecha_graph_core::orgid::Report, style: &Style) -> String {
    use std::fmt::Write;

    let mut out = String::new();
    let org = &report.org_nodes;
    out.push_str(&style.bold(&format!("{:<32} {:>10}\n", "org_nodes", "nodes")));
    for (label, count) in [
        ("total", org.total),
        ("already_keyed", org.already_keyed),
        ("unique", org.unique),
        ("ambiguous", org.ambiguous),
        ("acronym_only", org.acronym_only),
        ("none", org.none),
        ("unique_with_people_domains", org.unique_with_people_domains),
        ("unique_and_domain_agrees", org.unique_and_domain_agrees),
        (
            "unique_and_domain_disagrees",
            org.unique_and_domain_disagrees,
        ),
        (
            "unique_and_record_has_no_host",
            org.unique_and_record_has_no_host,
        ),
        (
            "ambiguous_resolved_by_domain",
            org.ambiguous_resolved_by_domain,
        ),
        ("ambiguous_unresolved", org.ambiguous_unresolved),
    ] {
        writeln!(out, "{label:<32} {count:>10}").unwrap();
    }

    let text = &report.text_employers;
    out.push_str(&style.bold(&format!(
        "\n{:<32} {:>10} {:>18}\n",
        "text_employers", "facts", "distinct_strings"
    )));
    for (label, count) in [
        ("resolves_to_one_org_node", &text.resolves_to_one_org_node),
        (
            "resolves_to_several_org_nodes",
            &text.resolves_to_several_org_nodes,
        ),
        ("unique", &text.unique),
        ("ambiguous", &text.ambiguous),
        ("acronym_only", &text.acronym_only),
        ("none", &text.none),
    ] {
        writeln!(
            out,
            "{label:<32} {:>10} {:>18}",
            count.facts, count.distinct_strings
        )
        .unwrap();
    }
    writeln!(
        out,
        "{:<32} {:>10}",
        "subject_domain_agrees", text.subject_domain_agrees
    )
    .unwrap();

    let mail = &report.mail_domains;
    out.push_str(&style.bold(&format!("\n{:<32} {:>10}\n", "mail_domains", "people")));
    for (label, count) in [
        ("people", mail.people),
        ("names_one_record", mail.names_one_record),
        ("names_several_records", mail.names_several_records),
        ("several_one_exact_host", mail.several_one_exact_host),
        ("several_one_root", mail.several_one_root),
        ("several_settled", mail.several_settled),
        ("several_rules_conflict", mail.several_rules_conflict),
        ("settled_has_works_at", mail.settled_has_works_at),
        ("settled_no_works_at", mail.settled_no_works_at),
        ("names_no_record", mail.names_no_record),
        ("has_works_at", mail.has_works_at),
        ("works_at_org_node_matches", mail.works_at_org_node_matches),
        ("no_works_at", mail.no_works_at),
    ] {
        writeln!(out, "{label:<32} {count:>10}").unwrap();
    }
    use mecha_graph_core::orgid::Writes;
    let (label, counts) = match &report.writes {
        Writes::WouldWrite(c) => ("would_write", c),
        Writes::Written(c) => ("written", c),
    };
    out.push_str(&style.bold(&format!("\n{label:<32} {:>10}\n", "count")));
    for (label, count) in [
        ("identifiers_added", counts.identifiers_added),
        ("org_nodes_created", counts.org_nodes_created),
        (
            "affiliation_facts_written",
            counts.affiliation_facts_written,
        ),
        ("org_already_has_ror", counts.org_already_has_ror),
        ("org_no_match", counts.org_no_match),
        ("org_acronym_only", counts.org_acronym_only),
        ("org_unresolved", counts.org_unresolved),
        ("org_domain_disagrees", counts.org_domain_disagrees),
        ("ror_held_by_another_node", counts.ror_held_by_another_node),
        (
            "affiliation_already_present",
            counts.affiliation_already_present,
        ),
        (
            "affiliation_decided_before",
            counts.affiliation_decided_before,
        ),
        ("domain_no_match", counts.domain_no_match),
        ("domain_unresolved", counts.domain_unresolved),
        ("domain_conflict", counts.domain_conflict),
        ("ror_holder_not_org", counts.ror_holder_not_org),
        ("org_node_may_exist", counts.org_node_may_exist),
        ("missing_display_name", counts.missing_display_name),
    ] {
        writeln!(out, "{label:<32} {count:>10}").unwrap();
    }
    writeln!(
        out,
        "\n{:<32} {:>10}",
        "registry_records", report.registry_records
    )
    .unwrap();
    writeln!(out, "\n{}", report.notes.join(" ")).unwrap();
    out
}

pub fn render_expiry(r: &mecha_graph_core::expiry::Report, apply: bool, style: &Style) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    if !apply {
        writeln!(out, "{}", style.bold("Expiry dry run (nothing changed)")).unwrap();
    }
    writeln!(
        out,
        "scanned {} · eligible {} · within limit {} · closed {} · limit {} · remaining {}",
        r.scanned, r.eligible, r.within_limit, r.closed, r.limit, r.remaining
    )
    .unwrap();
    writeln!(out, "{}", style.bold("Eligible by evidence and acceptance")).unwrap();
    writeln!(
        out,
        "unverified {} · repeated {} · reviewed {} · shadow {}",
        r.by_tier.unverified, r.by_tier.repeated, r.by_acceptance.reviewed, r.by_acceptance.shadow
    )
    .unwrap();
    writeln!(out, "{}", style.bold("Eligible by age in days")).unwrap();
    for label in mecha_graph_core::expiry::AGE_BANDS {
        writeln!(
            out,
            "  {label:<24} {}",
            r.by_age_days.get(label).copied().unwrap_or_default()
        )
        .unwrap();
    }
    writeln!(out, "{}", style.bold("Eligible by predicate (top 15)")).unwrap();
    for (label, count) in &r.by_predicate {
        writeln!(out, "  {label:<24} {count}").unwrap();
    }
    let p = &r.protected;
    writeln!(out, "{}", style.bold("Protected")).unwrap();
    writeln!(out, "denials {} · aggregates {} · corrections {} · task associations {} · disputes {} · confirmed {} · accepted {}",
        p.denial, p.aggregate, p.correction, p.task_association, p.dispute, p.confirmed, p.accepted).unwrap();
    writeln!(
        out,
        "{} {}",
        style.bold("Kept only by retrieval"),
        r.kept_by_retrieval
    )
    .unwrap();
    out
}

pub fn render_evidence(report: &mecha_graph_core::evidence::Evidence, style: &Style) -> String {
    use std::fmt::Write;

    let mut out = style.bold("Live fact routes\n");
    let width = 22;
    writeln!(
        out,
        "{:<width$} {:>9} {:>9} {:>9}",
        "route", "total", "reviewed", "shadow"
    )
    .unwrap();
    for (name, n) in &report.routes {
        writeln!(
            out,
            "{name:<width$} {:>9} {:>9} {:>9}",
            n.total, n.reviewed, n.shadow
        )
        .unwrap();
    }
    for (why, n) in &report.undetermined {
        writeln!(
            out,
            "  {:>7} undetermined · {} reviewed, {} shadow · {why}",
            n.total, n.reviewed, n.shadow
        )
        .unwrap();
    }

    let expired = &report.expired;
    writeln!(
        out,
        "\n{} {} · unverified {} · repeated {}",
        style.bold("Expired facts"),
        expired.total,
        expired.unverified,
        expired.repeated
    )
    .unwrap();

    for (name, c) in [("LLM", &report.llm), ("All", &report.all)] {
        writeln!(
            out,
            "\n{}",
            style.bold(&format!("{name} live facts · distinct sources"))
        )
        .unwrap();
        writeln!(
            out,
            "{:<width$} {:>9} {:>9} {:>9} {:>9} {:>9}",
            "measure", 0, 1, 2, 3, "4+"
        )
        .unwrap();
        for (label, d) in [
            ("episodes", &c.episodes),
            ("source kinds", &c.kinds),
            ("days", &c.days),
        ] {
            writeln!(
                out,
                "{label:<width$} {:>9} {:>9} {:>9} {:>9} {:>9}",
                d.zero, d.one, d.two, d.three, d.four_plus
            )
            .unwrap();
        }
        let width = c
            .top_predicates
            .iter()
            .map(|(p, _)| p.chars().count())
            .max()
            .unwrap_or(0)
            .max(width);
        writeln!(
            out,
            "\n{:<width$} {:>8} {:>11} {:>9} {:>9} {:>8}",
            "tier / top predicates", "total", "independent", "repeated", "single", "other"
        )
        .unwrap();
        for (label, h) in [
            ("total", &c.total),
            ("reviewed", &c.reviewed),
            ("shadow", &c.shadow),
        ]
        .into_iter()
        .chain(c.top_predicates.iter().map(|(p, n)| (p.as_str(), n)))
        {
            writeln!(
                out,
                "{label:<width$} {:>8} {:>11} {:>9} {:>9} {:>8}",
                h.total, h.independent_kinds, h.repeated, h.single_sighting, h.other
            )
            .unwrap();
        }
    }

    out.push_str(&style.bold("\nComputed evidence tiers · live facts\n"));
    render_tiers(&mut out, &report.tiers);

    out.push_str(&style.bold("\nworks_at: what a check could use\n"));
    let w = &report.works_at;
    out.push_str("people and orgs count distinct nodes; every other row counts facts\n");
    writeln!(
        out,
        "{:<width$} {:>9} {:>12} {:>10} {:>10}",
        "measure", "count", "unverified", "repeated", "confirmed"
    )
    .unwrap();
    for (label, count, tiers) in [
        ("facts", w.facts, Some(&w.by_tier)),
        ("people", w.people, None),
        ("orgs", w.orgs, None),
        ("outside_population", w.outside_population, None),
        ("outside_literal_object", w.outside_literal_object, None),
        ("person_has_orcid", w.person_has_orcid, None),
        ("person_has_email", w.person_has_email, None),
        ("person_has_org_email", w.person_has_org_email, None),
        ("person_has_no_key", w.person_has_no_key, None),
        ("org_has_url", w.org_has_url, None),
        ("org_has_no_key", w.org_has_no_key, None),
        ("org_email_and_org_url", w.org_email_and_org_url, None),
        (
            "domain_agrees",
            w.domain_agrees,
            Some(&w.domain_agrees_by_tier),
        ),
        ("domain_disagrees", w.domain_disagrees, None),
        ("affiliation_agrees", w.affiliation_agrees, None),
        ("affiliation_differs", w.affiliation_differs, None),
        ("affiliation_none", w.affiliation_none, None),
    ] {
        write!(out, "{label:<width$} {count:>9}").unwrap();
        if let Some(t) = tiers {
            write!(
                out,
                " {:>12} {:>10} {:>10}",
                t.unverified, t.repeated, t.confirmed
            )
            .unwrap();
        }
        out.push('\n');
    }

    out.push_str(&style.bold("\nShadow facts · ever retrieved\n"));
    writeln!(out, "{:<width$} {:>9} {:>9}", "age", "yes", "no").unwrap();
    for s in &report.shadow_age {
        let age = s
            .older_than_days
            .map_or_else(|| "all".into(), |n| format!("> {n} days"));
        writeln!(
            out,
            "{age:<width$} {:>9} {:>9}",
            s.retrieved, s.never_retrieved
        )
        .unwrap();
    }
    out.push_str(&style.bold("\nPending candidates · precheck flags\n"));
    writeln!(
        out,
        "{:<width$} {:>9} {:>13} {:>9}",
        "age", "similar", "contradiction", "none"
    )
    .unwrap();
    let mut lower = None;
    for p in &report.pending {
        let age = match (lower, p.through_days) {
            (None, Some(n)) => format!("<= {n} days"),
            (Some(m), Some(n)) => format!("> {m} to {n} days"),
            (Some(m), None) => format!("> {m} days"),
            _ => "all".into(),
        };
        writeln!(
            out,
            "{age:<width$} {:>9} {:>13} {:>9}",
            p.similar_flagged, p.contradiction, p.none
        )
        .unwrap();
        lower = p.through_days;
    }
    out.push_str(&style.bold("\nHuman verdicts\n"));
    for (title, rows) in [
        ("top predicates", &report.human.top_predicates),
        ("source kind", &report.human.by_source_kind),
    ] {
        let width = rows
            .iter()
            .map(|v| v.label.chars().count())
            .max()
            .unwrap_or(0)
            .max(width);
        writeln!(
            out,
            "{title:<width$} {:>9} {:>9} {:>9}",
            "accepted", "rejected", "accept %"
        )
        .unwrap();
        for v in rows {
            writeln!(
                out,
                "{:<width$} {:>9} {:>9} {:>8.1}%",
                v.label, v.accepted, v.rejected, v.accept_pct
            )
            .unwrap();
        }
        out.push('\n');
    }
    for note in report.notes {
        writeln!(out, "{note}").unwrap();
    }
    out
}

pub fn render_stats(h: &HealthStats, style: &Style) -> String {
    let mut out = String::new();
    out.push_str(&style.bold("episodes\n"));
    let total: i64 = h.episodes_by_source.iter().map(|(_, n)| n).sum();
    for (source, n) in &h.episodes_by_source {
        out.push_str(&format!("  {source:<18} {n:>7}\n"));
    }
    out.push_str(&format!("  {:<18} {total:>7}\n", style.dim("total")));

    out.push_str(&style.bold("\ngraph\n"));
    for (t, n) in &h.nodes_by_type {
        out.push_str(&format!("  {t:<18} {n:>7}\n"));
    }
    out.push_str(&format!(
        "  {:<18} {:>7}   {}\n",
        "facts (live)",
        h.facts_live,
        style.dim(&format!("({} incl. history)", h.facts_total))
    ));

    out.push_str(&style.bold("\npipeline\n"));
    out.push_str(&format!(
        "  enriched {:.1}% · embedded {:.1}% · isolated nodes {:.1}%\n",
        h.enriched_pct, h.embedded_pct, h.isolated_pct
    ));
    out.push_str(&format!(
        "  review queue {} · live contradictions {} · llm-only facts {}\n",
        h.merge_queue_depth, h.live_contradictions, h.llm_only_facts
    ));
    out.push_str(&format!(
        "  decayed beliefs {} (valid time closed by decay; expiry is counted apart)\n",
        h.decayed_beliefs
    ));

    // The graph's only ground truth of usefulness: accept rate says a fact
    // isn't wrong, retrieval says it was worth having. A class accepted
    // politely and never served is clutter with a good review record —
    // this is the number that decides what to stop generating.
    out.push_str(&format!(
        "\nshadow (unreviewed): {} live · {} ever served · {} surfaced for verdict\n",
        h.shadow_live, h.shadow_served, h.shadow_surfaced
    ));
    out.push_str(&style.bold("\nfact usage (ever retrieved, by extractor)\n"));
    for u in &h.fact_usage {
        let pct = match u.retrieved_pct {
            Some(p) => format!("{p:.0}%"),
            None => "-".to_string(),
        };
        out.push_str(&format!(
            "  {:<32} {:>6} live · {:>5} retrieved ({:>4}) · {:>6} serves\n",
            u.extractor, u.live, u.retrieved, pct, u.touches
        ));
    }

    out.push_str(&style.bold("\nsources\n"));
    for s in &h.ingest_state {
        let flag = if s.last_error.is_some() {
            style.accent("ERROR")
        } else if s.stale {
            style.accent("STALE")
        } else {
            "ok".to_string()
        };
        out.push_str(&format!(
            "  {:<16} {:<6} last ok {}\n",
            s.source,
            flag,
            s.last_ok_at.as_deref().unwrap_or("never")
        ));
        if let Some(e) = &s.last_error {
            out.push_str(&format!("    {}\n", style.dim(e)));
        }
    }

    // §11.4: a number without an action is decoration — flag what needs one.
    let mut alerts = Vec::new();
    if h.merge_queue_depth > 10 {
        alerts.push(format!(
            "review queue {} > 10 → mecha-graph review",
            h.merge_queue_depth
        ));
    }
    if h.unfit_parents > 0 {
        alerts.push(format!(
            "{} task(s) filed under a node that is never a parent (slips; the survey lists plausible old filings besides) → mecha-graph repair-parents, then --apply",
            h.unfit_parents
        ));
    }
    if h.isolated_pct > 25.0 {
        alerts.push(format!(
            "isolated {:.0}% > 25% → check Tier 1/2 linkers",
            h.isolated_pct
        ));
    }
    if h.live_contradictions > 0 {
        alerts.push(format!(
            "{} live contradictions → fact review",
            h.live_contradictions
        ));
    }
    for s in &h.ingest_state {
        if s.stale {
            alerts.push(format!("{} stale > 24h → check the source", s.source));
        }
    }
    if !alerts.is_empty() {
        out.push_str(&style.bold("\nalerts\n"));
        for a in alerts {
            out.push_str(&format!("  ⚠ {a}\n"));
        }
    }
    out
}
