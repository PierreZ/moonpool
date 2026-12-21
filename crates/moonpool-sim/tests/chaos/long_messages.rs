//! Two assertion sites whose messages share their first 63 bytes stay two
//! sites in the report and in the coverage rule (#464).
//!
//! A slot keeps only the first 63 bytes of its message, but it is identified
//! by the hash of the full message. The report must not merge the two slots,
//! and `SimulationReport::{site, stats, reached}` find each by its full
//! message.

use async_trait::async_trait;
use moonpool_sim::{SimContext, SimulationBuilder, SimulationResult, Workload};

/// 76 bytes each; the two messages are different only from byte 70.
const PASSES: &str = "the coordinator must not accept a commit when the log is behind: case passes";
const NEVER: &str = "the coordinator must not accept a commit when the log is behind: case never ";

/// One site that passes and one site that never passes.
struct SharedPrefix;

#[async_trait]
impl Workload for SharedPrefix {
    fn name(&self) -> &'static str {
        "client"
    }

    async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> {
        moonpool_sim::assert_sometimes!(
            true,
            "the coordinator must not accept a commit when the log is behind: case passes"
        );
        moonpool_sim::assert_sometimes!(
            false,
            "the coordinator must not accept a commit when the log is behind: case never "
        );
        Ok(())
    }
}

#[test]
fn messages_that_share_63_bytes_stay_two_sites() {
    assert!(PASSES.len() >= 64 && NEVER.len() >= 64);
    assert_eq!(PASSES.as_bytes()[..63], NEVER.as_bytes()[..63]);

    let report = SimulationBuilder::new()
        .until_coverage_stable(2, 6)
        .workload(SharedPrefix)
        .run()
        .expect("the run completes");

    let names: Vec<&String> = report
        .assertion_results
        .keys()
        .filter(|name| name.starts_with("the coordinator"))
        .collect();
    assert_eq!(names.len(), 2, "two sites, two results: {names:?}");
    assert!(
        names.iter().all(|name| name.contains("… #")),
        "a cut message ends with … and a hash suffix: {names:?}"
    );
    let never = names
        .iter()
        .find(|name| report.assertion_results[name.as_str()].successes == 0)
        .expect("the site that never passes keeps its own result");
    assert!(
        report
            .coverage_violations
            .iter()
            .any(|violation| violation.contains(never.as_str())),
        "the never-passing site is a coverage violation: {:?}",
        report.coverage_violations
    );

    // Each site is found by its full message, whatever its report name.
    assert!(report.reached(PASSES), "the passing site is reached");
    assert!(
        !report.reached(NEVER),
        "the never-passing site is not reached"
    );
    let passes = report.stats(PASSES).expect("the passing site ran");
    let never = report.stats(NEVER).expect("the never-passing site ran");
    assert_eq!(passes.successes, passes.total_checks);
    assert_eq!(never.successes, 0);
    assert!(never.total_checks > 0);
    assert_ne!(
        report.site(PASSES).map(|site| site.msg_hash),
        report.site(NEVER).map(|site| site.msg_hash)
    );
    assert!(report.site("a message no site has").is_none());
    assert!(!report.reached("a message no site has"));

    // The coverage rule does not count the second site as reached.
    let saturation = report.saturation.expect("saturation is reported");
    assert_eq!(saturation.sometimes_total, 2);
    assert_eq!(saturation.sometimes_hit, 1);
    assert!(report.convergence_timeout, "the run cannot cover the site");
}

/// One site of each shape that `reached` judges apart, each message longer
/// than a slot or a bucket keeps.
struct EveryKind;

const ALL: &str = "every proposition of this compound site is never true at the same time";
const EACH: &str = "a bucketed site whose message is longer than the 31 bytes a bucket keeps";
const ALWAYS: &str = "an always site that holds on every evaluation of this long message here";

#[async_trait]
impl Workload for EveryKind {
    fn name(&self) -> &'static str {
        "client"
    }

    async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> {
        // Evaluated, so it passes in the slot, but never all true at once.
        moonpool_sim::assert_sometimes_all!(
            "every proposition of this compound site is never true at the same time",
            [("left", true), ("right", false)]
        );
        moonpool_sim::assert_sometimes_each!(
            "a bucketed site whose message is longer than the 31 bytes a bucket keeps",
            [("key", 1)]
        );
        moonpool_sim::assert_always!(
            true,
            "an always site that holds on every evaluation of this long message here"
        );
        Ok(())
    }
}

#[test]
fn reached_judges_each_kind_by_its_full_message() {
    let report = SimulationBuilder::new()
        .set_iterations(2)
        .workload(EveryKind)
        .run()
        .expect("the run completes");

    let all = report.site(ALL).expect("the compound site ran");
    assert!(
        all.pass_count > 0,
        "the slot counts each evaluation as a pass"
    );
    assert!(
        !report.reached(ALL),
        "a compound site is reached only when every proposition held at once"
    );
    assert!(report.reached(EACH), "the bucketed site filled a bucket");
    assert!(report.site(EACH).is_none(), "a bucketed site has no slot");
    assert!(report.reached(ALWAYS), "the always site was evaluated");
    assert_eq!(report.stats(ALWAYS).map(|stats| stats.successes), Some(2));
}
