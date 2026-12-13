//! The storage side of the fault engine: what each disk shows for the
//! copies of each shard, and the judgement of every storage fault.
//!
//! A machine's copy of a shard is the bytes it publishes for that shard
//! with [`publish_layout`](crate::SimStorageProvider::publish_layout),
//! whatever the stripe: the engine judges whole copies. The disk shows the
//! copy **damaged** while its disk has failed, a published byte of the
//! shard is damaged (until rewritten, truncated, deleted or no longer
//! published), or a published file of the shard lost its directory entry
//! in a crash (until a file is there again or the path is no longer
//! published). It shows the copy **dirty** while a published byte of the
//! shard, or the directory entry of a published file, is not synced.
//!
//! The shard a group makes (a `Static` group's shard, a `Dynamic` group's
//! guard before its first declaration) has no layout: a machine's copy of
//! it is its whole disk. The disk shows that copy damaged while any of its
//! files holds a damaged sector, lost its entry in a crash, or the disk
//! failed; and dirty while any of its files holds a write or an entry not
//! synced.
//!
//! Every storage fault that can land on a published byte of a shard, or
//! anywhere on a disk that holds a copy of a group's shard, is a
//! [`Fault::Damage`] of that copy, judged by the one rule before it lands.

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::ops::Range;
use std::sync::Arc;

use super::state::StorageState;
use crate::engine::{Aim, Fault, Quorum, Refusal};

/// For one file: whether damage may land on each shard of its regions.
#[derive(Debug, Default)]
pub(crate) struct ShardRule {
    shards: Vec<(Arc<str>, bool)>,
}

impl ShardRule {
    /// For a sector whose regions are `entries`: `None` when no region is
    /// inside a shard; else whether damage may land there, and whether
    /// every region is inside a shard (no replicated fault pattern applies).
    pub(crate) fn verdict(
        &self,
        entries: &[crate::storage::replication::Entry],
    ) -> Option<(bool, bool)> {
        let mut any = false;
        let mut safe = true;
        for (_, shard) in entries {
            let Some(shard) = shard else {
                continue;
            };
            any = true;
            safe &= self
                .shards
                .iter()
                .find(|(name, _)| name == shard)
                .is_none_or(|(_, allowed)| *allowed);
        }
        let only = entries.iter().all(|(_, shard)| shard.is_some());
        any.then_some((safe, only))
    }
}

impl StorageState {
    /// What `ip`'s disk shows now: the shards whose copy is damaged, and
    /// the shards whose copy holds writes not synced.
    pub(crate) fn copy_marks(&self, ip: IpAddr) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut damaged = BTreeSet::new();
        let mut dirty = BTreeSet::new();
        let machine = self.machine_shards(ip);
        if !machine.is_empty() {
            let (disk_damaged, disk_dirty) = self.disk_marks(ip);
            if disk_damaged {
                damaged.extend(machine.iter().cloned());
            }
            if disk_dirty {
                dirty.extend(machine.iter().cloned());
            }
        }
        let Some(layout) = self.layouts.get(&ip) else {
            return (damaged, dirty);
        };
        let failed = self.failed_disks.contains(&ip);
        for (path, bytes, shard, _) in layout.sharded() {
            if damaged.contains(shard) && dirty.contains(shard) {
                continue;
            }
            let name = (ip, path.to_string());
            if failed {
                damaged.insert(shard.to_string());
            }
            let Some(file) = self
                .path_to_file
                .get(&name)
                .and_then(|file_id| self.files.get(file_id).map(|file| (*file_id, file)))
            else {
                // A published file whose entry a crash lost.
                if self.lost_entries.contains(&name) {
                    damaged.insert(shard.to_string());
                }
                continue;
            };
            let (file_id, file) = file;
            if file.image.has_damage() && file.image.damage_overlaps(bytes.clone()) {
                damaged.insert(shard.to_string());
            }
            let size = crate::storage::SECTOR_SIZE as u64;
            let sectors = bytes.start / size..bytes.end.div_ceil(size);
            let entry_unsynced = self.durable_paths.get(&name) != Some(&file_id);
            if entry_unsynced || sectors.clone().any(|sector| file.image.is_dirty(sector)) {
                dirty.insert(shard.to_string());
            }
        }
        (damaged, dirty)
    }

    /// What `ip`'s whole disk shows: whether it holds damage (a damaged
    /// sector in any file, a lost entry, a failed disk), and whether it
    /// holds a write or a directory entry not synced.
    fn disk_marks(&self, ip: IpAddr) -> (bool, bool) {
        let mut damaged = self.failed_disks.contains(&ip)
            || self
                .lost_entries
                .iter()
                .any(|name| name.0 == ip && !self.path_to_file.contains_key(name));
        let mut dirty = false;
        for ((owner, path), file_id) in &self.path_to_file {
            if *owner != ip {
                continue;
            }
            let Some(file) = self.files.get(file_id) else {
                continue;
            };
            damaged |= file.image.has_damage();
            dirty |= self.durable_paths.get(&(ip, path.clone())) != Some(file_id)
                || file.image.has_dirty();
            if damaged && dirty {
                break;
            }
        }
        (damaged, dirty)
    }

    /// The shards whose copy on `ip` is its whole disk.
    fn machine_shards(&self, ip: IpAddr) -> Vec<String> {
        self.shards
            .as_ref()
            .map_or_else(Vec::new, |book| book.machine_shards_of(ip))
    }

    /// Whether the rule allows damage anywhere on `ip`'s disk, for the
    /// shards whose copy there is the whole disk. `count` as for a damage.
    pub(crate) fn machine_damage_ok(&self, ip: IpAddr, count: bool) -> bool {
        self.machine_shards(ip)
            .iter()
            .all(|shard| self.damage_ok(ip, shard, count))
    }

    /// Read every copy of the shards `names` (every shard for `None`) off
    /// the disks into the engine.
    pub(crate) fn refresh_shards(&self, names: Option<&[String]>) {
        if let Some(book) = &self.shards {
            book.refresh(names, &|ip| self.copy_marks(ip));
        }
    }

    /// What `fault` would strike on the disks as they are now, when the
    /// rule allows it; counts nothing. With no shard book every fault is
    /// allowed and strikes nothing the engine protects.
    pub(crate) fn aim_fault(&self, fault: &Fault) -> Result<Aim, Refusal> {
        let Some(book) = &self.shards else {
            return Ok(Aim::default());
        };
        let names = book.shards_of(fault.machine());
        self.refresh_shards(Some(&names));
        book.aim(fault)
    }

    /// The sets a group of reboots can take below their rule for a while
    /// (none with no shard book).
    pub(crate) fn fault_quorums(&self) -> Vec<Quorum> {
        self.shards
            .as_ref()
            .map_or_else(Vec::new, crate::runner::shard::ShardBook::quorums)
    }

    /// Judge `fault` on the disks as they are now, and apply it to the
    /// engine when the rule allows it.
    pub(crate) fn admit_fault(&self, fault: &Fault) -> Result<(), Refusal> {
        let Some(book) = &self.shards else {
            return Ok(());
        };
        let names = book.shards_of(fault.machine());
        self.refresh_shards(Some(&names));
        book.admit(fault)
    }

    /// Whether the rule allows damage of `owner`'s copy of `shard` now.
    /// `count` counts the answer in the report: a judgement that decides a
    /// fault by itself counts; the weight of a sector does not.
    fn damage_ok(&self, owner: IpAddr, shard: &str, count: bool) -> bool {
        let Some(book) = &self.shards else {
            return true;
        };
        self.refresh_shards(Some(&[shard.to_string()]));
        let fault = Fault::Damage(owner, shard.to_string());
        if count {
            book.judge(&fault).is_ok()
        } else {
            book.check(&fault).is_ok()
        }
    }

    /// The rule for damage on `owner`'s file at `path`, when the file holds
    /// regions inside a shard.
    pub(crate) fn shard_rule(&self, owner: IpAddr, path: &str) -> Option<ShardRule> {
        self.shards.as_ref()?;
        let layout = self.layouts.get(&owner)?;
        let names: BTreeSet<Arc<str>> = layout
            .shard_keys(path)
            .into_iter()
            .map(|(shard, _)| shard)
            .collect();
        if names.is_empty() {
            return None;
        }
        let shards = names
            .into_iter()
            .map(|shard| {
                let allowed = self.damage_ok(owner, &shard, false);
                (shard, allowed)
            })
            .collect();
        Some(ShardRule { shards })
    }

    /// The shards that `bytes` of `owner`'s file at `path` belong to.
    fn shards_in(&self, owner: IpAddr, path: &str, bytes: &Range<u64>) -> BTreeSet<Arc<str>> {
        self.layouts
            .get(&owner)
            .map_or_else(BTreeSet::new, |layout| {
                layout
                    .entries_in(path, bytes)
                    .into_iter()
                    .filter_map(|(_, shard)| shard)
                    .collect()
            })
    }

    /// Whether the rule allows damage to `bytes` of `owner`'s file at
    /// `path`, a fault decided by itself (counted).
    pub(crate) fn damage_allowed(&self, owner: IpAddr, path: &str, bytes: &Range<u64>) -> bool {
        self.machine_damage_ok(owner, true)
            && self
                .shards_in(owner, path, bytes)
                .iter()
                .all(|shard| self.damage_ok(owner, shard, true))
    }

    /// Whether the rule allows a crash to lose the unsynced directory
    /// entries at `paths` on `owner`'s disk: each shard their files publish
    /// takes a damage.
    pub(crate) fn entry_loss_allowed(&self, owner: IpAddr, paths: &[&str]) -> bool {
        if !self.machine_damage_ok(owner, true) {
            return false;
        }
        let Some(layout) = self.layouts.get(&owner) else {
            return true;
        };
        let shards: BTreeSet<Arc<str>> = paths
            .iter()
            .flat_map(|path| layout.shard_keys(path))
            .map(|(shard, _)| shard)
            .collect();
        shards
            .iter()
            .all(|shard| self.damage_ok(owner, shard, true))
    }

    /// Whether the rule allows failing `ip`'s disk: every copy it holds
    /// takes a damage.
    /// A machine whose group takes no reboot never gets the reboot that
    /// replaces a failed disk, so its disk never fails.
    pub(crate) fn disk_failure_allowed(&self, ip: IpAddr) -> bool {
        let Some(book) = &self.shards else {
            return true;
        };
        if !book.allows_kind(ip, crate::engine::Kind::Reboot) {
            return false;
        }
        book.shards_of(ip)
            .iter()
            .all(|shard| self.damage_ok(ip, shard, true))
    }

    /// After a crash of `owner`: mark damaged every sector of a published
    /// region of a shard that the crash did not keep new. The copy stays
    /// damaged until the store rewrites, truncates or stops publishing
    /// those bytes.
    pub(crate) fn mark_torn_copies(
        &mut self,
        owner: IpAddr,
        path: &str,
        report: &crate::storage::faults::FileCrashReport,
    ) {
        let Some(layout) = self.layouts.get(&owner).cloned() else {
            return;
        };
        let torn: Vec<u64> = report
            .resolutions
            .iter()
            .filter(|resolution| {
                resolution.outcome != crate::storage::faults::CrashOutcome::KeptNew
                    && layout
                        .entries(path, resolution.sector)
                        .iter()
                        .any(|(_, shard)| shard.is_some())
            })
            .map(|resolution| resolution.sector)
            .collect();
        if torn.is_empty() {
            return;
        }
        let Some(file) = self
            .path_to_file
            .get(&(owner, path.to_string()))
            .and_then(|file_id| self.files.get_mut(file_id))
        else {
            return;
        };
        for sector in torn {
            file.image.mark_damaged(sector..sector + 1);
        }
        crate::assert_reachable!("fault engine: a crash tore a published copy");
    }
}

#[cfg(test)]
mod tests {
    use std::{net::IpAddr, time::Duration};

    use moonpool_buggify::shard::{Declaration, Keep, replicas};
    use moonpool_core::{LayoutRegion, OpenOptions, StorageFile, StorageProvider};

    use crate::engine::{Fault, Refusal};
    use crate::runner::shard::{GroupConfig, GroupFaults, ShardBook};
    use crate::{SimWorld, StorageConfiguration};

    const A: &str = "10.0.1.1";
    const B: &str = "10.0.1.2";
    const C: &str = "10.0.1.3";

    fn ip(s: &str) -> IpAddr {
        s.parse().expect("test IP")
    }

    /// A world whose crashes lose every unsynced sector, and a book with one
    /// shard `s` on A, B and C that must keep a majority.
    fn world() -> (SimWorld, ShardBook) {
        let mut sim = SimWorld::new();
        sim.set_storage_config(StorageConfiguration {
            clean_crash_probability: 0.0,
            correlated_rollback_probability: 0.0,
            crash_lost_probability: 1.0,
            length_survives_crash_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        let book = ShardBook::new();
        book.add_group(
            "nodes",
            &[ip(A), ip(B), ip(C)],
            &GroupConfig {
                faults: GroupFaults::Dynamic,
                only: None,
            },
        );
        sim.set_shard_book(Some(book.clone()));
        book.declare(
            Some(ip(A)),
            Duration::ZERO,
            Declaration {
                name: "s".to_string(),
                keep: Some(Keep::Majority),
                members: Some(replicas([A, B, C])),
                next: None,
                site: "test:1",
            },
        );
        (sim, book)
    }

    /// On `owner`: a synced file `path` holding a whole copy of shard `s`,
    /// then an unsynced write into it.
    fn dirty_copy(sim: &mut SimWorld, owner: &str, path: &'static str) {
        sim.publish_layout(
            ip(owner),
            &[LayoutRegion {
                path: path.to_string(),
                bytes: 0..4096,
                kind: "copy",
                stripe: None,
                shard: Some("s".to_string()),
            }],
        );
        write_unsynced(sim, owner, path);
    }

    fn write_unsynced(sim: &mut SimWorld, owner: &str, path: &'static str) {
        let provider = sim.storage_provider(ip(owner));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let file = provider
                .open(path, OpenOptions::create_write())
                .await
                .expect("open");
            file.write_at(0, &[1; 4096]).await.expect("write");
            file.sync_all().await.expect("sync");
            provider.sync_dir(".").await.expect("sync dir");
            file.write_at(0, &[2; 512]).await.expect("unsynced write");
        }));
    }

    fn sync(sim: &mut SimWorld, owner: &str, path: &'static str) {
        let provider = sim.storage_provider(ip(owner));
        crate::executor::Executor::new(0).block_on(sim.drive(async move {
            let file = provider
                .open(path, OpenOptions::read_write())
                .await
                .expect("open");
            file.sync_all().await.expect("sync");
        }));
    }

    fn is_rule(verdict: &Result<(), Refusal>) -> bool {
        matches!(verdict, Err(Refusal::Rule { .. }))
    }

    #[test]
    fn a_decided_crash_counts_before_it_lands() {
        let (mut sim, book) = world();
        dirty_copy(&mut sim, A, "copy");
        dirty_copy(&mut sim, B, "copy");
        dirty_copy(&mut sim, C, "copy");
        assert!(
            sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(),
            "one torn copy leaves two"
        );
        assert!(
            is_rule(&sim.admit_fault(&Fault::Reboot(ip(B)))),
            "B's crash, judged with A's decided, would leave one copy"
        );
        sim.simulate_crash_for_process(ip(A), true);
        book.crash_landed(ip(A));
        book.restarted(ip(A));
        assert!(
            is_rule(&sim.admit_fault(&Fault::Reboot(ip(B)))),
            "A's crash tore its copy: the disk shows the damage"
        );
    }

    #[test]
    fn storage_damage_sees_a_decided_crash() {
        let (mut sim, _book) = world();
        dirty_copy(&mut sim, A, "copy");
        dirty_copy(&mut sim, C, "copy");
        sync(&mut sim, C, "copy");
        assert!(sim.admit_fault(&Fault::Reboot(ip(A))).is_ok());
        assert!(
            is_rule(&sim.admit_fault(&Fault::Damage(ip(C), "s".to_string()))),
            "damage on C with A's dirty crash decided would leave one copy"
        );
    }

    #[test]
    fn a_crash_sees_damage_on_another_copy() {
        let (mut sim, _book) = world();
        dirty_copy(&mut sim, A, "copy");
        dirty_copy(&mut sim, B, "copy");
        sync(&mut sim, B, "copy");
        sim.corrupt_process_file_bytes(ip(B), "copy", 0..512)
            .expect("corrupt");
        assert!(
            is_rule(&sim.admit_fault(&Fault::Reboot(ip(A)))),
            "B is damaged: a dirty crash of A would leave one copy"
        );
        sync(&mut sim, A, "copy");
        assert!(
            sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(),
            "a synced copy survives the crash"
        );
    }

    #[test]
    fn a_wiped_copy_keeps_until_a_declaration_lists_it() {
        let (mut sim, book) = world();
        dirty_copy(&mut sim, A, "copy");
        assert!(sim.admit_fault(&Fault::Wipe(ip(B))).is_ok());
        sim.simulate_crash_for_process(ip(B), false);
        book.crash_landed(ip(B));
        book.restarted(ip(B));
        write_unsynced(&mut sim, A, "unrelated");
        assert!(
            is_rule(&sim.admit_fault(&Fault::Reboot(ip(A)))),
            "B holds no copy: a dirty crash of A would leave one"
        );
        book.declare(
            Some(ip(A)),
            Duration::from_secs(1),
            Declaration {
                name: "s".to_string(),
                keep: None,
                members: Some(replicas([A, B, C])),
                next: None,
                site: "test:2",
            },
        );
        assert!(
            sim.admit_fault(&Fault::Reboot(ip(A))).is_ok(),
            "the code lists B's rebuilt copy again"
        );
        sim.simulate_crash_for_process(ip(A), true);
        let reports = sim.take_storage_crash_reports();
        let unrelated = reports
            .iter()
            .find(|report| report.path == "unrelated")
            .expect("a report for the unrelated file");
        assert!(
            unrelated
                .resolutions
                .iter()
                .any(|resolution| resolution.outcome == crate::CrashOutcome::Lost),
            "the unrelated file's unsynced sector rolled back: {unrelated:?}"
        );
    }

    /// Three machines of a `Static(Majority)` group, each with a synced
    /// file and no layout. Damage `B`'s disk out of band when `damage_b`,
    /// then write `A`'s file with every write corrupted. Returns whether
    /// the corruption landed on `A`.
    fn corrupt_a_static_copy(damage_b: bool) -> bool {
        let mut sim = SimWorld::new();
        sim.set_storage_config(StorageConfiguration::fast_local());
        let book = ShardBook::new();
        book.add_group(
            "tb",
            &[ip(A), ip(B), ip(C)],
            &GroupConfig {
                faults: GroupFaults::Static(Keep::Majority),
                only: None,
            },
        );
        sim.set_shard_book(Some(book));
        for node in [A, B, C] {
            write_unsynced(&mut sim, node, "data");
            sync(&mut sim, node, "data");
        }
        if damage_b {
            sim.corrupt_process_file_bytes(ip(B), "data", 0..512)
                .expect("corrupt");
        }
        sim.set_storage_config(StorageConfiguration {
            write_corruption_probability: 1.0,
            ..StorageConfiguration::fast_local()
        });
        drop(sim.take_storage_fault_records());
        write_unsynced(&mut sim, A, "data");
        !sim.take_storage_fault_records().is_empty()
    }

    #[test]
    fn a_static_groups_copy_is_the_whole_disk() {
        assert!(corrupt_a_static_copy(false), "two other copies: it lands");
        assert!(
            !corrupt_a_static_copy(true),
            "B's disk holds damage: A's copy must stay whole"
        );
    }
}
