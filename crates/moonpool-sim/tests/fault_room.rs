//! How near the limit the fault engine keeps each shard: the share of the
//! chaos window a shard spends with room for 0, 1 and 2 more lost copies.
//!
//! The test system is one `Dynamic` group of six replicas that hold four
//! shards, each of which must keep a majority: `a` and `b` on three
//! replicas (room for one loss at most), `c` and `d` on five (room for
//! two). A replica that boots with no copy of a shard on its disk takes
//! itself out of the shard, rebuilds the copy for one second, then lists
//! itself again. A workload reads each shard's room every 100 ms.
//!
//! The quick test checks the shape on a few seeds. The campaign (ignored;
//! `cargo nextest run -p moonpool-sim --test fault_room --run-ignored only
//! --no-capture`) prints the shares over many seeds.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moonpool_core::{OpenOptions, StorageFile, StorageProvider};
use moonpool_sim::{
    Attrition, AttritionScope, Chaos, ChaosMode, GroupFaults, Keep, Process, SimContext,
    SimulationBuilder, SimulationResult, TimeProvider, Workload, shard,
};

/// The shards, with the replica indexes (0-based) that hold each.
const SHARDS: [(&str, &[usize]); 4] = [
    ("a", &[0, 1, 2]),
    ("b", &[3, 4, 5]),
    ("c", &[0, 1, 2, 3, 4]),
    ("d", &[1, 2, 3, 4, 5]),
];

/// How long the chaos window lasts.
const CHAOS: Duration = Duration::from_secs(30);

/// The state key of the replicas that hold a whole copy of `shard`.
fn whole_key(shard: &str) -> String {
    format!("room:{shard}:whole")
}

/// A replica: index from the last byte of its address.
struct Replica;

impl Replica {
    fn declare(ctx: &SimContext, shard: &'static str, me: &str, whole: bool) {
        let key = whole_key(shard);
        let mut members: BTreeSet<String> = ctx.state().get(&key).unwrap_or_default();
        if whole {
            members.insert(me.to_string());
        } else {
            members.remove(me);
        }
        ctx.state().publish(&key, members.clone());
        shard!(shard, keep = Keep::Majority, members = members);
    }

    async fn rebuild(ctx: &SimContext, marker: &str) -> std::io::Result<()> {
        let file = ctx
            .storage()
            .open(marker, OpenOptions::create_write())
            .await?;
        file.write_at(0, b"whole").await?;
        file.sync_all().await?;
        ctx.storage().sync_dir(".").await
    }
}

#[async_trait]
impl Process for Replica {
    fn name(&self) -> &'static str {
        "replica"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let me = ctx.my_ip().to_string();
        let index = me
            .rsplit('.')
            .next()
            .and_then(|last| last.parse::<usize>().ok())
            .map_or(0, |last| last - 1);
        let mine: Vec<&'static str> = SHARDS
            .iter()
            .filter(|(_, holders)| holders.contains(&index))
            .map(|(name, _)| *name)
            .collect();
        let mut missing = Vec::new();
        for shard in &mine {
            let marker = format!("copy-{shard}");
            if ctx.storage().exists(&marker).await.unwrap_or(false) {
                Self::declare(ctx, shard, &me, true);
            } else {
                Self::declare(ctx, shard, &me, false);
                missing.push(*shard);
            }
        }
        if !missing.is_empty() {
            if ctx.time().sleep(Duration::from_secs(1)).await.is_err() {
                return Ok(());
            }
            for shard in missing {
                if Self::rebuild(ctx, &format!("copy-{shard}")).await.is_err() {
                    return Ok(());
                }
                Self::declare(ctx, shard, &me, true);
            }
        }
        ctx.shutdown().cancelled().await;
        Ok(())
    }
}

/// Samples of room per shard: `[room 0, room 1, room 2 or more]`.
type Room = BTreeMap<&'static str, [u64; 3]>;

/// Reads each shard's room every 100 ms through the chaos window.
struct Sampler {
    room: Arc<Mutex<Room>>,
}

#[async_trait]
impl Workload for Sampler {
    fn name(&self) -> &'static str {
        "sampler"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let tick = Duration::from_millis(100);
        let mut room = Room::new();
        // Let the replicas declare before the first sample.
        let _ = ctx.time().sleep(tick).await;
        let samples = CHAOS.as_millis() / tick.as_millis();
        for _ in 0..samples {
            let shards = ctx.shards();
            for (name, _) in SHARDS {
                if let Some(slack) = shards.slack(name) {
                    room.entry(name).or_default()[slack.min(2)] += 1;
                }
            }
            if ctx.time().sleep(tick).await.is_err() {
                break;
            }
        }
        *self.room.lock().expect("room lock") = room;
        // Past the window, so every copy is rebuilt before the checks.
        let _ = ctx.time().sleep(Duration::from_secs(15)).await;
        Ok(())
    }
}

/// Run one seed; the samples of room per shard.
fn run(seed: u64) -> Room {
    let room = Arc::new(Mutex::new(Room::new()));
    let report = SimulationBuilder::new()
        .processes(6, || Box::new(Replica))
        .faults(GroupFaults::Dynamic)
        .workload(Sampler {
            room: Arc::clone(&room),
        })
        .enable_chaos([Chaos::Attrition {
            config: Attrition {
                prob_graceful: 0.2,
                prob_crash: 0.4,
                prob_wipe: 0.4,
                recovery_delay_ms: Some(500..3000),
                grace_period_ms: None,
                interval_ms: None,
                scope: AttritionScope::PerProcess,
            },
            mode: ChaosMode::Random,
        }])
        .chaos_duration(CHAOS)
        .set_iterations(1)
        .set_debug_seeds(vec![seed])
        .run()
        .expect("simulation configuration is valid");
    assert_eq!(
        report.failed_runs, 0,
        "seed {seed}: {:?}",
        report.assertion_violations
    );
    room.lock().expect("room lock").clone()
}

/// Add `other` into `total`.
fn add(total: &mut Room, other: &Room) {
    for (name, counts) in other {
        let sum = total.entry(name).or_default();
        for (at, count) in counts.iter().enumerate() {
            sum[at] += count;
        }
    }
}

/// The shares, in percent, as one line per shard.
fn shares(total: &Room) -> String {
    total
        .iter()
        .map(|(name, counts)| {
            let all: u64 = counts.iter().sum::<u64>().max(1);
            let pct = |at: usize| counts[at] * 100 / all;
            format!(
                "{name}: room 0 {}%, room 1 {}%, room 2+ {}%",
                pct(0),
                pct(1),
                pct(2)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The shards on three copies spend some time with no room left, those on
/// five lose copies too, and no run breaks a rule.
#[test]
fn shards_spend_time_near_the_limit() {
    let mut total = Room::new();
    for seed in [3, 11, 64] {
        add(&mut total, &run(seed));
    }
    for (name, holders) in SHARDS {
        let counts = total.get(name).copied().unwrap_or_default();
        let near = usize::from(holders.len() != 3);
        assert!(
            counts[near] > 0,
            "{name} never had room {near}:\n{}",
            shares(&total)
        );
    }
}

/// The campaign behind the numbers of the pull request.
#[test]
#[ignore = "campaign: run by hand for the numbers"]
fn campaign_room_shares() {
    let mut total = Room::new();
    for seed in 1..=200 {
        add(&mut total, &run(seed));
    }
    println!("{}", shares(&total));
}
