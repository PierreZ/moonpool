//! A failing seed's report names its first violation with the simulated
//! time, the regimes it had on, a count per fault kind and the last faults
//! before the violation (#698).

use std::time::Duration;

use async_trait::async_trait;
use moonpool_sim::{
    FaultContext, FaultInjector, SimContext, SimulationBuilder, SimulationError, SimulationResult,
    TimeProvider, Workload, assert_always,
};

fn sleep_failed(error: &moonpool_core::TimeError) -> SimulationError {
    SimulationError::InvalidState(format!("sleep failed: {error}"))
}

/// Breaks an always-assertion at 2 s, then a second one at 3 s.
struct Breaker;

#[async_trait]
impl Workload for Breaker {
    fn name(&self) -> &'static str {
        "breaker"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.time()
            .sleep(Duration::from_secs(2))
            .await
            .map_err(|error| sleep_failed(&error))?;
        assert_always!(false, "red report: the planted violation");
        ctx.time()
            .sleep(Duration::from_secs(1))
            .await
            .map_err(|error| sleep_failed(&error))?;
        assert_always!(false, "red report: a later violation");
        Ok(())
    }
}

/// Cuts two workload addresses at 1 s, and again at 2.5 s.
struct Cutter;

#[async_trait]
impl FaultInjector for Cutter {
    fn name(&self) -> &'static str {
        "cutter"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        ctx.sleep(Duration::from_secs(1)).await?;
        ctx.partition("10.0.0.1", "10.0.0.2")?;
        ctx.sleep(Duration::from_millis(1500)).await?;
        ctx.partition("10.0.0.2", "10.0.0.1")?;
        Ok(())
    }
}

#[test]
fn a_red_seed_report_names_its_first_violation_and_the_faults_before_it() {
    let report = SimulationBuilder::new()
        .workload(Breaker)
        .fault_factory(|| Box::new(Cutter))
        .chaos_duration(Duration::from_secs(5))
        .set_iterations(1)
        .set_debug_seeds(vec![3])
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(report.failed_runs, 1, "{report}");
    let story = report
        .failed_seeds
        .get(&3)
        .expect("the failing seed has a story");
    let first = story.first_violation.as_ref().expect("a first violation");
    assert_eq!(first.message, "red report: the planted violation");
    assert_eq!(first.time_ms, 2000, "the violation's simulated time");
    assert_eq!(story.regimes, ["custom injectors x1"]);
    // `partition` cuts both directions: two events per call.
    assert_eq!(story.fault_counts.get("partition_created"), Some(&4));
    assert_eq!(
        story.last_faults.len(),
        2,
        "only the cut before the violation is listed: {:?}",
        story.last_faults
    );
    assert!(
        story.last_faults[0].starts_with("1.000s partition_created"),
        "{:?}",
        story.last_faults
    );
    let printed = report.to_string();
    assert!(printed.contains("First violation at 2.000s: red report: the planted violation"));
    assert!(printed.contains("Faults: partition_created x4"));
}

#[test]
fn a_seed_that_fails_with_no_fault_says_none_struck() {
    let report = SimulationBuilder::new()
        .workload(Breaker)
        .set_iterations(1)
        .set_debug_seeds(vec![3])
        .run()
        .expect("simulation configuration is valid");
    // The planted violation still fails the seed without any fault: the
    // story says that no fault struck.
    let story = report
        .failed_seeds
        .get(&3)
        .expect("the failing seed has a story");
    assert!(story.fault_counts.is_empty());
    assert_eq!(story.regimes, Vec::<String>::new());
    assert!(report.to_string().contains("Faults: none struck"));
}

fn kinds(sim: &moonpool_sim::SimWorld) -> Vec<&'static str> {
    sim.take_faults()
        .iter()
        .map(|record| record.event.kind())
        .collect()
}

/// The faults that had no timeline entry now have one: a slowness change,
/// a disk stall, a refused connect.
#[test]
fn slowness_disk_stalls_and_refused_connects_reach_the_timeline() {
    use moonpool_core::{NetworkProvider, OpenOptions, StorageFile, StorageProvider};
    use moonpool_sim::{
        ConnectFailureMode, NetworkConfiguration, SimWorld, Slowness, StorageConfiguration,
    };

    let ip: std::net::IpAddr = "10.0.1.1".parse().expect("valid IP");
    let mut network = NetworkConfiguration::fast_local();
    network.chaos.connect_failure_mode = ConnectFailureMode::AlwaysFail;
    let mut sim = SimWorld::new_with_network_config_and_seed(network, 5);

    sim.set_slowness(
        ip,
        Slowness {
            cpu: 1,
            disk: 7,
            network: 1,
        },
    );
    assert!(kinds(&sim).contains(&"slowness_changed"));

    let mut storage = StorageConfiguration::fast_local();
    storage.disk_stall_probability = 1.0;
    sim.set_storage_config(storage);
    let provider = sim.storage_provider(ip);
    sim.block_on(5, async {
        let file = provider
            .open(
                "stall.bin",
                OpenOptions::new().read(true).write(true).create(true),
            )
            .await
            .expect("open");
        file.write_at(0, &[1_u8; 512]).await.expect("write");
    });
    let seen = kinds(&sim);
    assert!(seen.contains(&"disk_stall"), "{seen:?}");

    // Buggify decides each refusal: try until one lands.
    moonpool_sim::buggify_init(1.0);
    let net = sim.network_provider(ip);
    let refused = sim.block_on(5, async {
        for _ in 0..64 {
            if let Err(error) = net.connect("10.0.1.2:7").await
                && error.to_string().contains("AlwaysFail")
            {
                return true;
            }
        }
        false
    });
    moonpool_sim::buggify_reset();
    assert!(refused, "a buggified connect is refused");
    assert!(kinds(&sim).contains(&"connect_failed"));
}

/// A failing seed's regimes name the seed-level chaos it had on.
#[test]
fn a_red_seed_report_names_its_regimes() {
    use moonpool_sim::{Attrition, AttritionScope, Chaos, ChaosMode, Pause, Process};

    struct Idle;
    #[async_trait]
    impl Process for Idle {
        fn name(&self) -> &'static str {
            "idle"
        }
        async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
            ctx.shutdown().cancelled().await;
            Ok(())
        }
    }

    let report = SimulationBuilder::new()
        .processes(2, || Box::new(Idle))
        .workload(Breaker)
        .enable_chaos([
            Chaos::Cpu(ChaosMode::Random),
            Chaos::Network(ChaosMode::Random),
            Chaos::Storage(ChaosMode::Random),
            Chaos::Pause {
                config: Pause::new(1),
                mode: ChaosMode::Random,
            },
            Chaos::Attrition {
                config: Attrition {
                    prob_graceful: 0.0,
                    prob_crash: 1.0,
                    prob_wipe: 0.0,
                    recovery_delay_ms: None,
                    grace_period_ms: None,
                    interval_ms: None,
                    scope: AttritionScope::PerProcess,
                },
                mode: ChaosMode::Random,
            },
        ])
        .chaos_duration(Duration::from_secs(5))
        .set_iterations(1)
        .set_debug_seeds(vec![4])
        .run()
        .expect("simulation configuration is valid");
    let story = report
        .failed_seeds
        .get(&4)
        .expect("the failing seed has a story");
    // The seed-level regimes come first, then the families.
    assert_eq!(
        story.regimes[..3],
        ["attrition(crash)", "cpu", "pause(max 1)"]
    );
    assert_eq!(story.regimes.len(), 5, "{:?}", story.regimes);
    assert!(
        story.regimes[3].starts_with("network: ") && story.regimes[3].contains(", "),
        "{:?}",
        story.regimes
    );
    assert!(story.regimes[4].starts_with("storage: "));
}
