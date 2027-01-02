# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.10.0] - 2027-01-02

### 🚀 Features

- **moonpool-journal**: Keep runs of keys in memory, not one place for each key ([#975](https://github.com/PierreZ/moonpool/pull/975))
- **moonpool-journal**: A merge reads its input stretch by stretch ([#973](https://github.com/PierreZ/moonpool/pull/973))
- **moonpool-journal**: Open reads the hint files in windows ([#966](https://github.com/PierreZ/moonpool/pull/966))
- **moonpool-journal**: Prepare the API for an index that is not all in memory ([#964](https://github.com/PierreZ/moonpool/pull/964))
- **moonpool-journal**: Needs_merge says when a merge is worth it ([#878](https://github.com/PierreZ/moonpool/pull/878))
- **moonpool-buggify,moonpool-sim,moonpool-journal**: A record can hold others ([#868](https://github.com/PierreZ/moonpool/pull/868))
- **moonpool-sim,moonpool-buggify,moonpool-journal**: A torn batch has a price also with no record in it ([#836](https://github.com/PierreZ/moonpool/pull/836))
- **moonpool-sim**: Claim a file for a family of shards ([#662](https://github.com/PierreZ/moonpool/pull/662))
- **moonpool-sim**: One file may be claimed for several shards ([#661](https://github.com/PierreZ/moonpool/pull/661))
- **moonpool-journal**: Byte keys and caller stamps (format 9) ([#651](https://github.com/PierreZ/moonpool/pull/651))
- **moonpool-sim**: Helical damage test ([#640](https://github.com/PierreZ/moonpool/pull/640)) ([#649](https://github.com/PierreZ/moonpool/pull/649))
- **moonpool-journal**: Declare each put as a record ([#639](https://github.com/PierreZ/moonpool/pull/639)) ([#648](https://github.com/PierreZ/moonpool/pull/648))
- **moonpool-sim**: One fault engine judges every reboot, wipe and storage fault (steps 2-4 of #627) ([#641](https://github.com/PierreZ/moonpool/pull/641))
- **moonpool-journal**: Examples for merge and scrub, and the store's numbers ([#605](https://github.com/PierreZ/moonpool/pull/605))
- **moonpool-journal**: Merge and scrub for the bitcask store ([#604](https://github.com/PierreZ/moonpool/pull/604))
- **moonpool-journal**: Rewrite as a CLSTORE bitcask store ([#602](https://github.com/PierreZ/moonpool/pull/602))

### 🐛 Bug Fixes

- **moonpool-journal**: A scrub does not take an unreadable padding for zeros ([#1034](https://github.com/PierreZ/moonpool/pull/1034))
- **moonpool-journal**: An open writes back the hint records it rebuilt for a sealed batch ([#1027](https://github.com/PierreZ/moonpool/pull/1027))
- **moonpool-journal**: An open declares every tail batch before it writes hints back ([#1012](https://github.com/PierreZ/moonpool/pull/1012))
- **moonpool-journal**: A scrub repairs damage past the last batch ([#1003](https://github.com/PierreZ/moonpool/pull/1003))
- **moonpool-journal**: Read the index of many keys with one disk call ([#998](https://github.com/PierreZ/moonpool/pull/998))
- **moonpool-journal**: A scrub reports a lost value whose hint record is damaged too ([#991](https://github.com/PierreZ/moonpool/pull/991))
- **moonpool-core**: A direct write on compio keeps its process until it ends ([#922](https://github.com/PierreZ/moonpool/pull/922))
- **moonpool-journal**: The end of a sealed pair is cut for good ([#918](https://github.com/PierreZ/moonpool/pull/918))
- **moonpool-journal**: A claimed copy keeps its damaged entry over a sealed tail ([#911](https://github.com/PierreZ/moonpool/pull/911))
- **moonpool-sim**: Marks end only by a write, and a second tear has its price ([#909](https://github.com/PierreZ/moonpool/pull/909))
- **moonpool-sim,moonpool-buggify,moonpool-journal**: Garbage where a file grew has a price ([#865](https://github.com/PierreZ/moonpool/pull/865))
- **moonpool-journal**: One misdirected write never takes the metainfo back ([#864](https://github.com/PierreZ/moonpool/pull/864))
- **moonpool-sim,moonpool-journal**: A store given up ends the cost of its lost names ([#856](https://github.com/PierreZ/moonpool/pull/856))
- **moonpool-journal**: A merge deletes a file pair for good ([#853](https://github.com/PierreZ/moonpool/pull/853))
- **moonpool-journal**: A scrub repairs a last batch that no metainfo names ([#848](https://github.com/PierreZ/moonpool/pull/848))
- **moonpool-sim,moonpool-journal,moonpool-buggify**: A cut entry that the code keeps is damaged ([#845](https://github.com/PierreZ/moonpool/pull/845))
- **moonpool-sim-examples**: Judge a merge's keydir walk by the damage its cursor passed ([#828](https://github.com/PierreZ/moonpool/pull/828))
- **moonpool-journal**: Read again before a damage verdict, and repair every copy ([#830](https://github.com/PierreZ/moonpool/pull/830))
- **moonpool-journal**: A scrub finds damage between two entries of a batch ([#816](https://github.com/PierreZ/moonpool/pull/816))
- **moonpool-journal**: A merge of long keys walks its pair once ([#803](https://github.com/PierreZ/moonpool/pull/803))
- **moonpool-sim**: A full disk writes short, and a crash undoes any unsynced delete ([#799](https://github.com/PierreZ/moonpool/pull/799))
- **moonpool-sim**: Damage beside a record that a crash cut costs the copy ([#800](https://github.com/PierreZ/moonpool/pull/800))
- **moonpool-journal**: A deletion cut by a crash never leaves a journal that opens ([#787](https://github.com/PierreZ/moonpool/pull/787))
- **moonpool-journal**: A damaged header copy costs an open no room ([#786](https://github.com/PierreZ/moonpool/pull/786))
- **moonpool-journal**: A scrub of a whole journal writes nothing ([#776](https://github.com/PierreZ/moonpool/pull/776))
- **moonpool-journal**: An open writes the hint of a damaged entry back ([#774](https://github.com/PierreZ/moonpool/pull/774))
- **moonpool-journal**: A scrub repairs a damaged reserve ([#760](https://github.com/PierreZ/moonpool/pull/760))
- A corrupt frame length ends an RPC session, and a journal created on a full disk opens ([#755](https://github.com/PierreZ/moonpool/pull/755))
- **moonpool-journal**: A full disk no longer locks the journal ([#744](https://github.com/PierreZ/moonpool/pull/744))
- **moonpool-journal**: An open never drops an acknowledged last batch in silence ([#738](https://github.com/PierreZ/moonpool/pull/738))
- **moonpool-journal**: A scrub never writes a data block again ([#727](https://github.com/PierreZ/moonpool/pull/727))
- **moonpool-journal**: An open rewrite declares a damaged entry's record again ([#687](https://github.com/PierreZ/moonpool/pull/687))
- **moonpool-sim**: Judge a disk error that makes the code crash itself ([#679](https://github.com/PierreZ/moonpool/pull/679))
- **moonpool-journal**: Declare each file pair header as one record of two copies ([#680](https://github.com/PierreZ/moonpool/pull/680))
- **moonpool-journal**: A read that finds damage marks the entry corrupt ([#663](https://github.com/PierreZ/moonpool/pull/663))
- Moonpool fixes for paros's fault engine and record! adoption ([#652](https://github.com/PierreZ/moonpool/pull/652))
- **moonpool-journal**: Count a striped hint record against the whole copy ([#624](https://github.com/PierreZ/moonpool/pull/624))
- **moonpool-journal**: Publish the dead records of each kept pair ([#623](https://github.com/PierreZ/moonpool/pull/623))
- **moonpool-journal**: Publish a new pair's headers before it is written ([#621](https://github.com/PierreZ/moonpool/pull/621))
- **moonpool-sim**: A read EIO is a latent sector error that stays ([#618](https://github.com/PierreZ/moonpool/pull/618))
- **moonpool-journal**: A clear takes any range and reaches u64::MAX ([#616](https://github.com/PierreZ/moonpool/pull/616))
- **moonpool-journal**: Replay of a reversed range reads nothing; journal sim sends edge inputs ([#615](https://github.com/PierreZ/moonpool/pull/615))
- **moonpool-journal**: A merge copy keeps its original payload CRC ([#610](https://github.com/PierreZ/moonpool/pull/610))
- **moonpool-journal**: Any hint record of a batch witnesses it at open ([#607](https://github.com/PierreZ/moonpool/pull/607))

### ⚡ Performance

- **moonpool-journal**: Fewer disk calls while the owner waits ([#989](https://github.com/PierreZ/moonpool/pull/989))
- **moonpool-journal**: Grow the active files ahead with zeros ([#614](https://github.com/PierreZ/moonpool/pull/614))
- **moonpool-journal**: Merge walks the oldest pair's hint records with a cursor ([#609](https://github.com/PierreZ/moonpool/pull/609))
- **moonpool-journal**: Read entries in runs ([#608](https://github.com/PierreZ/moonpool/pull/608))

### 🚜 Refactor

- Delete the published layout ([#637](https://github.com/PierreZ/moonpool/pull/637)) ([#646](https://github.com/PierreZ/moonpool/pull/646))

### 🧪 Testing

- **moonpool-journal**: Reach every case of the extents, and measure the stretch sizes ([#977](https://github.com/PierreZ/moonpool/pull/977))
- **moonpool-sim-examples**: Damage may hide hints until a scrub repairs them ([#762](https://github.com/PierreZ/moonpool/pull/762))
- **moonpool-journal**: Drop a commit, merge or scrub at every point ([#718](https://github.com/PierreZ/moonpool/pull/718))

### 📦 Other

- Declare the minimum Rust version, 1.98 ([#794](https://github.com/PierreZ/moonpool/pull/794))
- Sim, journal: a store of claimed copies names what it must read ([#667](https://github.com/PierreZ/moonpool/pull/667))


## [0.9.0] - 2026-12-08

### 🚀 Features

- **website**: Restart the site from zero: a tour of five pages, the faults, Docs ([#587](https://github.com/PierreZ/moonpool/pull/587))
- **moonpool-journal**: Format 5, split entry CRC, metainfo stamps, header copy B at the end ([#566](https://github.com/PierreZ/moonpool/pull/566))
- **moonpool-journal**: A budgeted full scrub, and spares prepared ahead of the rolls ([#565](https://github.com/PierreZ/moonpool/pull/565))
- **site**: Technique pages, playground, extras and the finished site ([#425](https://github.com/PierreZ/moonpool/pull/425))
- **moonpool-sim**: A seed corpus and a wall-clock budget for the sweep, layouts updated in place ([#408](https://github.com/PierreZ/moonpool/pull/408))
- **moonpool-journal, moonpool-sim**: Whole-copy layouts and replicas lost past the gate ([#375](https://github.com/PierreZ/moonpool/pull/375))
- **moonpool-sim**: Shard replicas named by host, and store layouts from the provider ([#372](https://github.com/PierreZ/moonpool/pull/372))
- **moonpool-sim**: Shards, the code declares its replication ([#369](https://github.com/PierreZ/moonpool/pull/369))
- **moonpool-sim**: Disk capacity, ENOSPC and free bytes ([#343](https://github.com/PierreZ/moonpool/pull/343))
- **moonpool-journal**: Add a duration-based commit benchmark ([#333](https://github.com/PierreZ/moonpool/pull/333))
- **moonpool-journal**: Hint the moments inside a commit; HintVeto for a harness budget
- **moonpool-journal**: Batch::fits and fits_another bound a commit by one segment
- **moonpool-journal**: Journal::peek_meta reads a closed journal's metainfo
- **moonpool-journal**: Rewrite as a position-keyed CLSTORE journal
- **moonpool-journal**: Checkpoint batches, a batch that supersedes the prefix before it
- **moonpool-journal**: Journal::peek_meta, a read-only look at the metadata
- **moonpool-sim**: Replicated fault patterns, minority and helical
- **moonpool-core**: LayoutRegion, a format-neutral map for aimed faults
- **moonpool-journal**: An atlas of the on-disk layout, for aimed faults
- **moonpool-journal**: Caller tags, kept ambiguous tail, batched replay, metadata repair
- **moonpool-sim-examples**: Sim-journal, a journal under crash attrition
- **moonpool-journal**: CLSTORE-style write-ahead journal over BlockFile

### 🐛 Bug Fixes

- **moonpool-journal**: A dropped commit poisons the journal ([#575](https://github.com/PierreZ/moonpool/pull/575))
- Bound reliable rpc calls from the network ([#572](https://github.com/PierreZ/moonpool/pull/572)); keep a crash-torn Batched entry ambiguous ([#573](https://github.com/PierreZ/moonpool/pull/573)) ([#574](https://github.com/PierreZ/moonpool/pull/574))
- **moonpool-journal**: A retired slot stays gone; judge the journal example's damage on what was in flight ([#571](https://github.com/PierreZ/moonpool/pull/571))
- **moonpool-journal**: Never lose an acknowledged entry to a torn rewrite or a lost batch ([#568](https://github.com/PierreZ/moonpool/pull/568))
- **moonpool-journal**: Read what the device holds at open (fsyncgate) ([#564](https://github.com/PierreZ/moonpool/pull/564))
- **moonpool-journal**: A retired first batch of a segment stays in its segment ([#537](https://github.com/PierreZ/moonpool/pull/537))
- **moonpool-journal**: One scrub read for each persist block, batch number limits, other format versions ([#526](https://github.com/PierreZ/moonpool/pull/526))
- **moonpool-journal**: Open scan fixes for #485, #484 and #487 ([#522](https://github.com/PierreZ/moonpool/pull/522))
- **moonpool-journal**: A retire record replaces the void record, format version 4 ([#527](https://github.com/PierreZ/moonpool/pull/527))
- **moonpool-journal**: Repair a damaged persist record in place ([#516](https://github.com/PierreZ/moonpool/pull/516))
- **moonpool-journal**: Create and peek_meta refuse segments with no meta file ([#502](https://github.com/PierreZ/moonpool/pull/502))
- **moonpool-journal**: Refuse two faults on a witnessed batch and a rolled-back metainfo ([#421](https://github.com/PierreZ/moonpool/pull/421))
- **moonpool-rpc**: Keep replies of a replaced connection, and stop false damage verdicts in the journal ([#400](https://github.com/PierreZ/moonpool/pull/400))
- **moonpool-journal**: A Batched commit rewrites its batch before a retried sync ([#362](https://github.com/PierreZ/moonpool/pull/362))
- **moonpool-journal**: Never keep a spare that is a second name of a live segment ([#353](https://github.com/PierreZ/moonpool/pull/353))
- **moonpool-journal**: Write metainfo only after its batch is durable
- **moonpool-journal**: Sync what recovery keeps before reporting it
- **moonpool-journal**: A durable start before prefix unlinks; no gap is read as the end
- **moonpool-journal**: Reserved slot records, and a torn identifier in the last batch ends the log
- **moonpool-journal**: Start every append batch on a fresh block
- **moonpool-journal**: Spend the metadata generation before writing a copy
- **moonpool-journal**: Make every ancestor of a journal directory durable
- **moonpool-journal**: Report the whole torn last batch as ambiguous

### 📚 Documentation

- Rewrite the README, the book and the crate docs for every feature
- **moonpool-journal**: Add a real-filesystem accept_log example
- **moonpool-journal**: Show segment names with their real 20-digit width

### ⚡ Performance

- **moonpool-journal**: Open reads a sealed segment only up to its last batch ([#567](https://github.com/PierreZ/moonpool/pull/567))
- **moonpool-journal**: Recycle dead segments, never zero-fill one ([#352](https://github.com/PierreZ/moonpool/pull/352))
- **moonpool-journal**: Benchmark the journal on Tokio and compio ([#350](https://github.com/PierreZ/moonpool/pull/350))
- **moonpool-core**: Owned aligned transfers, no bounce buffer on O_DIRECT ([#341](https://github.com/PierreZ/moonpool/pull/341))
- **moonpool-journal**: One durable write per ordered-commit step (RWF_DSYNC) ([#339](https://github.com/PierreZ/moonpool/pull/339))
- **moonpool-journal**: Roll onto a prepared spare segment off the commit path ([#338](https://github.com/PierreZ/moonpool/pull/338))
- **moonpool-journal**: Balance the default geometry, keep a journal's own shape ([#335](https://github.com/PierreZ/moonpool/pull/335)) ([#336](https://github.com/PierreZ/moonpool/pull/336))
- **moonpool-journal**: Replay reads runs of entries at once ([#334](https://github.com/PierreZ/moonpool/pull/334))

### 🚜 Refactor

- Remove moonpool-hyper and moonpool-calibrate ([#600](https://github.com/PierreZ/moonpool/pull/600))
- **moonpool-core**: Files are positioned only, with one FileCursor
- **moonpool-core**: One feature per backend
- Remove the Orleans analysis, unused public items and six numeric assertion macros
- **moonpool-journal**: Run the journal on the local traits, generic over its spawner ([#349](https://github.com/PierreZ/moonpool/pull/349))
- **moonpool-journal**: Refuse a geometry other than the journal's own again ([#337](https://github.com/PierreZ/moonpool/pull/337))
- **moonpool-journal**: Name the map JournalAtlas, built on LayoutRegion
- **moonpool-journal**: Build empty segments in one place
- **moonpool-journal**: Poison through one helper
- **moonpool-journal**: Follow CLSTORE as the paper specifies it

### 🧪 Testing

- **moonpool-sim-examples**: Make the journal simulation able to see fsyncgate ([#569](https://github.com/PierreZ/moonpool/pull/569))
- **moonpool-journal**: Run the Batched full-physics crash loop over 480 seeds ([#531](https://github.com/PierreZ/moonpool/pull/531))
- **moonpool-journal**: One crash-loop test per fault model and durability
- **moonpool-journal**: Aim the crash physics with the atlas

### ⚙️ Miscellaneous Tasks

- Bump Rust to 1.99 and update the Nix flake

### 📦 Other

- Bump flake and Rust 1.100.0; pass clippy pedantic with no allows ([#557](https://github.com/PierreZ/moonpool/pull/557))
- Test-only moonpool dependencies carry no version

