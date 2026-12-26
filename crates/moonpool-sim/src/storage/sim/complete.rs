//! Operation completion: reads, writes, syncs and set-length, with the faults each one can land.

use std::collections::BTreeSet;
use std::{net::IpAddr, ops::Range};

use super::engine::{StorageActions, StorageCompletion, StorageEngine, misdirected_read_offset};
use super::records::{Hypothesis, Rekey};
use super::shards::Keys;
use super::{
    FileId, HandleId, OperationId,
    state::{PendingStorageOp, StorageState},
};
use crate::storage::keys::Key;
use crate::{
    assert_reachable,
    chaos::fault_events::SimFaultEvent,
    sim::rng::{sim_random, sim_random_range},
    storage::{
        StorageConfiguration, StorageError, StorageFaultKind,
        faults::{SECTOR_SIZE, sector_range, weighted},
    },
};

/// What the disk decided to do with one write.
#[derive(Debug, Clone, Copy)]
enum WriteLanding {
    /// The device refused it; `scripted` when only a harness's target
    /// refused it.
    Eio { scripted: bool },
    /// It was acknowledged and the bytes never reached the disk.
    Phantom,
    /// It landed at this offset — the requested one, or another entirely.
    At(u64),
}

impl StorageEngine {
    pub(super) fn complete_read(
        &mut self,
        pending: &PendingStorageOp,
        actions: &mut StorageActions,
    ) -> Result<StorageCompletion, StorageError> {
        let (owner_ip, path, file_size, config) = self
            .state
            .files
            .get(&pending.file_id)
            .map(|file| {
                (
                    file.owner_ip,
                    file.path.clone(),
                    file.image.size(),
                    self.state.config_for(file.owner_ip).clone(),
                )
            })
            .ok_or(StorageError::InvalidFileHandle {
                handle_id: pending.handle_id,
            })?;
        // The length was clamped to the end of file when the read was
        // submitted, but another handle may have truncated the file while it
        // was in flight. Reconcile with the end of file *now*: the bytes that
        // are gone read as a short read (or EOF), exactly as they would on a
        // real file, never as an error no injected fault explains.
        let len = usize::try_from(file_size.saturating_sub(pending.offset))
            .unwrap_or(usize::MAX)
            .min(pending.len);
        if len < pending.len {
            assert_reachable!("disk: in-flight read shortened by a truncation");
        }
        if len == 0 {
            return Ok(StorageCompletion::Read(Vec::new()));
        }
        let sectors = sector_range(pending.offset, len);

        if let Some(scripted) =
            self.read_meets_eio((pending.file_id, owner_ip, &path), &config, sectors.clone())
        {
            return Err(self.refuse_read_eio(
                (owner_ip, pending.file_id),
                (&path, sectors),
                scripted,
                actions,
            ));
        }

        // Read-time latent corruption: the sector is damaged from now on, and
        // damaged identically on every retry.
        let mut read_faulted = false;
        if config.read_corruption_probability > 0.0 {
            let weigh = self.state.weigher(owner_ip, &path);
            let mut allowed = None;
            for sector in sectors.clone() {
                let roll = sim_random::<f64>();
                let weight = weigh(sector);
                if roll < weighted(config.read_corruption_probability, weight)
                    && allowed
                        .get_or_insert_with(|| {
                            self.state
                                .allowed_sectors(owner_ip, &path, sectors.clone(), None, &one)
                        })
                        .contains(&sector)
                {
                    let size = SECTOR_SIZE as u64;
                    let bytes = sector * size..(sector + 1) * size;
                    let struck = self.state.strike(owner_ip, &path, &[bytes], Keys::Now);
                    self.plant_latent(pending.file_id, sector);
                    self.state.note_strike(pending.file_id, struck);
                    read_faulted = true;
                }
            }
        }
        if read_faulted {
            assert_reachable!("disk fault: read planted latent corruption");
            self.record(
                &path,
                StorageFaultKind::ReadCorruption,
                Some(sectors.clone()),
            );
        }

        let wrong_for_boots =
            self.serve_wrong_for_boots((pending.file_id, owner_ip, &path), &config, sectors);

        let read_offset = self.misdirect_read(
            (pending.file_id, owner_ip, &path),
            &config,
            pending.offset,
            len,
            file_size,
        );
        let misdirected = read_offset != pending.offset;

        let data = self.read_image(pending, read_offset, len)?;

        if wrong_for_boots {
            actions.fault(SimFaultEvent::StorageReadFault {
                ip: owner_ip.to_string(),
                file_id: pending.file_id.0,
                read_kind: "wrong_for_boots".to_owned(),
            });
        }
        let read_kind = match (read_faulted, misdirected) {
            (true, true) => Some("corruption+misdirected"),
            (true, false) => Some("corruption"),
            (false, true) => Some("misdirected"),
            (false, false) => None,
        };
        if let Some(read_kind) = read_kind {
            actions.fault(SimFaultEvent::StorageReadFault {
                ip: owner_ip.to_string(),
                file_id: pending.file_id.0,
                read_kind: read_kind.to_owned(),
            });
        }
        Ok(StorageCompletion::Read(data))
    }

    /// The `len` bytes that the file holds at `served`, for the read
    /// `pending`. A read served from where it asked ends what the program
    /// read wrong there ([`FileState::end_misread`](super::state::FileState::end_misread)).
    fn read_image(
        &mut self,
        pending: &PendingStorageOp,
        served: u64,
        len: usize,
    ) -> Result<Vec<u8>, StorageError> {
        let file =
            self.state
                .files
                .get(&pending.file_id)
                .ok_or(StorageError::InvalidFileHandle {
                    handle_id: pending.handle_id,
                })?;
        let mut data = vec![0; len];
        file.image
            .read(served, &mut data)
            .map_err(|error| StorageError::Io {
                file_id: pending.file_id,
                kind: error.kind(),
                message: error.to_string(),
            })?;
        let bytes = served..served + len as u64;
        if served == pending.offset && file.image.damage_overlaps(bytes.clone()) {
            let owner_ip = file.owner_ip;
            self.state
                .note_wrong_reads(owner_ip, pending.file_id, &bytes);
        }
        let Some(file) = self.state.files.get(&pending.file_id) else {
            return Ok(data);
        };
        // Only a file with such bytes changes: the engine reads a disk again
        // when a file of it changed.
        if served == pending.offset && file.image.has_misread() {
            let keyed = file.image.keys().overlapping(bytes.clone());
            let held: Vec<_> = keyed
                .filter(|(_, key)| self.state.may_hold_lost(file.owner_ip, *key))
                .collect();
            if let Some(file) = self.state.files.get_mut(&pending.file_id) {
                file.end_misread(&bytes, &held);
            }
        }
        let refusals = (self.state.files.get(&pending.file_id))
            .is_some_and(|file| served == pending.offset && file.image.has_refusals());
        if refusals && let Some(file) = self.state.files.get_mut(&pending.file_id) {
            file.image.end_refusals(&bytes);
        }
        Ok(data)
    }

    /// Let the disk serve one of `sectors` wrong from now on, for one to three
    /// boots, and then right again (one draw, and two more when it strikes).
    /// Whether this read shows it. The engine judges it as rot.
    fn serve_wrong_for_boots(
        &mut self,
        (file_id, owner_ip, path): (FileId, IpAddr, &str),
        config: &StorageConfiguration,
        sectors: Range<u64>,
    ) -> bool {
        if config.wrong_read_probability <= 0.0
            || sim_random::<f64>() >= config.wrong_read_probability
        {
            return false;
        }
        let sector = sim_random_range(sectors);
        let boots = sim_random_range(1..4);
        let size = SECTOR_SIZE as u64;
        let durable_end = self
            .state
            .files
            .get(&file_id)
            .map_or(0, |file| file.image.durable_size());
        let bytes = sector * size..((sector + 1) * size).min(durable_end);
        let served = !bytes.is_empty()
            && self.state.weight_range(owner_ip, path, sector..sector + 1) > 0.0
            && self.shard_damage_allowed(owner_ip, path, bytes.clone())
            && self.corrupt_reads(owner_ip, path, bytes, boots).is_ok();
        if served {
            assert_reachable!("disk fault: a sector reads wrong for some boots");
            self.record(path, StorageFaultKind::WrongRead, Some(sector..sector + 1));
        }
        // Under an unsynced write the read is still right: the cache serves it.
        let cached = (self.state.files.get(&file_id)).is_some_and(|f| f.image.is_dirty(sector));
        served && !cached
    }

    /// The offset a `len`-byte read at `offset` is served from: `offset`,
    /// or another one when the read is misdirected.
    ///
    /// The draw is gated by the configured rate alone, so the weights only
    /// grant immunity, as for a misdirected write: an immune sector is
    /// neither read from elsewhere nor served to another read.
    ///
    /// The engine judges the read as damage of the bytes asked for, and
    /// counts the verdict: nothing else judges this fault. The disk keeps
    /// its bytes, but the program acts on what it read: a store that
    /// repairs nothing (`shard!(.., repairs = false)`) refuses its copy for
    /// good when no other location of a record is left, and a store that
    /// repairs damage may hold the record lost in memory until it fetches it
    /// again (a journal node marks the slot faulty). So the records asked for
    /// stay marked damaged until the code writes them again or its boot ends,
    /// and the engine keeps counting what the read cost. The next boot reads
    /// them right, and has no reason to write them. A store that repairs
    /// nothing and still has its copy went on with another location, so there
    /// a right read ends the mark too. When the read cost such a store its
    /// whole copy, the marks on all the locations of the record that it read
    /// wrong outlive the boot: they stand for the refusal, not for what the
    /// program remembers. They end when a later boot reads the bytes right.
    /// Bytes of a file of no store (the manifest of a machine) strike the
    /// machine ([`FileState::misread`](super::state::FileState::misread)) only
    /// until the program reads them right or its boot ends: a program that
    /// reads its manifest once more goes on with the right one, and never
    /// writes it.
    /// This holds also on a machine that no shard names now: its store
    /// reads its records before a declaration takes the machine in.
    fn misdirect_read(
        &mut self,
        (file_id, owner_ip, path): (FileId, IpAddr, &str),
        config: &StorageConfiguration,
        offset: u64,
        len: usize,
        file_size: u64,
    ) -> u64 {
        let served = misdirected_read_offset(config, offset, len, file_size);
        if served == offset
            || self
                .state
                .weight_range(owner_ip, path, sector_range(offset, len))
                <= 0.0
            || self
                .state
                .weight_range(owner_ip, path, sector_range(served, len))
                <= 0.0
        {
            return offset;
        }
        let asked = offset..offset + len as u64;
        let fault = Hypothesis::damage(path, asked.clone());
        if !self.state.fault_allowed(owner_ip, &fault, true) {
            return offset;
        }
        assert_reachable!("disk fault: read served from the wrong offset");
        let unrepaired = self.state.loses_unrepaired_copy(owner_ip, &fault);
        let ranges = std::slice::from_ref(&asked);
        let struck = self.state.strike(owner_ip, path, ranges, Keys::Now);
        if let Some(file) = self.state.files.get_mut(&file_id) {
            let holds_records = file
                .image
                .keys()
                .overlapping(asked.clone())
                .next()
                .is_some();
            if unrepaired && !struck.is_empty() && !holds_records {
                file.image.mark_misread(asked);
                file.misread.extend(struck);
                self.state.struck_files.insert(file_id);
                assert_reachable!("disk fault: a misdirected read struck a file of no store");
            } else if unrepaired {
                let records: Vec<_> = file.image.keys().overlapping(asked.clone()).collect();
                file.image.mark_refused(asked);
                self.state.note_strike(file_id, struck);
                self.state.refuse_misread(owner_ip, &records);
                assert_reachable!(
                    "disk fault: a misdirected read cost a copy that repairs nothing"
                );
            } else {
                let records: Vec<_> = file.image.keys().overlapping(asked.clone()).collect();
                if !records.is_empty() {
                    assert_reachable!("disk fault: a misdirected read left its records damaged");
                }
                for (bytes, _) in &records {
                    let read = bytes.start.max(asked.start)..bytes.end.min(asked.end);
                    file.image.mark_misread(read);
                }
                self.state.refuse_again(owner_ip, records);
            }
        }
        self.record(
            path,
            StorageFaultKind::MisdirectedRead,
            Some(sector_range(served, len)),
        );
        served
    }

    /// Where one write actually lands, once the disk has had its say.
    pub(super) fn complete_write(
        &mut self,
        operation_id: OperationId,
        pending: PendingStorageOp,
        actions: &mut StorageActions,
    ) -> Result<StorageCompletion, StorageError> {
        let detached = pending.is_detached();
        let Some(data) = pending.data else {
            return Err(StorageError::InvalidOperationData { operation_id });
        };
        let Some(file) = self.state.files.get(&pending.file_id) else {
            return Err(StorageError::InvalidFileHandle {
                handle_id: pending.handle_id,
            });
        };
        let (owner_ip, path) = (file.owner_ip, file.path.clone());
        let file_size = file.image.size();
        let config = self.state.config_for(owner_ip).clone();
        let offset = pending.offset;
        // A full disk refuses growth before the disk has any other say, so a
        // disk with room draws exactly what it drew before (see
        // `storage::capacity`).
        self.require_room_for_write(
            (owner_ip, pending.file_id),
            &path,
            (offset, data.len()),
            detached,
            actions,
        )?;

        // A fault is priced with the keys that the bytes take now.
        let keys = self.state.keys_at_landing(pending.file_id, &pending.keys);
        let landing = self.decide_write_landing(
            pending.file_id,
            (offset, data.len(), file_size),
            &keys,
            &config,
        );
        let mut fault_kind = None;
        let mut struck =
            self.strike_of_write((owner_ip, &path), &landing, (offset, data.len()), &keys);
        match landing {
            WriteLanding::Eio { scripted } => {
                let sectors = sector_range(offset, data.len());
                return Err(self.refuse_eio(
                    (owner_ip, pending.file_id),
                    (&path, sectors),
                    scripted,
                    actions,
                ));
            }
            WriteLanding::Phantom => {
                self.swallow_write(pending.file_id, &path, offset, &data);
                fault_kind = Some("phantom");
            }
            WriteLanding::At(landed_at) => {
                if landed_at != offset {
                    self.record(
                        &path,
                        StorageFaultKind::MisdirectedWrite,
                        Some(sector_range(landed_at, data.len())),
                    );
                    fault_kind = Some("misdirected");
                }
                let ids = (pending.file_id, pending.handle_id);
                self.land_write(ids, landed_at, offset, &data, pending.rest)?;
                let corrupted = self.plant_write_corruption(
                    pending.file_id,
                    (&path, &keys),
                    (landed_at, offset),
                    data.len(),
                    &config,
                );
                if !corrupted.is_empty() {
                    self.record(
                        &path,
                        StorageFaultKind::WriteCorruption,
                        Some(sector_range(landed_at, data.len())),
                    );
                    fault_kind = Some(if fault_kind == Some("misdirected") {
                        "corruption+misdirected"
                    } else {
                        // Each sector had its own price, and the fault
                        // can spare one. Old damage there is no strike.
                        struck.retain(|sector| corrupted.contains(sector));
                        "corruption"
                    });
                }
            }
        }

        // Where the code meant the bytes to go, whatever the disk did: the
        // damage marks say when they did not get there.
        let asked = offset..pending.asked_end;
        let moved = (&asked, data.len());
        self.state.settle_durable_cut(pending.file_id);
        self.land_keys(pending.file_id, moved, &pending.keys, &keys);
        if self.is_partly_durable(pending.file_id, offset, data.len()) {
            // The disk lost the write or put it elsewhere, and no crash takes
            // the keys that it brought.
            self.state.settle_given_away(pending.file_id);
        }
        if fault_kind.is_some() {
            self.state.note_strike(pending.file_id, struck);
        }
        self.fail_writeback((owner_ip, pending.file_id), &path, &config, actions);
        if let Some(write_kind) = fault_kind {
            actions.fault(SimFaultEvent::StorageWriteFault {
                ip: owner_ip.to_string(),
                file_id: pending.file_id.0,
                write_kind: write_kind.to_string(),
            });
        }
        Ok(StorageCompletion::Write { len: data.len() })
    }

    /// Whether some sector of the `len` bytes at `offset` holds no unsynced
    /// write.
    fn is_partly_durable(&self, file_id: FileId, offset: u64, len: usize) -> bool {
        let image = self.state.files.get(&file_id).map(|file| &file.image);
        image.is_some_and(|image| sector_range(offset, len).any(|sector| !image.is_dirty(sector)))
    }

    /// What a fault on a write of `len` bytes at `offset` can strike: the
    /// disk before the write, with the keys that the write brings.
    fn strike_of_write(
        &mut self,
        (owner_ip, path): (IpAddr, &str),
        landing: &WriteLanding,
        (offset, len): (u64, usize),
        keys: &[(Range<u64>, Key)],
    ) -> BTreeSet<u64> {
        let landed_at = match landing {
            WriteLanding::At(landed_at) => *landed_at,
            _ => offset,
        };
        let ranges = [offset, landed_at].map(|start| start..start.saturating_add(len as u64));
        let rekey = Rekey {
            path: path.to_string(),
            bytes: ranges[0].clone(),
            keys: keys.to_vec(),
        };
        self.state
            .strike(owner_ip, path, &ranges, Keys::Written(&rekey))
    }

    /// Land a phantom write: the program hears that `data` is at `offset`,
    /// and the disk never put it there.
    fn swallow_write(&mut self, file_id: FileId, path: &str, offset: u64, data: &[u8]) {
        // Acknowledged, never applied: the bytes never reach the disk
        // and a reader keeps seeing the old contents. A write past
        // the end still moves the end (the length is metadata the
        // program was told about): the new bytes read as the fill,
        // damaged like the rest, so the loss stays visible.
        let end = offset.saturating_add(data.len() as u64);
        if let Some(file) = self.state.files.get_mut(&file_id)
            && file.image.size() < end
        {
            file.image.set_len(end);
        }
        self.record(
            path,
            StorageFaultKind::PhantomWrite,
            Some(sector_range(offset, data.len())),
        );
        self.mark_missed(file_id, offset, data);
    }

    /// Decide what the disk does with one write: refuse it, swallow it, or
    /// land it — here, or somewhere else entirely.
    ///
    /// Every roll happens before the sector weight is consulted, so a
    /// weight of zero never shifts the random stream.
    fn decide_write_landing(
        &mut self,
        file_id: FileId,
        (offset, len, file_size): (u64, usize, u64),
        keys: &[(Range<u64>, Key)],
        config: &StorageConfiguration,
    ) -> WriteLanding {
        let sectors = sector_range(offset, len);
        let eio_roll = sim_random::<f64>();
        let (targeted, path, owner) = self.state.files.get(&file_id).map_or_else(
            || (false, String::new(), None),
            |file| {
                (
                    file.image.write_fails(sectors.clone()),
                    file.path.clone(),
                    Some(file.owner_ip),
                )
            },
        );
        let path = path.as_str();
        let weigh_range = |state: &StorageState, sectors: Range<u64>| match owner {
            Some(owner) => state.weight_range(owner, path, sectors),
            None => 1.0,
        };
        let range_weight = weigh_range(&self.state, sectors.clone());
        // What the write's bytes would hold once it lands: the fault engine
        // prices a fault that strikes them with the write's own keys.
        let end = offset.saturating_add(len as u64);
        let rekey = Some(Rekey {
            path: path.to_string(),
            bytes: offset..end,
            keys: keys.to_vec(),
        });
        // A phantom or misdirected write is priced by the bytes it marks:
        // the ones it missed, and the ones it clobbered.
        let allowed = |state: &StorageState, extra: Option<Range<u64>>| match owner {
            Some(owner) => state.fault_allowed(
                owner,
                &Hypothesis {
                    damage: std::iter::once(offset..end)
                        .chain(extra)
                        .map(|bytes| (path.to_string(), bytes))
                        .collect(),
                    lost: Vec::new(),
                    rekey: rekey.clone(),
                    ..Hypothesis::default()
                },
                true,
            ),
            None => true,
        };
        // A failed write lands nothing: it costs only the crash the program
        // may answer it with, judged with the machine's dirty state now.
        let random_eio = config.write_eio_probability > 0.0
            && eio_roll < weighted(config.write_eio_probability, range_weight)
            && owner.is_none_or(|owner| self.state.crash_error_allowed(owner));
        if targeted || random_eio {
            assert_reachable!("disk fault: write failed with EIO");
            return WriteLanding::Eio {
                scripted: !random_eio,
            };
        }

        let phantom_roll = sim_random::<f64>();
        let misdirect_roll = sim_random::<f64>();
        if config.phantom_write_probability > 0.0
            && phantom_roll < weighted(config.phantom_write_probability, range_weight)
            && allowed(&self.state, None)
        {
            assert_reachable!("disk fault: phantom write dropped");
            return WriteLanding::Phantom;
        }

        if config.misdirect_write_probability > 0.0
            && misdirect_roll < config.misdirect_write_probability
        {
            let max_offset = file_size.saturating_sub(len as u64);
            // Every offset a `len`-byte write fits at, `max_offset` included
            // (the misdirected-read path draws the same range).
            let mistaken = if max_offset > 0 {
                sim_random_range(0..max_offset + 1)
            } else {
                0
            };
            let mistaken_sectors = sector_range(mistaken, len);
            // A misdirection's draw is gated by the configured rate alone,
            // so the focus only grants immunity here, never extra hits.
            if mistaken != offset
                && range_weight > 0.0
                && weigh_range(&self.state, mistaken_sectors) > 0.0
                && allowed(&self.state, Some(mistaken..mistaken + len as u64))
            {
                assert_reachable!("disk fault: misdirected write landed elsewhere");
                return WriteLanding::At(mistaken);
            }
        }
        WriteLanding::At(offset)
    }

    /// Roll write-time latent corruption over the sectors a write touched.
    /// Returns whether any sector was damaged.
    fn plant_write_corruption(
        &mut self,
        file_id: FileId,
        (path, keys): (&str, &[(Range<u64>, Key)]),
        (landed_at, meant): (u64, u64),
        len: usize,
        config: &StorageConfiguration,
    ) -> BTreeSet<u64> {
        if config.write_corruption_probability <= 0.0 {
            return BTreeSet::new();
        }
        let owner = self.state.files.get(&file_id).map(|file| file.owner_ip);
        let mut corrupted = BTreeSet::new();
        let weigh = owner.map(|owner| self.state.weigher(owner, path));
        // The keys land after the corruption: price it with the bytes the
        // write meant to give them.
        let rekey = Rekey {
            path: path.to_string(),
            bytes: meant..meant.saturating_add(len as u64),
            keys: keys.to_vec(),
        };
        let mut allowed = None;
        for sector in sector_range(landed_at, len) {
            let roll = sim_random::<f64>();
            let weight = weigh.as_ref().map_or(0.0, |weigh| weigh(sector));
            if roll < weighted(config.write_corruption_probability, weight)
                && owner.is_some_and(|owner| {
                    allowed
                        .get_or_insert_with(|| {
                            self.state.allowed_sectors(
                                owner,
                                path,
                                sector_range(landed_at, len),
                                Some(&rekey),
                                &one,
                            )
                        })
                        .contains(&sector)
                })
            {
                self.plant_latent(file_id, sector);
                corrupted.insert(sector);
            }
        }
        if !corrupted.is_empty() {
            assert_reachable!("disk fault: write planted latent corruption");
        }
        corrupted
    }

    pub(super) fn complete_sync(
        &mut self,
        pending: &PendingStorageOp,
        actions: &mut StorageActions,
    ) -> Result<(), StorageError> {
        let Some((owner_ip, path)) = self
            .state
            .files
            .get(&pending.file_id)
            .map(|file| (file.owner_ip, file.path.clone()))
        else {
            return Err(StorageError::InvalidFileHandle {
                handle_id: pending.handle_id,
            });
        };
        let config = self.state.config_for(owner_ip).clone();
        // The coin is drawn first, so immunity never shifts the stream. A
        // failed sync is an error the program may answer with a crash of
        // its own: the engine judges that crash, with the machine's dirty
        // state now (immunity included).
        if config.sync_failure_probability > 0.0
            && sim_random::<f64>() < config.sync_failure_probability
            && self.state.crash_error_allowed(owner_ip)
        {
            assert_reachable!("disk fault: sync failed");
            self.record(&path, StorageFaultKind::SyncFailure, None);
            actions.fault(SimFaultEvent::StorageSyncFault {
                ip: owner_ip.to_string(),
                file_id: pending.file_id.0,
            });
            return Err(StorageError::Os {
                file_id: pending.file_id,
                code: crate::storage::error::EIO,
                message: "sync failed (simulated I/O error)".to_string(),
            });
        }

        // A lying sync reports a sector durable while leaving it volatile;
        // the crash oracle later reports what that lie cost.
        self.state.barrier_violation_armed |= config.barrier_violation_probability > 0.0;
        let weigh = self.state.weigher(owner_ip, &path);
        let Some(file) = self.state.files.get_mut(&pending.file_id) else {
            return Err(StorageError::InvalidFileHandle {
                handle_id: pending.handle_id,
            });
        };
        // A sync flushes what it can even when it reports a writeback error.
        if let Some(point) = &pending.sync_point {
            file.image.sync(point, &config, &weigh);
        }
        self.state.settle_given_away(pending.file_id);
        self.state.settle_short_writes(pending.file_id);
        self.state.settle_strikes(owner_ip);
        let Some(file) = self.state.files.get_mut(&pending.file_id) else {
            return Ok(());
        };
        let reporting = config.writeback_error_reporting;
        let reported = self
            .state
            .handles
            .get_mut(&pending.handle_id)
            .is_some_and(|handle| {
                file.writeback
                    .report(&mut handle.seen_writeback_errors, reporting)
            });
        if reported {
            assert_reachable!("disk fault: sync reported a writeback error");
            self.record(&path, StorageFaultKind::SyncFailure, None);
            return Err(StorageError::Os {
                file_id: pending.file_id,
                code: crate::storage::error::EIO,
                message: "sync failed: writeback error (simulated)".to_string(),
            });
        }
        self.state.clip_units(pending.file_id);
        self.state.end_fenced_cuts(owner_ip);
        self.state.end_fenced_units(owner_ip);
        Ok(())
    }

    pub(super) fn complete_set_len(
        &mut self,
        pending: &PendingStorageOp,
        new_len: u64,
    ) -> Result<(), StorageError> {
        // A growth is a hole: it needs no space and cannot fail for space,
        // as `ftruncate` on Linux. A later write into the hole can.
        let Some(file) = self.state.files.get_mut(&pending.file_id) else {
            return Err(StorageError::InvalidFileHandle {
                handle_id: pending.handle_id,
            });
        };
        let mut gone = file.image.keys_past(new_len);
        if new_len < file.image.size() {
            gone.extend(file.image.take_holes_past(new_len));
        }
        file.image.set_len(new_len);
        self.state.records.give_away(pending.file_id, gone);
        self.state.settle_durable_cut(pending.file_id);
        Ok(())
    }

    /// Reserve disk space for `[0, len)` of the file (`fallocate`), growing
    /// it first when it is shorter. `ENOSPC` when the sectors that have no
    /// space yet do not fit; then nothing changes.
    pub(super) fn complete_allocate(
        &mut self,
        pending: &PendingStorageOp,
        len: u64,
        actions: &mut StorageActions,
    ) -> Result<(), StorageError> {
        let file_id = pending.file_id;
        let Some((path, needed)) = self
            .state
            .files
            .get(&file_id)
            .map(|file| (file.path.clone(), file.image.space_needed_to_allocate(len)))
        else {
            return Err(StorageError::InvalidFileHandle {
                handle_id: pending.handle_id,
            });
        };
        if self.meets_full_disk(pending.owner_ip, needed, pending.is_detached()) {
            let sectors = 0..len.div_ceil(SECTOR_SIZE as u64);
            return Err(self.refuse_full((pending.owner_ip, file_id), &path, sectors, actions));
        }
        if let Some(file) = self.state.files.get_mut(&file_id) {
            file.image.allocate(len);
        }
        self.state.settle_durable_cut(file_id);
        Ok(())
    }

    /// Whether a read of `sectors` fails with `EIO`.
    fn read_meets_eio(
        &mut self,
        (file_id, owner_ip, path): (FileId, IpAddr, &str),
        config: &StorageConfiguration,
        sectors: Range<u64>,
    ) -> Option<bool> {
        // Answers whether the read fails with EIO, and if so whether only a
        // harness's target failed it (`Some(true)`).
        //
        // EIO: a targeted injection or a latent sector error fires
        // unconditionally; the random family is rolled first, then gated by
        // the sector weight, so a weight of zero never shifts the stream.
        //
        // A random hit is a latent sector error, not a passing refusal: the
        // drive has already retried the sector for seconds and the kernel
        // its own transport errors before an `EIO` reaches the caller, and
        // what is left is a sector the medium cannot read. It stays so,
        // across retries and restarts, until a write lands on it (the drive
        // remaps it). Bairavasundaram et al., SIGMETRICS'07; TigerBeetle's
        // simulated read faults stay until the sector is written, too. So
        // the sector is damaged durable bytes, and counts as such.
        //
        // The planted sector comes from the same roll, so a hit draws
        // nothing more. The error costs every read of the 4 KiB page that
        // holds the sector ([`failure_unit`]): the page cache reads whole
        // pages, and a direct read whole logical blocks, so no read the
        // program can make reaches the bytes beside the bad sector. The
        // whole page is unreadable and damaged, and weighed as such. A page
        // the cache holds dirty is read from memory, never from the medium:
        // it is not planted, and the read does not fail.
        let eio_roll = sim_random::<f64>();
        let (targeted, latent, file_sectors) =
            self.state
                .files
                .get(&file_id)
                .map_or((false, false, 0), |file| {
                    (
                        file.image.read_fails(sectors.clone()),
                        file.image.unreadable_in(sectors.clone()),
                        file.image.sectors(),
                    )
                });
        let threshold = if config.read_eio_probability > 0.0 {
            let pages = failure_unit(sectors.start, file_sectors).start
                ..failure_unit(sectors.end.saturating_sub(1), file_sectors).end;
            weighted(
                config.read_eio_probability,
                self.state.weight_range(owner_ip, path, pages),
            )
        } else {
            0.0
        };
        let planted = (eio_roll < threshold)
            .then(|| failure_unit(planted_sector(&sectors, eio_roll / threshold), file_sectors))
            .filter(|page| {
                self.state
                    .files
                    .get(&file_id)
                    .is_some_and(|file| !page.clone().any(|sector| file.image.is_dirty(sector)))
            })
            .filter(|page| {
                // An unreadable page costs every record with a byte in it.
                let size = SECTOR_SIZE as u64;
                let bytes = page.start * size..page.end * size;
                let fault = Hypothesis {
                    unreadable: vec![(path.to_string(), bytes.clone())],
                    ..Hypothesis::damage(path, bytes)
                };
                // The program may answer the error with a crash of its own.
                self.state.fault_allowed(owner_ip, &fault, false)
                    && self.state.crash_error_allowed(owner_ip)
            });
        let random_hit = planted.is_some();
        if let Some(page) = planted {
            let size = SECTOR_SIZE as u64;
            let bytes = page.start * size..page.end * size;
            let struck = self.state.strike(owner_ip, path, &[bytes], Keys::Now);
            if let Some(file) = self.state.files.get_mut(&file_id) {
                for sector in page.clone() {
                    file.image.make_unreadable(sector);
                }
            }
            self.mark_damaged(file_id, page);
            self.state.note_strike(file_id, struck);
        }
        if latent && !targeted && !random_hit {
            assert_reachable!("disk fault: a latent sector error failed a read again");
        }
        // Only a harness's target refused it: a scripted fault.
        (targeted || latent || random_hit).then_some(targeted && !latent && !random_hit)
    }

    /// Fail a read with an `EIO`: a harness's target (`scripted`), a latent
    /// sector error or the random family.
    fn refuse_read_eio(
        &mut self,
        (owner_ip, file_id): (IpAddr, FileId),
        (path, sectors): (&str, Range<u64>),
        scripted: bool,
        actions: &mut StorageActions,
    ) -> StorageError {
        assert_reachable!("disk fault: read failed with EIO");
        let size = SECTOR_SIZE as u64;
        let bytes = sectors.start * size..sectors.end * size;
        self.state.note_wrong_reads(owner_ip, file_id, &bytes);
        self.record(path, StorageFaultKind::EioRead, Some(sectors));
        let event = SimFaultEvent::StorageReadFault {
            ip: owner_ip.to_string(),
            file_id: file_id.0,
            read_kind: "eio".to_owned(),
        };
        if scripted {
            actions.scripted_fault(event);
        } else {
            actions.fault(event);
        }
        StorageError::Os {
            file_id,
            code: crate::storage::error::EIO,
            message: "read failed (simulated I/O error)".to_string(),
        }
    }

    /// Fail a write with an injected `EIO`: nothing landed.
    fn refuse_eio(
        &mut self,
        (owner_ip, file_id): (IpAddr, FileId),
        (path, sectors): (&str, Range<u64>),
        scripted: bool,
        actions: &mut StorageActions,
    ) -> StorageError {
        self.record(path, StorageFaultKind::EioWrite, Some(sectors));
        let event = SimFaultEvent::StorageWriteFault {
            ip: owner_ip.to_string(),
            file_id: file_id.0,
            write_kind: "eio".to_string(),
        };
        if scripted {
            actions.scripted_fault(event);
        } else {
            actions.fault(event);
        }
        StorageError::Os {
            file_id,
            code: crate::storage::error::EIO,
            message: "write failed (simulated I/O error)".to_string(),
        }
    }

    /// `ENOSPC` when the sectors of a write that have no space yet (holes,
    /// and sectors past the end) do not fit on the disk
    /// ([`Self::meets_full_disk`]).
    fn require_room_for_write(
        &mut self,
        (owner_ip, file_id): (IpAddr, FileId),
        path: &str,
        (offset, len): (u64, usize),
        detached: bool,
        actions: &mut StorageActions,
    ) -> Result<(), StorageError> {
        let growth = self
            .state
            .files
            .get(&file_id)
            .map_or(0, |file| file.image.space_needed_for_write(offset, len));
        if !self.meets_full_disk(owner_ip, growth, detached) {
            return Ok(());
        }
        let sectors = sector_range(offset, len);
        Err(self.refuse_full((owner_ip, file_id), path, sectors, actions))
    }

    /// Refuse a write or an `allocate` that needs more space than the disk
    /// has: `ENOSPC`, nothing landed. `sectors` are the ones the
    /// operation would have written or grown into.
    pub(super) fn refuse_full(
        &mut self,
        (owner_ip, file_id): (IpAddr, FileId),
        path: &str,
        sectors: Range<u64>,
        actions: &mut StorageActions,
    ) -> StorageError {
        assert_reachable!("disk: a write found the disk full");
        self.record(path, StorageFaultKind::DiskFull, Some(sectors));
        actions.fault(SimFaultEvent::StorageWriteFault {
            ip: owner_ip.to_string(),
            file_id: file_id.0,
            write_kind: crate::chaos::fault_events::WRITE_FULL.to_string(),
        });
        StorageError::Os {
            file_id,
            code: crate::storage::error::ENOSPC,
            message: "no space left on device (simulated disk full)".to_string(),
        }
    }

    /// Roll a failed background writeback after a write (fsyncgate): the
    /// file's dirty sectors become clean but not durable, and the error waits
    /// for the handles [`WritebackErrorReporting`] names.
    ///
    /// [`WritebackErrorReporting`]: crate::storage::WritebackErrorReporting
    fn fail_writeback(
        &mut self,
        (owner_ip, file_id): (IpAddr, FileId),
        path: &str,
        config: &StorageConfiguration,
        actions: &mut StorageActions,
    ) {
        if config.writeback_error_probability <= 0.0 {
            return;
        }
        let immune = self.state.immune(owner_ip);
        let Some(file) = self.state.files.get_mut(&file_id) else {
            return;
        };
        if !file.image.has_flushable() || sim_random::<f64>() >= config.writeback_error_probability
        {
            return;
        }
        let revert = sim_random::<f64>() < config.writeback_error_revert_probability;
        // Both coins are drawn first, so immunity never shifts the stream.
        if immune {
            assert_reachable!("storage immunity: a failed writeback is refused");
            return;
        }
        // The fault engine: a failed writeback loses the unsynced bytes as
        // a crash does, a damage of what those bytes hold. It lands only
        // when the rule allows it.
        let size = SECTOR_SIZE as u64;
        let lost = Hypothesis {
            damage: file
                .image
                .dirty_sectors()
                .into_iter()
                .map(|sector| (path.to_string(), sector * size..(sector + 1) * size))
                .collect(),
            // A revert drops the new bytes and their keys from the cache.
            durable: revert,
            ..Hypothesis::default()
        };
        // A revert drops only the sectors the durable file holds whole: a
        // sector past the durable end keeps its write and its keys, damaged
        // (`FileImage::fail_writeback`). Such a record is damaged, not gone,
        // so a revert is priced both ways.
        let kept = revert.then(|| Hypothesis {
            durable: false,
            ..lost.clone()
        });
        // The next sync reports the error: the program may answer it with a
        // crash of its own, judged now as for a failed sync.
        if !self.state.fault_allowed(owner_ip, &lost, true)
            || kept.is_some_and(|kept| !self.state.fault_allowed(owner_ip, &kept, true))
            || !self.state.crash_error_allowed(owner_ip)
        {
            assert_reachable!("fault engine: a failed writeback is refused");
            return;
        }
        let weigh = self.state.weigher(owner_ip, path);
        // A revert takes the keys of the write back: the price read the disk
        // with them.
        let ranges: Vec<Range<u64>> = lost.damage.into_iter().map(|(_, bytes)| bytes).collect();
        let mut struck = self.state.strike(owner_ip, path, &ranges, Keys::Now);
        let Some(file) = self.state.files.get_mut(&file_id) else {
            return;
        };
        let before = file.image.keys().clone();
        let rolled_back: Vec<(u64, Vec<Range<u64>>)> = if revert {
            let dirty = file.image.dirty_sectors().into_iter();
            dirty
                .map(|sector| (sector, file.image.rolled_back_in(sector)))
                .collect()
        } else {
            Vec::new()
        };
        let whole: BTreeSet<u64> = if revert {
            let dirty = file.image.dirty_sectors().into_iter();
            dirty
                .filter(|sector| file.image.loses_the_whole(*sector, true))
                .collect()
        } else {
            BTreeSet::new()
        };
        let sectors = file.image.fail_writeback(revert, &weigh);
        if revert {
            mark_reverted(&mut file.image, &sectors, &whole, rolled_back);
        }
        file.writeback.count += 1;
        if revert {
            // A stranded sector still holds the new bytes.
            let taken = self.state.files.get(&file_id).map(|file| {
                let reverted = sectors.iter().filter(|at| !file.image.is_dirty(**at));
                reverted.copied().collect()
            });
            (self.state).take_back_writes(file_id, &taken.unwrap_or_default());
        }
        // A write of the bytes that the device held is durable.
        self.state.settle_given_away(file_id);
        if revert {
            // The file can be in no store without the keys it lost.
            struck.extend(self.state.struck_by(owner_ip, path, &ranges, Keys::Now));
        }
        self.state.note_strike(file_id, struck);
        self.state.note_taken_from(owner_ip, file_id, &before);
        if sectors.is_empty() {
            // Every write put the bytes the device held: only the error is
            // left.
        } else if revert {
            assert_reachable!("disk fault: failed writeback reverted the cache");
        } else {
            assert_reachable!("disk fault: failed writeback kept the new bytes in cache");
        }
        let range = sectors.first().zip(sectors.last()).map(|(s, e)| *s..*e + 1);
        self.record(path, StorageFaultKind::WritebackError, range);
        actions.fault(SimFaultEvent::StorageWriteFault {
            ip: owner_ip.to_string(),
            file_id: file_id.0,
            write_kind: "writeback".to_string(),
        });
    }

    /// Land a write at `landed_at` (where the disk put it, `offset` being
    /// where it was aimed), keeping the damage marks a rolling replicated
    /// fault pattern reads.
    fn land_write(
        &mut self,
        (file_id, handle_id): (FileId, HandleId),
        landed_at: u64,
        offset: u64,
        data: &[u8],
        rest: Vec<Range<u64>>,
    ) -> Result<(), StorageError> {
        let Some(file) = self.state.files.get_mut(&file_id) else {
            return Err(StorageError::InvalidFileHandle { handle_id });
        };
        file.image.write(landed_at, data);
        if landed_at == offset {
            self.state.note_landed(file_id, (offset, data.len()), rest);
            return Ok(());
        }
        // A write past the end still moves the end, as a phantom write
        // does (the length is metadata the program was told about): the
        // bytes it missed read as the fill, damaged like the rest. Else
        // the record the write was meant to hold has no byte to carry
        // its key, and its loss leaves no mark.
        let end = offset.saturating_add(data.len() as u64);
        if file.image.size() < end {
            file.image.set_len(end);
        }
        // Both the bytes it clobbered and the ones it missed.
        let landed_end = landed_at.saturating_add(data.len() as u64);
        self.mark_damaged_bytes(file_id, landed_at..landed_end);
        self.mark_missed(file_id, offset, data);
        Ok(())
    }

    /// The disk never put `data` at `offset`: mark the bytes there that are
    /// now wrong ([`FileImage::missed_by`]).
    ///
    /// [`FileImage::missed_by`]: crate::storage::image::FileImage::missed_by
    fn mark_missed(&mut self, file_id: FileId, offset: u64, data: &[u8]) {
        if let Some(file) = self.state.files.get_mut(&file_id) {
            for bytes in file.image.missed_by(offset, data) {
                file.image.mark_damaged_bytes(bytes);
            }
        }
    }
}

/// What one latent sector error costs a read: the sectors of the 4 KiB page
/// that holds `sector`, within a file of `file_sectors` sectors. The page
/// cache reads a file in whole pages and a direct read moves whole logical
/// blocks (4 KiB on today's disks, and the sector of the `TigerBeetle` simulator), so no
/// read a program makes gets the other sectors of the page either.
fn failure_unit(sector: u64, file_sectors: u64) -> Range<u64> {
    const PAGE_SECTORS: u64 = 4096 / SECTOR_SIZE as u64;
    let start = sector / PAGE_SECTORS * PAGE_SECTORS;
    start..(start + PAGE_SECTORS).min(file_sectors.max(sector + 1))
}

/// The sector of `sectors` whose page a hit plants unreadable, from where
/// the hit fell under its threshold (`fraction`, in `0..1`): no extra draw,
/// so a weight of zero that blocks a hit never shifts the random stream.
fn planted_sector(sectors: &Range<u64>, fraction: f64) -> u64 {
    let len = sectors.end - sectors.start;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "a fraction in 0..1 of a sector count, floored and clamped"
    )]
    let at = ((fraction * len as f64) as u64).min(len.saturating_sub(1));
    sectors.start + at
}

/// A fault on one sector costs that sector.
fn one(sector: u64) -> Range<u64> {
    sector..sector + 1
}

/// A failed writeback took `sectors` back, those in `whole` with all that they
/// held, the other ones with the bytes `rolled_back`: mark what is gone.
fn mark_reverted(
    image: &mut crate::storage::image::FileImage,
    sectors: &[u64],
    whole: &BTreeSet<u64>,
    rolled_back: Vec<(u64, Vec<Range<u64>>)>,
) {
    // The bytes are gone from the cache: the disk shows the copy
    // damaged until the store writes them again. A sector that is
    // still dirty was not reverted: it holds the new bytes, stranded,
    // and counts as lost for as long as it is (`disk_now`). A mark
    // would outlive a crash that keeps these bytes, and no store
    // writes again what it reads right.
    for sector in sectors {
        if whole.contains(sector) && !image.is_dirty(*sector) {
            image.mark_damaged(*sector..*sector + 1);
        }
    }
    // A write beside the bytes that the cache dropped ends the mark of
    // the sector and does not bring them back. One that lost nothing
    // has no such bytes.
    for (sector, bytes) in rolled_back {
        if !image.is_dirty(sector) {
            for bytes in bytes {
                image.mark_damaged_bytes(bytes);
            }
        }
    }
}
