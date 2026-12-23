//! What an assertion compares and names: a numeric operand above
//! `i64::MAX` keeps its value, and a TLA+ trace asks for an event that
//! nobody logs.

use async_trait::async_trait;
use moonpool_sim::observability::tla::trace_from_timeline;
use moonpool_sim::{
    SimContext, SimulationBuilder, SimulationReport, SimulationResult, Workload,
    assert_always_less_than_or_equal_to,
};

/// Runs `check` once, as a workload.
struct Once(fn(&SimContext));

#[async_trait]
impl Workload for Once {
    fn name(&self) -> &'static str {
        "once"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        (self.0)(ctx);
        Ok(())
    }
}

fn run(check: fn(&SimContext)) -> SimulationReport {
    SimulationBuilder::new()
        .workload_factory(move || Box::new(Once(check)))
        .set_iterations(1)
        .run()
        .expect("the simulation is configured")
}

/// Two values that both exceed `i64::MAX` stay different.
#[test]
fn a_large_operand_keeps_its_value() {
    let above = run(|_| {
        assert_always_less_than_or_equal_to!(u64::MAX, u64::MAX - 5, "the large value is lower");
    });
    assert!(
        above
            .assertion_violations
            .iter()
            .any(|line| line.contains("the large value is lower")),
        "{:?}",
        above.assertion_violations
    );
    let below = run(|_| {
        assert_always_less_than_or_equal_to!(u64::MAX - 5, u64::MAX, "the large value is lower");
    });
    assert!(!below.is_failure(), "{:?}", below.assertion_violations);
}

/// A name in the list of a trace that no event carries is a coverage gap.
#[test]
fn a_trace_asks_for_every_event_it_names() {
    let report = run(|ctx| {
        tracing::info!("vote");
        let _ = trace_from_timeline(ctx.observability(), &["vote", "vot"]);
    });
    let gaps = report.coverage_violations.join("\n");
    assert!(gaps.contains("holds an event vot"), "{gaps}");
    assert!(!gaps.contains("holds an event vote"), "{gaps}");
}
