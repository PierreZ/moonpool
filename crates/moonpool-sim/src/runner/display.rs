//! The one renderer for simulation reports.
//!
//! `write_report` renders every section once, with or without ANSI colour.
//! [`eprint_report`] uses it with colour when stderr is a terminal and
//! `NO_COLOR` is unset; the report's `Display` impl uses it with colour off
//! through `fmt_report`, so the plain text and the coloured text never
//! drift apart.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{IsTerminal, Write};

use moonpool_assertions::AssertKind;
use moonpool_core::metrics::{HistogramValue, f64_to_u64};

use super::report::{
    AssertionDetail, AssertionStatus, BucketSiteSummary, ExplorationReport, SaturationSignal,
    SimulationReport, fmt_duration, fmt_num, format_recipe, kind_label, kind_sort_order,
};

// ---------------------------------------------------------------------------
// ANSI escape helpers
// ---------------------------------------------------------------------------

mod ansi {
    pub const RESET: &str = "\x1b[0m";
    pub const BOLD: &str = "\x1b[1m";
    pub const DIM: &str = "\x1b[2m";
    pub const RED: &str = "\x1b[31m";
    pub const GREEN: &str = "\x1b[32m";
    pub const YELLOW: &str = "\x1b[33m";
    pub const BOLD_RED: &str = "\x1b[1;31m";
    pub const BOLD_GREEN: &str = "\x1b[1;32m";
    pub const BOLD_YELLOW: &str = "\x1b[1;33m";
    pub const BOLD_CYAN: &str = "\x1b[1;36m";
}

/// `code` when colour is on, nothing otherwise.
fn paint(code: &'static str, color: bool) -> &'static str {
    if color { code } else { "" }
}

/// Whether to emit ANSI color codes.
fn use_color() -> bool {
    std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

// ---------------------------------------------------------------------------
// Progress bar
// ---------------------------------------------------------------------------

const BAR_WIDTH: usize = 20;

/// Render a progress bar: `████████░░░░░░░░░░░░  62.5%`
fn progress_bar(fraction: f64, color: bool) -> String {
    let bar_width_u32 = u32::try_from(BAR_WIDTH).expect("bar width fits in u32");
    let filled_f = (fraction * f64::from(bar_width_u32))
        .round()
        .clamp(0.0, f64::from(bar_width_u32));
    let filled = usize::try_from(f64_to_u64(filled_f))
        .unwrap_or(usize::MAX)
        .min(BAR_WIDTH);
    let empty = BAR_WIDTH - filled;

    let bar_color = if !color {
        ""
    } else if fraction >= 0.5 {
        ansi::GREEN
    } else if fraction >= 0.2 {
        ansi::YELLOW
    } else {
        ansi::RED
    };
    let reset = paint(ansi::RESET, color);

    format!(
        "{}{}{}{}  {:.1}%",
        bar_color,
        "█".repeat(filled),
        "░".repeat(empty),
        reset,
        fraction * 100.0
    )
}

// ---------------------------------------------------------------------------
// Section header
// ---------------------------------------------------------------------------

const RULE_WIDTH: usize = 56;

/// Print a section header like: `━━━ Title ━━━━━━━━━━━━━━━━━━━━━━`
fn section_header(w: &mut impl Write, title: &str, color: bool, style: &str) {
    let prefix = "━━━ ";
    let suffix_char = '━';
    // title + spaces around it
    let content_len = prefix.len() + title.len() + 1; // +1 for trailing space
    let trail = if RULE_WIDTH > content_len {
        RULE_WIDTH - content_len
    } else {
        3
    };

    let style = if color { style } else { "" };
    let _ = write!(w, "\n{style}{prefix}{title} ");
    for _ in 0..trail {
        let _ = write!(w, "{suffix_char}");
    }
    let _ = writeln!(w, "{}", paint(ansi::RESET, color));
}

// ---------------------------------------------------------------------------
// Status indicators
// ---------------------------------------------------------------------------

fn status_icon(status: AssertionStatus, color: bool) -> &'static str {
    match (status, color) {
        (AssertionStatus::Pass, true) => "\x1b[32m✓\x1b[0m",
        (AssertionStatus::Fail, true) => "\x1b[1;31m✗\x1b[0m",
        (AssertionStatus::Miss, true) => "\x1b[33m○\x1b[0m",
        (AssertionStatus::Pass, false) => "✓",
        (AssertionStatus::Fail, false) => "✗",
        (AssertionStatus::Miss, false) => "○",
    }
}

// ---------------------------------------------------------------------------
// Main entry point
// ---------------------------------------------------------------------------

/// Print the simulation report to stderr with colors if supported.
///
/// Colour is dropped when stderr is not a terminal or the `NO_COLOR`
/// environment variable is set; the text is then the report's `Display`
/// output.
pub fn eprint_report(report: &SimulationReport) {
    let color = use_color();
    let mut w = std::io::stderr().lock();
    write_report(&mut w, report, color);
}

/// Render the plain (uncoloured) report into a `fmt::Formatter`: the body of
/// `impl Display for SimulationReport`.
///
/// [`write_report`] writes to an `io::Write` and drops write errors, so the
/// formatter is wrapped in an adapter that latches the first `fmt::Error`
/// and reports it once the render is over.
pub(crate) fn fmt_report(f: &mut fmt::Formatter<'_>, report: &SimulationReport) -> fmt::Result {
    let mut w = FormatterWriter { f, error: None };
    write_report(&mut w, report, false);
    w.error.map_or(Ok(()), Err)
}

/// `fmt::Formatter` seen as an `io::Write`.
///
/// Every chunk `write_fmt` hands over is a whole formatted piece, so it is
/// valid UTF-8; a formatter failure is latched in `error` because the
/// renderer ignores the `io::Error` it is also handed.
struct FormatterWriter<'a, 'b> {
    f: &'a mut fmt::Formatter<'b>,
    error: Option<fmt::Error>,
}

impl Write for FormatterWriter<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let text = std::str::from_utf8(buf)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if let Err(e) = self.f.write_str(text) {
            self.error.get_or_insert(e);
            return Err(std::io::Error::other(e));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_report_summary(w: &mut impl Write, report: &SimulationReport, color: bool) {
    let rate = report.success_rate();
    let (rate_icon, rate_color) = if report.failed_runs == 0 {
        ("✓", ansi::BOLD_GREEN)
    } else {
        ("✗", ansi::BOLD_RED)
    };

    let _ = writeln!(
        w,
        "  {} iterations   {} passed   {} failed   {rate_color}{rate_icon} {rate:.1}%{reset}",
        report.iterations,
        report.successful_runs,
        report.failed_runs,
        rate_color = paint(rate_color, color),
        rate_icon = rate_icon,
        rate = rate,
        reset = paint(ansi::RESET, color),
    );
    let _ = writeln!(
        w,
        "  Base seed    {} (replay the run with .base_seed({}))",
        report.run_id, report.run_id
    );
}

fn write_report_timing(w: &mut impl Write, report: &SimulationReport) {
    let _ = writeln!(w);
    let _ = writeln!(
        w,
        "  Wall Time    {:<14} {} total",
        fmt_duration(report.average_wall_time()) + " avg",
        fmt_duration(report.metrics.wall_time),
    );
    if report.jobs > 1 {
        let _ = writeln!(
            w,
            "  Elapsed      {} on {} threads",
            fmt_duration(report.elapsed),
            report.jobs,
        );
    }
    let _ = writeln!(
        w,
        "  Sim Time     {} avg",
        fmt_duration(report.average_simulated_time()),
    );
    let _ = writeln!(
        w,
        "  Events       {} avg",
        fmt_num(f64_to_u64(report.average_events_processed().round())),
    );
    write_report_deployment(w, report);
    write_report_shards(w, report);
}

/// Each shard's run over the successful seeds: the share of time with room
/// for 0, 1 and 2 or more losses, the faults admitted and the faults that
/// waited for a repair, and the processes that declared it when more than
/// one did in a run. Silent with no shard.
fn write_report_shards(w: &mut impl Write, report: &SimulationReport) {
    let mut total: BTreeMap<&str, crate::runner::shard::ShardReport> = BTreeMap::new();
    for metrics in report.individual_metrics.iter().flatten() {
        for (name, shard) in &metrics.shards {
            total.entry(name.as_str()).or_default().absorb(shard);
        }
    }
    if total.is_empty() {
        return;
    }
    let _ = writeln!(
        w,
        "  Shards       room 0 / 1 / 2+, admitted, waited, declarers when several"
    );
    let kinds = |counts: &BTreeMap<crate::engine::Kind, u64>| -> String {
        if counts.is_empty() {
            return "none".to_string();
        }
        counts
            .iter()
            .map(|(kind, count)| format!("{count} {kind}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let declarers = |shard: &crate::runner::shard::ShardReport| -> String {
        if shard.runs_declared_by_several == 0 {
            return String::new();
        }
        let by: Vec<&str> = shard.declared_by.iter().map(String::as_str).collect();
        format!(
            ", declared by several processes in {} runs ({})",
            shard.runs_declared_by_several,
            by.join(", ")
        )
    };
    for (name, shard) in total {
        let all = shard
            .room
            .iter()
            .sum::<std::time::Duration>()
            .as_millis()
            .max(1);
        let pct = |at: usize| shard.room[at].as_millis() * 100 / all;
        let _ = writeln!(
            w,
            "    {name}: {}% / {}% / {}%, admitted {}, waited {}{}",
            pct(0),
            pct(1),
            pct(2),
            kinds(&shard.admitted),
            kinds(&shard.waited),
            declarers(&shard),
        );
    }
}

/// The processes workloads spawned and retired, by group, over the
/// successful seeds. Silent when no seed changed the deployment.
fn write_report_deployment(w: &mut impl Write, report: &SimulationReport) {
    let mut spawned: BTreeMap<&str, usize> = BTreeMap::new();
    let mut retired: BTreeMap<&str, usize> = BTreeMap::new();
    for metrics in report.individual_metrics.iter().flatten() {
        for (group, ips) in &metrics.deployment.spawned {
            *spawned.entry(group.as_str()).or_default() += ips.len();
        }
        for (group, ips) in &metrics.deployment.retired {
            *retired.entry(group.as_str()).or_default() += ips.len();
        }
    }
    if spawned.is_empty() && retired.is_empty() {
        return;
    }
    let mut groups: Vec<&str> = spawned.keys().chain(retired.keys()).copied().collect();
    groups.sort_unstable();
    groups.dedup();
    let per_group: Vec<String> = groups
        .iter()
        .map(|group| {
            format!(
                "{group} +{} -{}",
                spawned.get(group).copied().unwrap_or(0),
                retired.get(group).copied().unwrap_or(0)
            )
        })
        .collect();
    let _ = writeln!(
        w,
        "  Deployment   {} (spawned, retired)",
        per_group.join(", ")
    );
}

fn write_report_faulty_seeds(w: &mut impl Write, report: &SimulationReport, color: bool) {
    if report.seeds_failing.is_empty() {
        return;
    }
    let _ = writeln!(w);
    let _ = write!(
        w,
        "  {}Faulty seeds:{} ",
        paint(ansi::BOLD_RED, color),
        paint(ansi::RESET, color)
    );
    let _ = writeln!(w, "{:?}", report.seeds_failing);
    if !report.seeds_stalled.is_empty() {
        let _ = writeln!(w, "  Stalled seeds: {:?}", report.seeds_stalled);
    }
    for seed in &report.seeds_failing {
        if let Some(cause) = report.failure_causes.get(seed) {
            let _ = writeln!(w, "  Seed {seed}: {cause}");
        }
        if let Some(story) = report.failed_seeds.get(seed) {
            write_failed_seed(w, story);
        }
        let _ = writeln!(w, "  Replay: .set_debug_seeds(vec![{seed}])");
    }
}

/// The fault story of one failing seed, under its cause line.
fn write_failed_seed(w: &mut impl Write, story: &crate::runner::fault_summary::FailedSeedReport) {
    use crate::runner::fault_summary::format_ms;
    if let Some(first) = &story.first_violation {
        let _ = writeln!(
            w,
            "    First violation at {}: {}",
            format_ms(first.time_ms),
            first.message
        );
    }
    if !story.regimes.is_empty() {
        let _ = writeln!(w, "    Regimes: {}", story.regimes.join("; "));
    }
    if story.fault_counts.is_empty() {
        let _ = writeln!(w, "    Faults: none struck");
    } else {
        let mut counts: Vec<(&String, &u64)> = story.fault_counts.iter().collect();
        counts.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let counts: Vec<String> = counts
            .into_iter()
            .map(|(kind, count)| format!("{kind} x{count}"))
            .collect();
        let _ = writeln!(w, "    Faults: {}", counts.join(", "));
    }
    if !story.last_faults.is_empty() {
        let until = if story.first_violation.is_some() {
            "before it"
        } else {
            "of the run"
        };
        let _ = writeln!(w, "    Last faults {until}:");
        for fault in &story.last_faults {
            let _ = writeln!(w, "      {fault}");
        }
    }
}

/// Render the whole report — every section, in order — to `w`, with ANSI
/// colour when `color` is set. Write errors are ignored: the report is a
/// best-effort diagnostic, never a result.
pub(crate) fn write_report(w: &mut impl Write, report: &SimulationReport, color: bool) {
    // === Header ===
    section_header(w, "Simulation Report", color, ansi::BOLD_CYAN);

    write_report_summary(w, report, color);
    write_report_timing(w, report);
    write_report_faulty_seeds(w, report, color);

    // === Exploration ===
    if let Some(ref exp) = report.exploration {
        write_exploration(w, exp, color);
    }

    write_fault_census(w, report, color);

    // === Assertions ===
    if !report.assertion_details.is_empty() {
        write_assertions(w, &report.assertion_details, color);
    }

    // === Violations ===
    if !report.assertion_violations.is_empty() {
        section_header(w, "Violations", color, ansi::BOLD_RED);
        for v in &report.assertion_violations {
            let _ = writeln!(
                w,
                "  {}✗{}  {v}",
                paint(ansi::BOLD_RED, color),
                paint(ansi::RESET, color)
            );
        }
    }

    // === Coverage Gaps ===
    if !report.coverage_violations.is_empty() {
        section_header(w, "Coverage Gaps", color, ansi::BOLD_YELLOW);
        for v in &report.coverage_violations {
            let _ = writeln!(
                w,
                "  {}○{}  {v}",
                paint(ansi::YELLOW, color),
                paint(ansi::RESET, color)
            );
        }
    }

    // === Buckets ===
    if !report.bucket_summaries.is_empty() {
        write_buckets(w, &report.bucket_summaries, color);
    }

    // === Saturation (UntilCoverageStable) ===
    if let Some(sat) = &report.saturation {
        let (title, style) = if report.convergence_timeout {
            ("Saturation FAILED", ansi::BOLD_RED)
        } else if report.wall_clock_budget_spent {
            ("Wall-clock budget spent", ansi::BOLD)
        } else {
            ("Saturated", ansi::BOLD)
        };
        section_header(w, title, color, style);
        match sat.signal {
            SaturationSignal::CodeCoverage => {
                let _ = writeln!(
                    w,
                    "  {} / {} sometimes hit · code coverage stable at {} / {} edges for {} seeds",
                    sat.sometimes_hit,
                    sat.sometimes_total,
                    fmt_num(u64::try_from(sat.edges_covered).unwrap_or(u64::MAX)),
                    fmt_num(u64::try_from(sat.edges_total).unwrap_or(u64::MAX)),
                    sat.plateau_seeds,
                );
            }
            SaturationSignal::AssertionCoverage => {
                let _ = writeln!(
                    w,
                    "  {} / {} sometimes hit · assertion coverage stable for {} seeds (no sancov — run via 'cargo xtask sim run' for code-coverage-driven stop)",
                    sat.sometimes_hit, sat.sometimes_total, sat.plateau_seeds,
                );
            }
        }
        if report.convergence_timeout {
            let _ = writeln!(
                w,
                "  UntilCoverageStable hit the iteration cap without saturating.",
            );
        }
    } else if report.convergence_timeout {
        section_header(w, "Saturation FAILED", color, ansi::BOLD_RED);
        let _ = writeln!(
            w,
            "  UntilCoverageStable hit the iteration cap without saturating.",
        );
    }

    if !report.corpus_seeds.is_empty() {
        let _ = writeln!(
            w,
            "  {} seeds grew coverage (the corpus)",
            report.corpus_seeds.len()
        );
    }

    // === Application Metrics ===
    if !report.app_metrics.is_empty() {
        write_app_metrics(w, report, color);
    }

    // === Per-Seed Metrics ===
    if report.seeds_used.len() > 1 {
        write_seeds(w, report, color);
    }

    let _ = writeln!(w);
}

// ---------------------------------------------------------------------------
// Sub-sections
// ---------------------------------------------------------------------------

fn write_exploration(w: &mut impl Write, exp: &ExplorationReport, color: bool) {
    section_header(w, "Exploration", color, ansi::BOLD_CYAN);

    if exp.converged {
        let _ = writeln!(
            w,
            "  Status       {}CONVERGED{}",
            paint(ansi::BOLD_GREEN, color),
            paint(ansi::RESET, color)
        );
    }

    let _ = writeln!(
        w,
        "  Timelines    {:<16} Bugs         {}",
        fmt_num(exp.total_timelines),
        fmt_num(exp.bugs_found),
    );
    let _ = writeln!(
        w,
        "  Expansions   {:<16} Discoveries  {}",
        fmt_num(exp.expansions),
        fmt_num(exp.discoveries),
    );
    if exp.edge_expansions > 0 {
        let _ = writeln!(w, "  Edge Expand  {}", fmt_num(exp.edge_expansions));
    }
    if exp.max_active_workers > 0 {
        let _ = writeln!(
            w,
            "  Peak Workers {}",
            fmt_num(u64::try_from(exp.max_active_workers).unwrap_or(u64::MAX)),
        );
    }

    // Progress bar
    let _ = writeln!(w);
    if exp.sancov_edges_total > 0 {
        let covered_u32 = u32::try_from(exp.sancov_edges_covered).unwrap_or(u32::MAX);
        let total_u32 = u32::try_from(exp.sancov_edges_total).unwrap_or(u32::MAX);
        let frac = f64::from(covered_u32) / f64::from(total_u32);
        let _ = writeln!(
            w,
            "  Code Cov     {}   {} / {} edges",
            progress_bar(frac, color),
            fmt_num(u64::try_from(exp.sancov_edges_covered).unwrap_or(u64::MAX)),
            fmt_num(u64::try_from(exp.sancov_edges_total).unwrap_or(u64::MAX)),
        );
    }

    // Bug recipes
    if !exp.bug_recipes.is_empty() {
        let _ = writeln!(w);
        let _ = writeln!(
            w,
            "  {}Bug Recipes{}",
            paint(ansi::BOLD, color),
            paint(ansi::RESET, color)
        );
        for br in &exp.bug_recipes {
            let _ = writeln!(w, "    seed={}: {}", br.seed, format_recipe(&br.recipe));
            let pairs: Vec<String> = br
                .recipe
                .iter()
                .map(|(count, seed)| format!("({count}, {seed})"))
                .collect();
            let _ = writeln!(
                w,
                "      Replay: .replay_timeline({}, vec![{}])",
                br.seed,
                pairs.join(", ")
            );
        }
    }
}

/// How often each fault kind struck over the root seeds, most frequent
/// first, then the families that were on and never struck. Silent when no
/// fault struck and no family was on.
fn write_fault_census(w: &mut impl Write, report: &SimulationReport, color: bool) {
    if report.fault_census.is_empty() && report.families_never_struck.is_empty() {
        return;
    }
    section_header(
        w,
        &format!("Faults ({})", report.fault_census.len()),
        color,
        ansi::BOLD_CYAN,
    );
    let mut tallies: Vec<_> = report.fault_census.iter().collect();
    tallies.sort_by(|a, b| b.1.total.cmp(&a.1.total).then(a.0.cmp(b.0)));
    let width = tallies.iter().map(|(key, _)| key.len()).max().unwrap_or(0);
    for (key, tally) in tallies {
        let _ = writeln!(
            w,
            "  {key:<width$}  {} seeds  {} total",
            fmt_num(tally.seeds),
            fmt_num(tally.total)
        );
    }
    for (family, seeds) in &report.families_never_struck {
        let _ = writeln!(
            w,
            "  {}○{}  never struck: {family} (on in {} seeds)",
            paint(ansi::YELLOW, color),
            paint(ansi::RESET, color),
            fmt_num(*seeds)
        );
    }
}

fn write_assertions(w: &mut impl Write, details: &[AssertionDetail], color: bool) {
    section_header(
        w,
        &format!("Assertions ({})", details.len()),
        color,
        ansi::BOLD_CYAN,
    );

    let mut sorted: Vec<&AssertionDetail> = details.iter().collect();
    sorted.sort_by(|a, b| {
        kind_sort_order(a.kind)
            .cmp(&kind_sort_order(b.kind))
            .then(a.status.cmp(&b.status))
            .then(a.msg.cmp(&b.msg))
    });

    // Compute max message length for alignment (capped)
    let max_msg = sorted
        .iter()
        .map(|d| d.msg.len())
        .max()
        .unwrap_or(0)
        .min(40);

    for detail in &sorted {
        let icon = status_icon(detail.status, color);
        let kind = kind_label(detail.kind);
        let msg = &detail.msg;
        // Truncate very long messages
        let display_msg = if msg.len() > 40 {
            format!("\"{}...\"", &msg[..msg.floor_char_boundary(37)])
        } else {
            format!("\"{msg}\"")
        };

        let stats = match detail.kind {
            AssertKind::Sometimes | AssertKind::Reachable => {
                let total = detail.pass_count + detail.fail_count;
                let rate = if total > 0 {
                    let pass_u32 = u32::try_from(detail.pass_count).unwrap_or(u32::MAX);
                    let total_u32 = u32::try_from(total).unwrap_or(u32::MAX);
                    (f64::from(pass_u32) / f64::from(total_u32)) * 100.0
                } else {
                    0.0
                };
                format!(
                    "{} / {}  ({:.1}%)",
                    fmt_num(detail.pass_count),
                    fmt_num(total),
                    rate
                )
            }
            AssertKind::NumericSometimes | AssertKind::NumericAlways => {
                format!(
                    "{} pass  {} fail  best: {}",
                    fmt_num(detail.pass_count),
                    fmt_num(detail.fail_count),
                    detail.watermark,
                )
            }
            AssertKind::BooleanSometimesAll => {
                format!(
                    "{} calls  frontier: {}/{}  combinations: {}",
                    fmt_num(detail.pass_count),
                    detail.frontier,
                    detail.frontier_target,
                    detail.combinations_seen,
                )
            }
            _ => {
                // Always, AlwaysOrUnreachable, Unreachable
                format!(
                    "{} pass  {} fail",
                    fmt_num(detail.pass_count),
                    fmt_num(detail.fail_count),
                )
            }
        };

        // An always-style site is judged by its failures, not by its reach.
        let seeds = match detail.kind {
            AssertKind::Sometimes
            | AssertKind::Reachable
            | AssertKind::NumericSometimes
            | AssertKind::BooleanSometimesAll => {
                // Only an exploration timeline reaches a site and is no seed.
                let only = if detail.status == AssertionStatus::Pass && detail.seeds_reached == 0 {
                    ", only in timelines"
                } else {
                    ""
                };
                format!("  in {} seeds{only}", fmt_num(detail.seeds_reached))
            }
            _ => String::new(),
        };

        // Pad message for alignment
        let pad = if max_msg + 2 > display_msg.len() {
            max_msg + 2 - display_msg.len()
        } else {
            1
        };

        let _ = writeln!(
            w,
            "  {icon}  {kind:<12} {display_msg}{padding}{stats}{seeds}",
            icon = icon,
            kind = kind,
            display_msg = display_msg,
            padding = " ".repeat(pad),
            stats = stats,
            seeds = seeds,
        );
    }
}

fn write_buckets(w: &mut impl Write, summaries: &[BucketSiteSummary], color: bool) {
    let total_buckets: usize = summaries.iter().map(|s| s.buckets_discovered).sum();
    section_header(
        w,
        &format!(
            "Buckets ({} across {} sites)",
            total_buckets,
            summaries.len()
        ),
        color,
        ansi::BOLD_CYAN,
    );
    for bs in summaries {
        let _ = writeln!(
            w,
            "  {:<34}  {:>3} buckets  {:>8} hits  in {} seeds",
            format!("\"{}\"", bs.msg),
            bs.buckets_discovered,
            fmt_num(bs.total_hits),
            fmt_num(bs.seeds_reached),
        );
    }
}

/// Largest number of metric series printed before the rest are elided.
///
/// One series per node per label combination adds up fast; the full set is
/// always available on the report itself.
const MAX_METRIC_ROWS: usize = 30;

fn write_app_metrics(w: &mut impl Write, report: &SimulationReport, color: bool) {
    let metrics = &report.app_metrics;
    section_header(
        w,
        &format!("Metrics ({} series)", metrics.len()),
        color,
        ansi::BOLD_CYAN,
    );

    for agg in metrics.iter().take(MAX_METRIC_ROWS) {
        // Counters read as a run total; gauges as the range they moved over.
        // A histogram adds its observation count, which its sum alone hides.
        let summary = match agg.kind {
            "gauge" => format!(
                "{:>12} avg  {:>12} min  {:>12} max",
                fmt_metric(agg.mean()),
                fmt_metric(agg.min),
                fmt_metric(agg.max),
            ),
            "histogram" => {
                let count = agg.histogram.as_ref().map_or(0, |h| h.count);
                format!(
                    "{:>12} total  {:>12} obs  {:>12} avg",
                    fmt_metric(agg.total),
                    fmt_num(count),
                    fmt_metric(agg.histogram.as_ref().map_or(0.0, HistogramValue::mean)),
                )
            }
            _ => format!(
                "{:>12} total  {:>12} per seed",
                fmt_metric(agg.total),
                fmt_metric(agg.per_seed_mean()),
            ),
        };
        let _ = writeln!(w, "  {:<52}  {summary}", truncate_key(&agg.key, 52));
    }

    if metrics.len() > MAX_METRIC_ROWS {
        let dim = paint(ansi::DIM, color);
        let reset = paint(ansi::RESET, color);
        let _ = writeln!(
            w,
            "  {dim}... {} more series (see SimulationReport::app_metrics){reset}",
            metrics.len() - MAX_METRIC_ROWS,
        );
    }
}

/// Format a metric scalar: integral values print without a decimal tail, so a
/// counter reads `1,234` rather than `1234.00`.
fn fmt_metric(v: f64) -> String {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 1e15 {
        let magnitude = fmt_num(f64_to_u64(v.abs().round()));
        if v.is_sign_negative() && v != 0.0 {
            format!("-{magnitude}")
        } else {
            magnitude
        }
    } else {
        format!("{v:.2}")
    }
}

/// Shorten a series key to `width`, keeping the head (metric name plus the
/// first labels) since that is what identifies the series.
fn truncate_key(key: &str, width: usize) -> String {
    if key.chars().count() <= width {
        return key.to_owned();
    }
    let head: String = key.chars().take(width.saturating_sub(1)).collect();
    format!("{head}…")
}

fn write_seeds(w: &mut impl Write, report: &SimulationReport, color: bool) {
    section_header(w, "Seeds", color, ansi::BOLD_CYAN);

    let dim = paint(ansi::DIM, color);
    let reset = paint(ansi::RESET, color);

    let per_seed_tl = report.exploration.as_ref().map(|e| &e.per_seed_timelines);

    for (i, seed) in report.seeds_used.iter().enumerate() {
        if let Some(Ok(m)) = report.individual_metrics.get(i) {
            let tl_suffix = per_seed_tl
                .and_then(|v| v.get(i))
                .map_or_default(|t| format!("   {} timelines", fmt_num(*t)));
            let style = if report.seeds_failing.contains(seed) {
                paint(ansi::RED, color)
            } else {
                dim
            };
            let _ = writeln!(
                w,
                "  {style}#{:<3}  seed={:<14}  {}   {} sim   {} events{tl}{reset}",
                i + 1,
                seed,
                fmt_duration(m.wall_time),
                fmt_duration(m.simulated_time),
                fmt_num(m.events_processed),
                tl = tl_suffix,
            );
        } else if let Some(Err(_)) = report.individual_metrics.get(i) {
            let _ = writeln!(
                w,
                "  {red}#{:<3}  seed={:<14}  FAILED{reset}",
                i + 1,
                seed,
                red = paint(ansi::BOLD_RED, color),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_non_ascii_assertion_message_is_truncated_on_a_char_boundary() {
        // "é" occupies bytes 36..38: a cut at byte 37 would split it.
        let msg = format!("{}é{}", "a".repeat(36), "b".repeat(10));
        let detail = AssertionDetail {
            msg,
            msg_hash: 0,
            kind: AssertKind::Always,
            pass_count: 1,
            fail_count: 0,
            watermark: 0,
            frontier: 0,
            frontier_target: 0,
            combinations_seen: 0,
            status: AssertionStatus::Pass,
            seeds_reached: 1,
        };
        let mut out = Vec::new();
        write_assertions(&mut out, &[detail], false);
        let out = String::from_utf8(out).expect("report is UTF-8");
        assert!(out.contains(&format!("\"{}...\"", "a".repeat(36))));
    }
}
