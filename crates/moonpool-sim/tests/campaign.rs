//! `campaign::run`: the seeds of one campaign on several threads give the
//! report that one thread gives.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_sim::{
    Attrition, AttritionScope, Chaos, ChaosMode, Process, RandomProvider, SeedReach, SimContext,
    SimulationBuilder, SimulationError, SimulationReport, SimulationResult, TimeProvider, Workload,
    assert_always, assert_sometimes, assert_sometimes_each, campaign,
};

struct Server;

#[async_trait]
impl Process for Server {
    fn name(&self) -> &'static str {
        "server"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

/// Fails about one seed in eight, in two ways.
struct Client;

#[async_trait]
impl Workload for Client {
    fn name(&self) -> &'static str {
        "client"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let draw = ctx.random().random_range(0..16_u32);
        assert_always!(draw != 3, "the draw is not three");
        assert_sometimes!(draw == 5, "the draw is five");
        assert_sometimes!(draw > 16, "the draw is out of range");
        assert_sometimes_each!("a draw", [("draw", i64::from(draw))]);
        let _ = ctx.time().sleep(Duration::from_secs(2)).await;
        if draw == 7 {
            return Err(SimulationError::InvalidState("the draw is seven".into()));
        }
        Ok(())
    }
}

fn chaotic() -> SimulationBuilder {
    SimulationBuilder::new()
        .processes(3, || Box::new(Server))
        .workload_factory(|| Box::new(Client))
        .enable_chaos([Chaos::Attrition {
            config: Attrition {
                prob_graceful: 0.5,
                prob_crash: 0.5,
                prob_wipe: 0.0,
                recovery_delay_ms: None,
                grace_period_ms: None,
                interval_ms: Some(100..500),
                scope: AttritionScope::PerProcess,
            },
            mode: ChaosMode::Random,
        }])
        .chaos_duration(Duration::from_secs(1))
        .base_seed(42)
        .set_iterations(200)
}

/// The parts of a report that must not depend on the number of threads.
fn facts(report: &SimulationReport) -> Vec<String> {
    let runs = report.individual_metrics.iter().map(|run| {
        run.as_ref()
            .map(|metrics| (metrics.simulated_time, metrics.events_processed))
            .map_err(ToString::to_string)
    });
    let slots = report
        .assertion_details
        .iter()
        .map(|slot| (&slot.msg, slot.pass_count, slot.fail_count, slot.status));
    let buckets = report
        .bucket_summaries
        .iter()
        .map(|site| (&site.msg, site.buckets_discovered, site.total_hits));
    vec![
        format!(
            "{} runs, {} red",
            report.successful_runs, report.failed_runs
        ),
        format!("{:?}", report.seeds_used),
        format!("{:?}", report.seeds_failing),
        format!("{:?}", report.failure_causes),
        format!("{:?}", report.seed_violations),
        format!("{:?}", report.failed_seeds),
        format!("{:?}", report.fault_census),
        format!("{:?}", report.assertion_violations),
        format!("{:?}", report.coverage_violations),
        format!("{:?}", report.metrics.simulated_time),
        format!("{:?}", runs.collect::<Vec<_>>()),
        format!("{:?}", slots.collect::<Vec<_>>()),
        format!("{:?}", buckets.collect::<Vec<_>>()),
        format!("{:?}", report.reach),
    ]
}

#[test]
fn the_report_does_not_depend_on_the_number_of_threads() {
    let alone = chaotic().run().expect("the campaign is valid");
    assert_eq!(alone.iterations, 200);
    assert!(alone.failed_runs > 0 && alone.successful_runs > 0);
    assert_eq!(alone.assertion_violations.len(), 1);
    assert_eq!(alone.coverage_violations.len(), 1);
    assert!(!alone.fault_census.is_empty());
    for jobs in [1, 4] {
        let report = campaign::run(jobs, chaotic).expect("the campaign is valid");
        assert_eq!(report.jobs, jobs);
        assert_eq!(facts(&report), facts(&alone), "{jobs} jobs");
    }
}

/// The count of a campaign is what its seeds reach when each one runs alone,
/// the red ones too.
#[test]
fn the_reach_of_a_campaign_is_the_sum_of_its_seeds() {
    let campaign = chaotic().set_iterations(60).run().expect("valid");
    assert!(campaign.failed_runs > 0);
    let mut sum = SeedReach::default();
    for &seed in &campaign.seeds_used {
        let alone = chaotic()
            .set_debug_seeds(vec![seed])
            .set_iterations(1)
            .run()
            .expect("valid");
        // In a run of one seed, a site was reached by that seed or by none.
        assert_eq!(alone.reach.seeds, 1);
        for site in ["the draw is five", "the draw is out of range", "a draw"] {
            let reached = u64::from(alone.reached(site));
            assert_eq!(alone.reach.of(site), reached, "seed {seed}: {site}");
        }
        sum.absorb(&alone.reach);
    }
    assert_eq!(campaign.reach, sum);
    let five = campaign.reach.of("the draw is five");
    assert!((1..60).contains(&five), "{five} of 60 seeds");
    assert_eq!(campaign.reach.of("the draw is out of range"), 0);
    let site = campaign.site("the draw is five").expect("the site ran");
    assert_eq!(site.seeds_reached, five);
    assert_eq!(campaign.bucket_summaries[0].seeds_reached, 60);
    assert!(campaign.to_string().contains(&format!("in {five} seeds")));
}

#[test]
fn the_determinism_canary_runs_on_several_threads() {
    let report = campaign::run(4, || chaotic().check_determinism()).expect("valid");
    let alone = chaotic().run().expect("valid");
    assert_eq!(report.seeds_failing, alone.seeds_failing);
    // The replay of a seed is no other seed. It only adds the site of the canary.
    let mut reach = report.reach;
    let canary = "determinism canary: replay matched the recorded draw sequence";
    assert_eq!(reach.sites.remove(canary), Some(reach.seeds));
    assert_eq!(reach, alone.reach);
}

/// Waits, in wall-clock time, until `threads` seeds run at once.
struct Meet(&'static std::sync::Barrier);

#[async_trait]
impl Workload for Meet {
    fn name(&self) -> &'static str {
        "meet"
    }

    async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> {
        self.0.wait();
        Ok(())
    }
}

/// Three seeds that wait for each other end only when each one has a thread:
/// on fewer threads the test hangs, and the runner of the tests kills it.
#[test]
fn seeds_run_at_the_same_time() {
    static ALL: std::sync::Barrier = std::sync::Barrier::new(3);
    let report = campaign::run(3, || {
        SimulationBuilder::new()
            .workload_factory(|| Box::new(Meet(&ALL)))
            .set_iterations(3)
    })
    .expect("the campaign is valid");
    assert_eq!(report.successful_runs, 3);
}

#[test]
fn a_campaign_has_no_more_threads_than_seeds() {
    let builders = AtomicUsize::new(0);
    let report = campaign::run(64, || {
        builders.fetch_add(1, Ordering::Relaxed);
        chaotic().set_iterations(2)
    })
    .expect("the campaign is valid");
    assert_eq!((report.iterations, report.jobs), (2, 2));
    assert_eq!(builders.into_inner(), 2);
}

#[test]
fn a_spent_budget_stops_every_thread() {
    let report = campaign::run(4, || chaotic().wall_clock_budget(Duration::ZERO)).expect("valid");
    assert!(report.wall_clock_budget_spent);
    assert!(
        (1..=4).contains(&report.iterations),
        "{}",
        report.iterations
    );
    let all = chaotic().run().expect("valid").seeds_used;
    assert_eq!(report.seeds_used, all[..report.iterations]);
}

#[test]
fn a_campaign_where_a_seed_needs_the_seeds_before_it_is_refused() {
    let refused = |jobs, build: fn() -> SimulationBuilder| match campaign::run(jobs, build) {
        Err(SimulationError::InvalidConfiguration(reason)) => reason,
        other => panic!("not refused: {other:?}"),
    };
    assert!(refused(0, chaotic).contains("at least one job"));
    let coverage = || chaotic().until_coverage_stable(5, 50);
    assert!(refused(2, coverage).contains("until_coverage_stable"));
    assert!(refused(2, || chaotic().corpus_file("/nonexistent/corpus")).contains("corpus_file"));
    assert!(refused(2, || chaotic().workload(Client)).contains("workload_factory"));
    // One job takes them all.
    assert!(campaign::run(1, coverage).is_ok());
}

/// A helper that panics ends the campaign with that panic, not with a report
/// that misses its seeds.
#[test]
#[should_panic(expected = "the second builder panics")]
fn a_panic_of_a_thread_comes_out() {
    let builders = AtomicUsize::new(0);
    let _ = campaign::run(2, || {
        assert!(
            builders.fetch_add(1, Ordering::Relaxed) == 0,
            "the second builder panics"
        );
        chaotic()
    });
}
