//! What the report says about faults: a failing seed's story (its first
//! violation with the simulated time, the regimes it had on, a count per
//! fault kind and the last faults before the violation), and the campaign's
//! census of the faults that struck and the families that never did.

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
    // `partition` cuts both directions: two events per call, both asked
    // for by the harness.
    assert_eq!(
        story.fault_counts.get("scripted partition_created"),
        Some(&4)
    );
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
    assert!(printed.contains("Faults: scripted partition_created x4"));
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

/// Sleeps through the chaos window.
struct Idler;

#[async_trait]
impl Workload for Idler {
    fn name(&self) -> &'static str {
        "idler"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.time()
            .sleep(Duration::from_secs(3))
            .await
            .map_err(|error| sleep_failed(&error))?;
        Ok(())
    }
}

/// A green campaign counts the faults that struck, seed by seed, and flags
/// a family that was on and never struck. A harness's own partitions are
/// counted apart: they are no strike of the random partition family.
#[test]
fn a_green_campaign_counts_its_faults_and_flags_silent_families() {
    let report = SimulationBuilder::new()
        .workload(Idler)
        .fault_factory(|| Box::new(Cutter))
        .enable_chaos([moonpool_sim::Chaos::Network(
            moonpool_sim::ChaosMode::Random,
        )])
        .chaos_duration(Duration::from_secs(3))
        .set_iterations(3)
        .set_debug_seeds(vec![11, 12, 13])
        .run()
        .expect("simulation configuration is valid");
    assert!(!report.is_failure(), "{report}");
    // The injector cuts both ways twice in every seed.
    let cuts = report.fault_census["scripted partition_created"];
    assert_eq!((cuts.seeds, cuts.total), (3, 12), "{cuts:?}");
    // No traffic, so no random fault struck: the random families are
    // flagged, partition included, and a family that only shapes messages
    // is not.
    for family in ["network: random_close", "network: partition"] {
        assert!(
            report.families_never_struck.contains_key(family),
            "{family}: {:?}",
            report.families_never_struck
        );
    }
    assert!(
        !report
            .families_never_struck
            .contains_key("network: clock_drift")
    );
    let text = report.to_string();
    assert!(text.contains("scripted partition_created"), "{text}");
    assert!(
        text.contains("never struck: network: partition (on in 3 seeds)"),
        "{text}"
    );
}

/// The storage families that had no timeline entry now have one: a short
/// transfer, a lost directory entry.
#[test]
fn short_transfers_and_lost_entries_reach_the_timeline() {
    use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
    use moonpool_sim::{SimWorld, StorageConfiguration};

    let ip: std::net::IpAddr = "10.0.1.1".parse().expect("valid IP");
    let mut sim = SimWorld::new_with_seed(6);
    let mut storage = StorageConfiguration::fast_local();
    storage.short_transfer_probability = 1.0;
    storage.unsynced_dir_entry_loss_probability = 1.0;
    sim.set_storage_config(storage);
    let provider = sim.storage_provider(ip);
    sim.block_on(6, async {
        let file = provider
            .open("short.bin", OpenOptions::new().write(true).create(true))
            .await
            .expect("open");
        let moved = file.write_at(0, &[1_u8; 512]).await.expect("write");
        assert!(moved < 512, "the transfer is short");
    });
    sim.simulate_crash_for_process(ip, true);
    let seen = kinds(&sim);
    assert!(seen.contains(&"storage_short_transfer"), "{seen:?}");
    assert!(seen.contains(&"storage_dir_entry_lost"), "{seen:?}");
}

/// A dropped write that the disk discards whole leaves a timeline entry.
#[test]
fn a_discarded_dropped_write_reaches_the_timeline() {
    use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
    use moonpool_sim::{SimWorld, StorageConfiguration};

    let ip: std::net::IpAddr = "10.0.1.1".parse().expect("valid IP");
    let mut sim = SimWorld::new_with_seed(7);
    let mut storage = StorageConfiguration::fast_local();
    storage.dropped_mutation_discard_probability = 1.0;
    sim.set_storage_config(storage);
    let provider = sim.storage_provider(ip);
    sim.block_on(7, async {
        let file = provider
            .open("drop.bin", OpenOptions::new().write(true).create(true))
            .await
            .expect("open");
        let write = file.write_at(0, &[1_u8; 512]);
        // Poll the write once, so it is in flight, then drop it.
        let mut write = std::pin::pin!(write);
        assert!(futures::poll!(write.as_mut()).is_pending());
    });
    let seen = kinds(&sim);
    assert!(seen.contains(&"storage_mutation_discarded"), "{seen:?}");
}

/// Wipes the first process once at 1 s.
struct Wiper;

#[async_trait]
impl FaultInjector for Wiper {
    fn name(&self) -> &'static str {
        "wiper"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        ctx.sleep(Duration::from_secs(1)).await?;
        ctx.reboot("10.0.1.1", moonpool_sim::RebootKind::CrashAndWipe)?;
        Ok(())
    }
}

/// Reads the typed fault history at the end of the run, after the wiped
/// process's restart (1 s to 10 s after the wipe).
struct HistoryReader;

#[async_trait]
impl Workload for HistoryReader {
    fn name(&self) -> &'static str {
        "history"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.time()
            .sleep(Duration::from_secs(12))
            .await
            .map_err(|error| sleep_failed(&error))?;
        let ip = "10.0.1.1".parse().expect("valid IP");
        let faults = ctx.faults();
        assert_always!(faults.wipes(ip) == 1, "history: the wipe is counted");
        assert_always!(!faults.is_down(ip), "history: the wiped process came back");
        let boots = faults.boots(ip);
        assert_always!(boots.len() == 2, "history: the wipe ended the first boot");
        Ok(())
    }
}

/// A workload reads the faults of its run as typed values.
#[test]
fn a_workload_reads_its_faults_typed() {
    struct Idle;
    #[async_trait]
    impl moonpool_sim::Process for Idle {
        fn name(&self) -> &'static str {
            "idle"
        }
        async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
            ctx.shutdown().cancelled().await;
            Ok(())
        }
    }

    let report = SimulationBuilder::new()
        .processes(1, || Box::new(Idle))
        .workload(HistoryReader)
        .fault_factory(|| Box::new(Wiper))
        .chaos_duration(Duration::from_secs(3))
        .set_iterations(1)
        .set_debug_seeds(vec![21])
        .run()
        .expect("simulation configuration is valid");
    assert!(!report.is_failure(), "{report}");
}

/// Returns from `run` at 1 s, by itself.
struct Quitter;

#[async_trait]
impl moonpool_sim::Process for Quitter {
    fn name(&self) -> &'static str {
        "quitter"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.time()
            .sleep(Duration::from_secs(1))
            .await
            .map_err(|error| sleep_failed(&error))?;
        Ok(())
    }
}

/// Checks at 2 s that the process that quit is down, with no kill.
struct ExitReader;

#[async_trait]
impl Workload for ExitReader {
    fn name(&self) -> &'static str {
        "exit-reader"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.time()
            .sleep(Duration::from_secs(2))
            .await
            .map_err(|error| sleep_failed(&error))?;
        let ip = "10.0.1.1".parse().expect("valid IP");
        let faults = ctx.faults();
        let boots = faults.boots(ip);
        assert_always!(
            boots.len() == 1
                && boots[0]
                    .ended
                    .is_some_and(|end| end.kill.is_none() && end.at_ms == 1000),
            "history: an exit ends the boot with no kill"
        );
        assert_always!(
            faults.down() == vec![ip],
            "history: the process that quit is down"
        );
        Ok(())
    }
}

/// A process whose `run` returns is down, its boot ended by the exit.
#[test]
fn a_process_that_quits_is_down() {
    let report = SimulationBuilder::new()
        .processes(1, || Box::new(Quitter))
        .workload(ExitReader)
        .set_iterations(1)
        .set_debug_seeds(vec![22])
        .run()
        .expect("simulation configuration is valid");
    assert!(!report.is_failure(), "{report}");
}

/// Crashes the first process at 1 s; it restarts 1 s to 10 s later.
struct Crasher;

#[async_trait]
impl FaultInjector for Crasher {
    fn name(&self) -> &'static str {
        "crasher"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        ctx.sleep(Duration::from_secs(1)).await?;
        ctx.reboot("10.0.1.1", moonpool_sim::RebootKind::Crash)?;
        Ok(())
    }
}

/// Retires the crashed process while it is down, then checks at 12 s that
/// it stayed down.
struct Retirer;

#[async_trait]
impl Workload for Retirer {
    fn name(&self) -> &'static str {
        "retirer"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.time()
            .sleep(Duration::from_millis(1001))
            .await
            .map_err(|error| sleep_failed(&error))?;
        ctx.deployment().retire("10.0.1.1")?;
        ctx.time()
            .sleep(Duration::from_secs(11))
            .await
            .map_err(|error| sleep_failed(&error))?;
        let ip = "10.0.1.1".parse().expect("valid IP");
        let faults = ctx.faults();
        assert_always!(
            faults.is_down(ip),
            "history: a process retired while down stays down"
        );
        assert_always!(
            faults.count(|record| matches!(
                record.event,
                moonpool_sim::SimFaultEvent::ProcessRestart { .. }
            )) == 0,
            "history: a retired process gets no restart"
        );
        Ok(())
    }
}

/// A process retired while a restart is pending stays down.
#[test]
fn a_process_retired_while_down_stays_down() {
    struct Idle;
    #[async_trait]
    impl moonpool_sim::Process for Idle {
        fn name(&self) -> &'static str {
            "idle"
        }
        async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
            ctx.shutdown().cancelled().await;
            Ok(())
        }
    }

    let report = SimulationBuilder::new()
        .processes(1, || Box::new(Idle))
        .workload(Retirer)
        .fault_factory(|| Box::new(Crasher))
        .chaos_duration(Duration::from_secs(3))
        .set_iterations(1)
        .set_debug_seeds(vec![23])
        .run()
        .expect("simulation configuration is valid");
    assert!(!report.is_failure(), "{report}");
}

/// Slows a machine, heals it, and cuts and heals a pair.
struct Repairer;

#[async_trait]
impl FaultInjector for Repairer {
    fn name(&self) -> &'static str {
        "repairer"
    }

    async fn inject(&mut self, ctx: &FaultContext) -> SimulationResult<()> {
        use moonpool_sim::Slowness;
        let slow = Slowness {
            disk: 7,
            ..Slowness::HEALTHY
        };
        ctx.sleep(Duration::from_secs(1)).await?;
        ctx.set_slowness("10.0.0.1", slow)?;
        ctx.partition("10.0.0.1", "10.0.0.2")?;
        ctx.sleep(Duration::from_millis(500)).await?;
        ctx.set_slowness("10.0.0.1", Slowness::HEALTHY)?;
        ctx.heal_partition("10.0.0.1", "10.0.0.2")
    }
}

/// The census counts faults, not the repairs that end them. The story of a
/// red seed still shows the repairs in its last faults.
#[test]
fn the_census_does_not_count_repairs() {
    let report = SimulationBuilder::new()
        .workload(Breaker)
        .fault_factory(|| Box::new(Repairer))
        .chaos_duration(Duration::from_secs(5))
        .set_iterations(1)
        .set_debug_seeds(vec![3])
        .run()
        .expect("simulation configuration is valid");
    let census = &report.fault_census;
    let slowed: u64 = census
        .iter()
        .filter(|(key, _)| key.contains("slowness_changed"))
        .map(|(_, count)| count.total)
        .sum();
    assert_eq!(slowed, 1, "{census:?}");
    assert!(
        census.keys().all(|key| !key.contains("healed")),
        "{census:?}"
    );
    let last = &report.failed_seeds[&3].last_faults;
    assert!(
        last.iter().any(|fault| fault.contains("partition_healed")),
        "{last:?}"
    );
}
