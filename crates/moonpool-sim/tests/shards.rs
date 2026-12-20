//! The fault engine through the builder and the `shard!` macro: one run
//! holds a group of each kind, and the attrition draws crashes and wipes
//! for all of them from what each rule allows.
//!
//! - `node` (`Dynamic`): three replicas of shard `orders`, which must keep a
//!   majority. A replica that boots with no copy on its disk rebuilds it for
//!   one second, then declares itself a member again.
//! - `tb` (`Static(AllBut(1))`): the harness gives the rule. No code says a
//!   wiped copy is whole again, so the group can lose one copy in a run
//!   (more wipes of that same machine cost nothing).
//! - `client` (`Random`): nothing to protect.
//! - `mm` (`Random`, only reboots): the engine never wipes it.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::engine::Kind;
use moonpool_sim::{
    Attrition, AttritionScope, Chaos, ChaosMode, GroupFaults, Invariant, Keep, Process,
    SIM_FAULT_EVENT_NAME, ShardCounts, SimContext, SimulationBuilder, SimulationReport,
    SimulationResult, TimeProvider, TraceQuery, Workload, assert_always, shard,
};

/// The event a [`Node`] emits when its rebuilt copy is whole again.
const HEALED: &str = "copy_rebuilt";

/// The state key of the replicas that hold a whole copy of `orders`.
const WHOLE: &str = "orders:whole";

/// The file that tells a replica its copy survived.
const MARKER: &str = "orders-copy";

/// A replica of shard `orders`.
struct Node;

impl Node {
    /// Declare `orders` with the replicas whole now: `me` added or taken
    /// out first.
    fn declare(ctx: &SimContext, me: &str, whole: bool) {
        let mut members: BTreeSet<String> = ctx.state().get(WHOLE).unwrap_or_default();
        if whole {
            members.insert(me.to_string());
        } else {
            members.remove(me);
        }
        ctx.state().publish(WHOLE, members.clone());
        shard!("orders", keep = Keep::Majority, members = members);
    }

    /// Whether the copy survived on this disk.
    async fn has_copy(ctx: &SimContext) -> bool {
        ctx.storage().exists(MARKER).await.unwrap_or(false)
    }

    /// Write the copy and make it durable.
    async fn rebuild(ctx: &SimContext) -> std::io::Result<()> {
        let file = ctx
            .storage()
            .open(MARKER, OpenOptions::create_write())
            .await?;
        file.write_at(0, b"whole").await?;
        file.sync_all().await?;
        ctx.storage().sync_dir(".").await
    }
}

#[async_trait]
impl Process for Node {
    fn name(&self) -> &'static str {
        "node"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let me = ctx.my_ip().to_string();
        if Self::has_copy(ctx).await {
            Self::declare(ctx, &me, true);
        } else {
            Self::declare(ctx, &me, false);
            if ctx.time().sleep(Duration::from_secs(1)).await.is_err() {
                return Ok(());
            }
            if Self::rebuild(ctx).await.is_err() {
                return Ok(());
            }
            Self::declare(ctx, &me, true);
            tracing::info!(target: "shards_test", "copy_rebuilt");
        }
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

/// A process with nothing to protect.
struct Idle(&'static str);

#[async_trait]
impl Process for Idle {
    fn name(&self) -> &'static str {
        self.0
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

/// What the run left in the book, read after the chaos window.
#[derive(Debug, Default, Clone)]
struct Ending {
    counts: ShardCounts,
    orders_slack: Option<usize>,
    tb_slack: Option<usize>,
}

/// Keeps the run alive past the chaos window, then reads the book.
struct Timed {
    ending: Arc<Mutex<Option<Ending>>>,
}

#[async_trait]
impl Workload for Timed {
    fn name(&self) -> &'static str {
        "timed"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let _ = ctx.time().sleep(Duration::from_secs(40)).await;
        Ok(())
    }

    async fn check(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let shards = ctx.shards();
        *self.ending.lock().expect("ending lock") = Some(Ending {
            counts: shards.counts(),
            orders_slack: shards.slack("orders"),
            tb_slack: shards.slack("group tb"),
        });
        Ok(())
    }
}

/// The group of a process IP: the *g*-th group lives on `10.0.{g+1}.x`.
fn group_of(ip: &str) -> &'static str {
    match ip.split('.').nth(2) {
        Some("1") => "node",
        Some("2") => "tb",
        Some("3") => "client",
        Some("4") => "mm",
        _ => "other",
    }
}

/// What the invariant saw across one run.
#[derive(Debug, Default, Clone)]
struct Observed {
    kills: BTreeMap<&'static str, usize>,
    wipes: BTreeMap<&'static str, usize>,
    /// The `tb` machines wiped: a lost copy stays lost, and more faults
    /// on it cost nothing.
    tb_wiped: BTreeSet<String>,
    most_lost_orders: usize,
}

/// Follows the fault timeline and asserts each group's rule at every
/// wipe: at most one `orders` copy not rebuilt, at most one `tb` copy
/// lost in the run, and no wipe of `mm`.
struct Rules {
    fault_cursor: Cell<usize>,
    heal_cursor: Cell<usize>,
    lost_orders: std::cell::RefCell<BTreeSet<String>>,
    observed: Arc<Mutex<Observed>>,
}

impl Invariant for Rules {
    fn name(&self) -> &'static str {
        "shard_rules"
    }

    fn observe(&self, q: &dyn TraceQuery, _sim_time_ms: u64) {
        let mut fresh = q.since(SIM_FAULT_EVENT_NAME, &self.fault_cursor);
        fresh.extend(q.since(HEALED, &self.heal_cursor));
        fresh.sort_by_key(|event| event.seq);
        let mut observed = self.observed.lock().expect("observations lock");
        let mut lost = self.lost_orders.borrow_mut();
        for event in fresh {
            if event.name == HEALED {
                lost.remove(&event.source);
                continue;
            }
            let Some(ip) = event.str("ip") else {
                continue;
            };
            if event.str("kind") != Some("process_force_kill") {
                continue;
            }
            let cause = event.str("cause").unwrap_or("");
            if cause == "restart_in_place" {
                continue;
            }
            let group = group_of(ip);
            *observed.kills.entry(group).or_default() += 1;
            if cause != "crash_and_wipe" {
                continue;
            }
            *observed.wipes.entry(group).or_default() += 1;
            if group == "tb" {
                observed.tb_wiped.insert(ip.to_string());
            }
            if group == "node" {
                lost.insert(ip.to_string());
                observed.most_lost_orders = observed.most_lost_orders.max(lost.len());
            }
            assert_always!(lost.len() <= 1, "shards: orders keeps a majority", {
                "lost" => format!("{lost:?}")
            });
            assert_always!(
                observed.tb_wiped.len() <= 1,
                "shards: tb loses one copy at most"
            );
            assert_always!(
                observed.wipes.get("mm").copied().unwrap_or(0) == 0,
                "shards: mm is never wiped"
            );
        }
    }

    fn reset(&mut self) {
        self.fault_cursor.set(0);
        self.heal_cursor.set(0);
        self.lost_orders.borrow_mut().clear();
    }
}

fn run(seed: u64) -> (SimulationReport, Observed, Ending) {
    let observed = Arc::new(Mutex::new(Observed::default()));
    let ending = Arc::new(Mutex::new(None));
    let report = SimulationBuilder::new()
        .processes(3, || Box::new(Node))
        .faults(GroupFaults::Dynamic)
        .processes(3, || Box::new(Idle("tb")))
        .faults(GroupFaults::Static(Keep::AllBut(1)))
        .processes(2, || Box::new(Idle("client")))
        .processes(1, || Box::new(Idle("mm")))
        .only(&[Kind::Reboot])
        .workload(Timed {
            ending: Arc::clone(&ending),
        })
        .enable_chaos([Chaos::Attrition {
            config: Attrition {
                prob_graceful: 0.0,
                prob_crash: 0.5,
                prob_wipe: 0.5,
                recovery_delay_ms: Some(500..3000),
                grace_period_ms: None,
                interval_ms: None,
                scope: AttritionScope::PerProcess,
            },
            mode: ChaosMode::Random,
        }])
        .invariant(Rules {
            fault_cursor: Cell::new(0),
            heal_cursor: Cell::new(0),
            lost_orders: std::cell::RefCell::default(),
            observed: Arc::clone(&observed),
        })
        .chaos_duration(Duration::from_secs(30))
        .set_iterations(1)
        .set_debug_seeds(vec![seed])
        .run()
        .expect("simulation configuration is valid");
    let observed = observed.lock().expect("observations lock").clone();
    let ending = ending
        .lock()
        .expect("ending lock")
        .take()
        .unwrap_or_default();
    (report, observed, ending)
}

const SEEDS: [u64; 4] = [1, 7, 42, 999];

/// Each group gets what its configuration says, and no more.
#[test]
fn each_group_takes_the_faults_its_rule_allows() {
    let mut total = Observed::default();
    let mut refused_wipes = 0;
    for seed in SEEDS {
        let (report, observed, ending) = run(seed);
        assert_eq!(
            report.failed_runs, 0,
            "seed {seed}: {:?}",
            report.assertion_violations
        );
        assert!(observed.most_lost_orders <= 1, "seed {seed}: {observed:?}");
        assert_eq!(
            ending.orders_slack,
            Some(1),
            "seed {seed}: every orders copy is rebuilt after the chaos window"
        );
        assert_eq!(
            ending.tb_slack,
            Some(1 - observed.tb_wiped.len()),
            "seed {seed}: a tb copy lost stays lost: {observed:?}"
        );
        assert_eq!(ending.counts.no_rule, 0, "seed {seed}");
        refused_wipes += ending.counts.refused_of(Kind::Wipe);
        for (group, kills) in observed.kills {
            *total.kills.entry(group).or_default() += kills;
        }
        for (group, wipes) in observed.wipes {
            *total.wipes.entry(group).or_default() += wipes;
        }
    }
    for group in ["node", "tb", "client", "mm"] {
        assert!(
            total.kills.get(group).copied().unwrap_or(0) > 0,
            "{group} took some crash: {total:?}"
        );
    }
    for group in ["node", "tb", "client"] {
        assert!(
            total.wipes.get(group).copied().unwrap_or(0) > 0,
            "{group} took some wipe: {total:?}"
        );
    }
    assert_eq!(
        refused_wipes, 0,
        "the engine chooses its wipes from what the rule allows: none is refused"
    );
}
