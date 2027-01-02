# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.10.0] - 2027-01-02

### 🚀 Features

- **moonpool-sim**: A judge reads the clock error of its run ([#1033](https://github.com/PierreZ/moonpool/pull/1033))
- **moonpool-health**: Each part of a system says if it is settled ([#1032](https://github.com/PierreZ/moonpool/pull/1032))
- **moonpool-core**: Ask whether a stream is ready without reading it ([#1021](https://github.com/PierreZ/moonpool/pull/1021))
- **moonpool-sim**: Name the shards below their rule ([#1000](https://github.com/PierreZ/moonpool/pull/1000))
- **moonpool-sim**: Links are fast almost always, and rarely slow ([#997](https://github.com/PierreZ/moonpool/pull/997))
- **moonpool-sim**: Count the seeds that reach each assertion site ([#983](https://github.com/PierreZ/moonpool/pull/983)) ([#988](https://github.com/PierreZ/moonpool/pull/988))
- **moonpool-journal**: A merge reads its input stretch by stretch ([#973](https://github.com/PierreZ/moonpool/pull/973))
- **moonpool-sim**: A thread holds one live simulation ([#970](https://github.com/PierreZ/moonpool/pull/970))
- **moonpool-sim**: A process group that nobody protects ([#967](https://github.com/PierreZ/moonpool/pull/967))
- **moonpool-sim**: Set the activation chance of the buggify sites ([#959](https://github.com/PierreZ/moonpool/pull/959))
- **moonpool-core**: UDP sockets on compio ([#927](https://github.com/PierreZ/moonpool/pull/927))
- **moonpool-core**: Memory, and the disk behind btrfs and overlayfs ([#924](https://github.com/PierreZ/moonpool/pull/924))
- **moonpool-sim**: Bytes that read wrong for some boots, and then right again ([#923](https://github.com/PierreZ/moonpool/pull/923))
- **moonpool-sim**: Datagrams that arrive twice or out of order
- **moonpool-core,moonpool-sim**: UDP sockets next to NetworkProvider
- **moonpool-core**: Unix sockets on compio ([#898](https://github.com/PierreZ/moonpool/pull/898))
- **moonpool-core,moonpool-sim**: Unix sockets next to `NetworkProvider` ([#884](https://github.com/PierreZ/moonpool/pull/884))
- **moonpool-buggify,moonpool-sim,moonpool-journal**: A record can hold others ([#868](https://github.com/PierreZ/moonpool/pull/868))
- **moonpool-sim,moonpool-buggify,moonpool-journal**: A torn batch has a price also with no record in it ([#836](https://github.com/PierreZ/moonpool/pull/836))
- **moonpool-sim**: Record_damage names the records that surely read wrong ([#809](https://github.com/PierreZ/moonpool/pull/809))
- **moonpool-sim**: One entry point for every simulation binary ([#802](https://github.com/PierreZ/moonpool/pull/802))
- **moonpool-sim**: Run the seeds of a campaign on every core ([#798](https://github.com/PierreZ/moonpool/pull/798))
- **moonpool-sim**: Several chaos windows per run with quiet gaps ([#759](https://github.com/PierreZ/moonpool/pull/759))
- **moonpool-buggify**: Shard! sets and epoch, run-scoped state ([#722](https://github.com/PierreZ/moonpool/pull/722))
- **moonpool-sim**: Wall-clock skew and steps under Chaos::Clocks ([#721](https://github.com/PierreZ/moonpool/pull/721))
- **moonpool-sim**: Find an assertion site by its full message ([#719](https://github.com/PierreZ/moonpool/pull/719))
- **moonpool-sim**: A typed fault history for workloads ([#716](https://github.com/PierreZ/moonpool/pull/716))
- **moonpool-sim**: A fault census in every report ([#715](https://github.com/PierreZ/moonpool/pull/715))
- **moonpool-sim**: A failing seed tells its fault story ([#714](https://github.com/PierreZ/moonpool/pull/714))
- **moonpool-sim**: Partial partitions, a bridge node and random cut pairs ([#712](https://github.com/PierreZ/moonpool/pull/712))
- **moonpool-sim**: Process pauses, a process that freezes and wakes up late ([#711](https://github.com/PierreZ/moonpool/pull/711))
- **moonpool-sim**: An attrition interval knob, and strikes during recovery ([#710](https://github.com/PierreZ/moonpool/pull/710))
- **moonpool-sim**: Long partitions on a share of seeds, and builder hooks to tune sampled chaos ([#709](https://github.com/PierreZ/moonpool/pull/709))
- **moonpool-sim**: A shard can say it repairs no damage ([#665](https://github.com/PierreZ/moonpool/pull/665))
- **moonpool-sim**: Claim a file for a family of shards ([#662](https://github.com/PierreZ/moonpool/pull/662))
- **moonpool-sim**: One file may be claimed for several shards ([#661](https://github.com/PierreZ/moonpool/pull/661))
- **moonpool-sim**: Helical damage test ([#640](https://github.com/PierreZ/moonpool/pull/640)) ([#649](https://github.com/PierreZ/moonpool/pull/649))
- **moonpool-journal**: Declare each put as a record ([#639](https://github.com/PierreZ/moonpool/pull/639)) ([#648](https://github.com/PierreZ/moonpool/pull/648))
- **moonpool-sim**: Record! keys on the bytes, priced per record ([#638](https://github.com/PierreZ/moonpool/pull/638)) ([#647](https://github.com/PierreZ/moonpool/pull/647))
- **moonpool-sim**: The fault engine checks the run and reports each shard (step 6 of #627) ([#644](https://github.com/PierreZ/moonpool/pull/644))
- **moonpool-sim**: Attrition chooses its faults from what the rule allows (step 5 of #627) ([#643](https://github.com/PierreZ/moonpool/pull/643))
- **moonpool-sim**: One fault engine judges every reboot, wipe and storage fault (steps 2-4 of #627) ([#641](https://github.com/PierreZ/moonpool/pull/641))
- **moonpool-sim**: The fault engine as a pure part, tested against an oracle (step 1 of #627) ([#635](https://github.com/PierreZ/moonpool/pull/635))
- **moonpool-sim**: Exempt paths from every storage fault family ([#626](https://github.com/PierreZ/moonpool/pull/626))
- **moonpool-sim**: Read EIO and write EIO are separate fault families ([#619](https://github.com/PierreZ/moonpool/pull/619))
- **moonpool-buggify**: A declarer can withdraw its shard view ([#617](https://github.com/PierreZ/moonpool/pull/617))

### 🐛 Bug Fixes

- **moonpool-sim**: A stop counts only copies that can heal, as a wipe does ([#1020](https://github.com/PierreZ/moonpool/pull/1020))
- **moonpool-sim**: Stamp a synced sector again when a missed write makes a wrong read last ([#1011](https://github.com/PierreZ/moonpool/pull/1011))
- **moonpool-sim**: Reads_wrong sees the bytes that a lost write left wrong ([#1001](https://github.com/PierreZ/moonpool/pull/1001))
- **moonpool-sim**: A large transfer asks only for the price of the sectors that a fault hits ([#995](https://github.com/PierreZ/moonpool/pull/995))
- **moonpool-sim**: Correct the prices of the fault engine that were too low ([#994](https://github.com/PierreZ/moonpool/pull/994))
- **moonpool-sim**: A write takes its keys before the price of its corruption ([#992](https://github.com/PierreZ/moonpool/pull/992))
- **moonpool-sim**: Bytes given away for good wait for no sync ([#972](https://github.com/PierreZ/moonpool/pull/972))
- **moonpool-sim**: Two rare faults on a torn or kept record have a price (#957, #947) ([#969](https://github.com/PierreZ/moonpool/pull/969))
- **moonpool-sim**: A connect across a partition waits for the heal ([#203](https://github.com/PierreZ/moonpool/pull/203)) ([#963](https://github.com/PierreZ/moonpool/pull/963))
- **moonpool-sim**: Entries kept in a short file stay whole after a crash ([#958](https://github.com/PierreZ/moonpool/pull/958))
- **moonpool-sim**: A crash that takes several names pays for all that it costs ([#953](https://github.com/PierreZ/moonpool/pull/953))
- **moonpool-sim**: A closed socket answers later data with an RST ([#204](https://github.com/PierreZ/moonpool/pull/204)) ([#952](https://github.com/PierreZ/moonpool/pull/952))
- **moonpool-sim**: A store given up is known by its keys, and an older file has a price ([#951](https://github.com/PierreZ/moonpool/pull/951))
- **moonpool-sim**: A kept record that a crash took whole is damaged ([#948](https://github.com/PierreZ/moonpool/pull/948))
- **moonpool-sim**: A later boot that reads right has its copy again ([#944](https://github.com/PierreZ/moonpool/pull/944))
- **moonpool-sim**: A later write settles a record only when it is durable ([#942](https://github.com/PierreZ/moonpool/pull/942))
- **moonpool-sim**: A write takes its bytes only when it lands ([#939](https://github.com/PierreZ/moonpool/pull/939))
- **moonpool-sim**: A write after a failed one belongs to the later declaration ([#932](https://github.com/PierreZ/moonpool/pull/932))
- **moonpool-sim**: A throttle slows a disk only until it ends ([#920](https://github.com/PierreZ/moonpool/pull/920))
- **moonpool-sim**: A latent fault on a new record that lands whole has its price ([#914](https://github.com/PierreZ/moonpool/pull/914))
- **moonpool-sim**: Marks end only by a write, and a second tear has its price ([#909](https://github.com/PierreZ/moonpool/pull/909))
- **moonpool-sim**: Only a write repairs damaged bytes ([#907](https://github.com/PierreZ/moonpool/pull/907))
- **moonpool-sim**: Damage marks stay on the bytes that read wrong ([#904](https://github.com/PierreZ/moonpool/pull/904))
- **moonpool-sim**: Three wrong counts of damage in the fault engine ([#900](https://github.com/PierreZ/moonpool/pull/900))
- **moonpool-sim**: Wake a stream that waits on a clog when a random close cuts it ([#871](https://github.com/PierreZ/moonpool/pull/871))
- **moonpool-sim**: A manifest that a program read wrong once strikes until it is read right ([#885](https://github.com/PierreZ/moonpool/pull/885))
- **moonpool-sim**: A chaos window waits for the first records of a new shard ([#876](https://github.com/PierreZ/moonpool/pull/876))
- **moonpool-core**: A block transfer goes on after two short ones ([#874](https://github.com/PierreZ/moonpool/pull/874))
- **moonpool-sim**: A finished short write keeps its records whole ([#870](https://github.com/PierreZ/moonpool/pull/870))
- **moonpool-sim,moonpool-buggify,moonpool-journal**: Garbage where a file grew has a price ([#865](https://github.com/PierreZ/moonpool/pull/865))
- **moonpool-sim**: Damage in the empty part of a cut record costs that record only ([#861](https://github.com/PierreZ/moonpool/pull/861))
- **moonpool-sim**: A store of a family keeps its owner when its shards end ([#859](https://github.com/PierreZ/moonpool/pull/859))
- **moonpool-sim**: Price three more states of a disk as the store reads them ([#858](https://github.com/PierreZ/moonpool/pull/858))
- **moonpool-sim,moonpool-journal**: A store given up ends the cost of its lost names ([#856](https://github.com/PierreZ/moonpool/pull/856))
- **moonpool-sim**: A corrupt write strikes only the sectors it damaged ([#854](https://github.com/PierreZ/moonpool/pull/854))
- **moonpool-sim,moonpool-journal,moonpool-buggify**: A cut entry that the code keeps is damaged ([#845](https://github.com/PierreZ/moonpool/pull/845))
- **moonpool-sim**: Damage in a file of no store costs every copy on the machine ([#844](https://github.com/PierreZ/moonpool/pull/844))
- **moonpool-sim**: What a misdirected read cost ends with the boot that read it ([#841](https://github.com/PierreZ/moonpool/pull/841))
- **moonpool-sim**: A disk error is priced on copies that the code can repair ([#840](https://github.com/PierreZ/moonpool/pull/840))
- **moonpool-sim**: One read of a disk is one change for the fault engine ([#826](https://github.com/PierreZ/moonpool/pull/826))
- **moonpool-sim**: Damage in a store given up costs no other store ([#834](https://github.com/PierreZ/moonpool/pull/834))
- **moonpool-explorer,moonpool-sim**: Small faults of the explorer, the assertions and the docs ([#832](https://github.com/PierreZ/moonpool/pull/832))
- **moonpool-sim**: An empty directory that a crash takes costs no store ([#831](https://github.com/PierreZ/moonpool/pull/831))
- **moonpool-sim**: The end of a boot pays for a half written record ([#829](https://github.com/PierreZ/moonpool/pull/829))
- **moonpool-sim**: Eight small faults of the simulator ([#824](https://github.com/PierreZ/moonpool/pull/824))
- **moonpool-sim**: A lost directory costs the shards of its files ([#823](https://github.com/PierreZ/moonpool/pull/823))
- **moonpool-rpc**: Eight small faults of the runtime ([#820](https://github.com/PierreZ/moonpool/pull/820))
- **moonpool-sim**: Price what a crash leaves with no key ([#818](https://github.com/PierreZ/moonpool/pull/818))
- **moonpool-sim**: Damage in both files of a pair costs the copy ([#815](https://github.com/PierreZ/moonpool/pull/815))
- **moonpool-sim**: A first record that no shard claims yet has a price ([#812](https://github.com/PierreZ/moonpool/pull/812))
- **moonpool-sim**: A lost write of the same bytes is no damage ([#810](https://github.com/PierreZ/moonpool/pull/810))
- **moonpool-sim**: Rot in a build that a crash cut costs only its own shard ([#806](https://github.com/PierreZ/moonpool/pull/806))
- **moonpool-sim**: A misdirected read marks its records on every machine ([#805](https://github.com/PierreZ/moonpool/pull/805))
- **moonpool-sim**: A full disk writes short, and a crash undoes any unsynced delete ([#799](https://github.com/PierreZ/moonpool/pull/799))
- **moonpool-sim**: Damage beside a record that a crash cut costs the copy ([#800](https://github.com/PierreZ/moonpool/pull/800))
- **moonpool-sim**: The damage mark of rot follows the bytes it changed ([#785](https://github.com/PierreZ/moonpool/pull/785))
- **moonpool-sim**: A crash pays for the damage past an unsynced truncation ([#789](https://github.com/PierreZ/moonpool/pull/789))
- **moonpool-journal**: A deletion cut by a crash never leaves a journal that opens ([#787](https://github.com/PierreZ/moonpool/pull/787))
- **moonpool-journal**: A damaged header copy costs an open no room ([#786](https://github.com/PierreZ/moonpool/pull/786))
- **moonpool-sim**: A truncation that a crash undoes keeps its damage ([#780](https://github.com/PierreZ/moonpool/pull/780))
- **moonpool-sim**: The fault engine keeps who lost each copy ([#779](https://github.com/PierreZ/moonpool/pull/779))
- **moonpool-sim**: A write heals only the damaged bytes it covers ([#778](https://github.com/PierreZ/moonpool/pull/778))
- **moonpool-sim**: A rewrite torn across the end of a file counts as damage ([#777](https://github.com/PierreZ/moonpool/pull/777))
- **moonpool-sim**: The step check sees a record that is lost ([#775](https://github.com/PierreZ/moonpool/pull/775))
- **moonpool-sim**: A change after a decided kill never reaches the disk ([#757](https://github.com/PierreZ/moonpool/pull/757))
- **moonpool-sim**: A paid crash covers no rule that a later declaration raised ([#752](https://github.com/PierreZ/moonpool/pull/752))
- **moonpool-sim**: A guard pays for every record, and a lost entry keeps its owners ([#747](https://github.com/PierreZ/moonpool/pull/747))
- **moonpool-sim**: A close, a reset and a connect take the latency of the link ([#749](https://github.com/PierreZ/moonpool/pull/749))
- **moonpool-sim**: A ruined copy stays ruined under a failed disk ([#748](https://github.com/PierreZ/moonpool/pull/748))
- **moonpool-sim**: An outage downs a process in its grace period, and chaos ends on time ([#737](https://github.com/PierreZ/moonpool/pull/737))
- **moonpool-sim**: A sync covers only what completed before it was issued ([#729](https://github.com/PierreZ/moonpool/pull/729))
- **moonpool-sim**: A close and a reset in one poll do not abort the run ([#728](https://github.com/PierreZ/moonpool/pull/728))
- **moonpool-sim**: An outage victim whose crash is refused still goes down ([#707](https://github.com/PierreZ/moonpool/pull/707))
- **moonpool-sim**: Judge a full disk like a failed write ([#690](https://github.com/PierreZ/moonpool/pull/690))
- **moonpool-sim**: A clean down copy counts for damage that heals ([#689](https://github.com/PierreZ/moonpool/pull/689))
- **moonpool-sim**: Close the three declaration gaps of the shard book ([#685](https://github.com/PierreZ/moonpool/pull/685))
- **moonpool-sim**: Close three excuse and price holes of #679 ([#683](https://github.com/PierreZ/moonpool/pull/683))
- **moonpool-sim**: Price a torn write old or new per sector ([#681](https://github.com/PierreZ/moonpool/pull/681))
- **moonpool-sim**: Judge a disk error that makes the code crash itself ([#679](https://github.com/PierreZ/moonpool/pull/679))
- **moonpool-sim**: A misdirected read costs a store that repairs nothing its copy ([#671](https://github.com/PierreZ/moonpool/pull/671))
- **moonpool-sim**: A listed copy with no key of a keyed shard is empty ([#664](https://github.com/PierreZ/moonpool/pull/664))
- **moonpool-sim**: A crash ends the boot after it judges its losses ([#660](https://github.com/PierreZ/moonpool/pull/660))
- **moonpool-sim**: Damage in a claimed directory costs only the claiming shard ([#659](https://github.com/PierreZ/moonpool/pull/659))
- **moonpool-sim**: A copy with nothing to rebuild from does not count as one that heals ([#657](https://github.com/PierreZ/moonpool/pull/657))
- **moonpool-sim**: A declaration cancels a wipe that would land on a needed copy ([#656](https://github.com/PierreZ/moonpool/pull/656))
- **moonpool-sim**: Nightly helix reds and journal job timeout ([#654](https://github.com/PierreZ/moonpool/pull/654))
- **moonpool-sim**: A crash keeps a write of the bytes a sector held ([#653](https://github.com/PierreZ/moonpool/pull/653))
- Moonpool fixes for paros's fault engine and record! adoption ([#652](https://github.com/PierreZ/moonpool/pull/652))
- **moonpool-sim**: Only an added machine holds a whole copy again ([#650](https://github.com/PierreZ/moonpool/pull/650))
- **moonpool-sim**: A latent read error costs its whole 4 KiB page ([#625](https://github.com/PierreZ/moonpool/pull/625))
- **moonpool-sim**: A disk that gets faster drains its queue at the new speed ([#620](https://github.com/PierreZ/moonpool/pull/620))
- **moonpool-sim**: A read EIO is a latent sector error that stays ([#618](https://github.com/PierreZ/moonpool/pull/618))
- **moonpool-sim**: Only the declarer of a move aborts it; shard! by = key ([#613](https://github.com/PierreZ/moonpool/pull/613))
- **moonpool-sim**: A kill that leaves the disk alone ends the boot's in-flight I/O ([#612](https://github.com/PierreZ/moonpool/pull/612))

### 📚 Documentation

- **moonpool-sim**: Chaos::Network off means no network fault ([#717](https://github.com/PierreZ/moonpool/pull/717))

### ⚡ Performance

- **moonpool-sim**: The fault engine reads only what changed on a disk ([#987](https://github.com/PierreZ/moonpool/pull/987))
- **moonpool-sim**: The two images of a simulated file share their pages ([#962](https://github.com/PierreZ/moonpool/pull/962))
- **moonpool-sim**: A shard! call that repeats its terms reads no disk ([#941](https://github.com/PierreZ/moonpool/pull/941))
- **moonpool-sim**: The engine reads only the records that a change touches ([#917](https://github.com/PierreZ/moonpool/pull/917))
- **moonpool-sim**: The fault engine reads a disk again only when it changed ([#867](https://github.com/PierreZ/moonpool/pull/867))
- **moonpool-sim**: The fault engine reads a disk several times faster ([#851](https://github.com/PierreZ/moonpool/pull/851))
- **moonpool-sim**: Skip the crash reads of a disk that a crash leaves as it is ([#807](https://github.com/PierreZ/moonpool/pull/807))
- **moonpool-sim**: A read of the shards copies only what it returns ([#745](https://github.com/PierreZ/moonpool/pull/745))
- **moonpool-sim**: One answer of the rule reads each disk once ([#750](https://github.com/PierreZ/moonpool/pull/750))
- **moonpool-sim**: Price a refused range by halves ([#743](https://github.com/PierreZ/moonpool/pull/743))

### 🚜 Refactor

- Delete the published layout ([#637](https://github.com/PierreZ/moonpool/pull/637)) ([#646](https://github.com/PierreZ/moonpool/pull/646))
- **moonpool-sim**: Delete the storage eligibility mask (step 7) ([#645](https://github.com/PierreZ/moonpool/pull/645))

### 🧪 Testing

- **moonpool-journal**: Reach every case of the extents, and measure the stretch sizes ([#977](https://github.com/PierreZ/moonpool/pull/977))
- **moonpool-sim-examples**: Moves and rules in the engine self-test ([#811](https://github.com/PierreZ/moonpool/pull/811))

### ⚙️ Miscellaneous Tasks

- **moonpool-core**: Run the compio tests on macOS ([#1023](https://github.com/PierreZ/moonpool/pull/1023))

### 📦 Other

- Merge main into claude/udp-sockets-land
- Merge #883: UDP sockets next to `NetworkProvider`
- Declare the minimum Rust version, 1.98 ([#794](https://github.com/PierreZ/moonpool/pull/794))
- A store cannot read around a sector it cannot read ([#670](https://github.com/PierreZ/moonpool/pull/670))
- A rebooting copy does not count, and a reverted writeback keeps its keys ([#669](https://github.com/PierreZ/moonpool/pull/669))
- A misdirected write past the end still moves the end ([#668](https://github.com/PierreZ/moonpool/pull/668))
- Sim, journal: a store of claimed copies names what it must read ([#667](https://github.com/PierreZ/moonpool/pull/667))
- A store that repairs nothing loses its copy only when ruined ([#666](https://github.com/PierreZ/moonpool/pull/666))


## [0.9.0] - 2026-12-08

### 🚀 Features

- **website**: Restart the site from zero: a tour of five pages, the faults, Docs ([#587](https://github.com/PierreZ/moonpool/pull/587))
- **website**: Each chapter of the book in its section, Start and Reference, a search of the whole site ([#582](https://github.com/PierreZ/moonpool/pull/582))
- **website**: Sections for the technology, the fault catalogue, seeds against forks ([#580](https://github.com/PierreZ/moonpool/pull/580))
- **moonpool-wasm-demo**: Explore the dungeon in the browser ([#578](https://github.com/PierreZ/moonpool/pull/578))
- **moonpool-sim**: Pluggable providers bundle ([#360](https://github.com/PierreZ/moonpool/pull/360))
- **moonpool-tla**: Check a run's trace against a TLA+ spec with TLC ([#550](https://github.com/PierreZ/moonpool/pull/550))
- **moonpool-sim**: The report names the always-assertions each seed violated ([#547](https://github.com/PierreZ/moonpool/pull/547))
- **moonpool-sim**: A harness kill policy asked before each kill and wipe ([#545](https://github.com/PierreZ/moonpool/pull/545))
- **moonpool-sim**: A per-seed plan for group counts, attrition budgets and outages ([#544](https://github.com/PierreZ/moonpool/pull/544))
- **site**: Technique pages, playground, extras and the finished site ([#425](https://github.com/PierreZ/moonpool/pull/425))
- **website**: Four technique pages: same code, network, storage, reboots ([#424](https://github.com/PierreZ/moonpool/pull/424))
- **moonpool-sim**: A seed corpus and a wall-clock budget for the sweep, layouts updated in place ([#408](https://github.com/PierreZ/moonpool/pull/408))
- **moonpool-sim**: Let a gray failure or an outage name a group spawned mid-run ([#405](https://github.com/PierreZ/moonpool/pull/405))
- **moonpool-explorer**: A run with new sancov edges earns one expansion ([#402](https://github.com/PierreZ/moonpool/pull/402))
- **moonpool-sim**: Per-process clocks behind Chaos::Clocks ([#396](https://github.com/PierreZ/moonpool/pull/396))
- **moonpool-sim**: Declare assertion sites at link time, index the slot table ([#393](https://github.com/PierreZ/moonpool/pull/393))
- **moonpool-sim**: A crash that tears a whole copy counts it lost ([#377](https://github.com/PierreZ/moonpool/pull/377))
- **moonpool-sim**: Lose one shard's copy past the gate ([#376](https://github.com/PierreZ/moonpool/pull/376))
- **moonpool-journal, moonpool-sim**: Whole-copy layouts and replicas lost past the gate ([#375](https://github.com/PierreZ/moonpool/pull/375))
- **moonpool-sim**: A live simulation, driven in steps by its caller ([#374](https://github.com/PierreZ/moonpool/pull/374))
- **moonpool-sim**: In-process damage and replica loss ask the shard gate ([#373](https://github.com/PierreZ/moonpool/pull/373))
- **moonpool-sim**: Shard replicas named by host, and store layouts from the provider ([#372](https://github.com/PierreZ/moonpool/pull/372))
- **moonpool-sim**: Switch shards out of the gate mid-run, and a durable-only gate ([#370](https://github.com/PierreZ/moonpool/pull/370))
- **moonpool-sim**: Shards, the code declares its replication ([#369](https://github.com/PierreZ/moonpool/pull/369))
- **moonpool-core,moonpool-sim**: StorageFile::drop_cache for fsyncgate ([#361](https://github.com/PierreZ/moonpool/pull/361))
- **moonpool-core,moonpool-sim**: ThreadProviders, CompioResolver, SimContext::run_local ([#356](https://github.com/PierreZ/moonpool/pull/356))
- **moonpool-sim**: Model fsyncgate writeback errors and per-handle reporting
- **moonpool-core**: Local (non-Send) provider traits and a compio backend ([#347](https://github.com/PierreZ/moonpool/pull/347))
- **moonpool-sim**: Rolling wipes, a wipe budget on attrition ([#344](https://github.com/PierreZ/moonpool/pull/344))
- **moonpool-sim**: Disk capacity, ENOSPC and free bytes ([#343](https://github.com/PierreZ/moonpool/pull/343))
- **moonpool-sim**: Chaos for the whole run, check on live processes ([#331](https://github.com/PierreZ/moonpool/pull/331))
- **moonpool-sim**: Workloads change the deployment mid-run through ctx.deployment()
- **moonpool-sim**: SimContext::slowness for workloads
- **moonpool-sim**: CPU gate and Chaos::GrayFailure
- **moonpool-core**: SystemProvider for CPU and disk counters
- **moonpool-sim**: An OutageVeto lets the harness defer a correlated outage
- **moonpool-buggify**: Buggify_named! and set_activation for per-seed scenarios
- **moonpool-journal**: Hint the moments inside a commit; HintVeto for a harness budget
- **moonpool-buggify**: Hint!, the code names a moment and the simulator strikes
- **moonpool-sim**: Add Chaos::Outage, a correlated group outage
- **moonpool-sim**: Let a .cluster() group draw zero processes
- **moonpool-journal**: Rewrite as a position-keyed CLSTORE journal
- **moonpool-sim**: Mask sync lies and the knobs' slow disk too
- **moonpool-sim**: SimulationBuilder::storage_fault_mask, the storage twin of network_fault_mask
- **moonpool-sim**: SimContext::crash_self and a SelfCrash handle
- **moonpool-sim**: Owner-scoped, byte-range targeted storage injection
- **moonpool-sim**: Rolling replicated fault pattern, per process group
- **moonpool-sim**: Replicated fault patterns, minority and helical
- **moonpool-core**: LayoutRegion, a format-neutral map for aimed faults
- **moonpool-sim**: Fault focus, to weigh where random storage faults land
- **moonpool-rpc**: Buggify points inside the runtime
- **moonpool-sim-examples**: Sim-journal, a journal under crash attrition
- **moonpool-core**: StorageProvider::list_dir
- **moonpool-sim**: SimulationBuilder::run returns Result
- **moonpool-rpc**: Typed dynamic-endpoint RPC, delivery contracts and interfaces across restarts (P1–P3) ([#275](https://github.com/PierreZ/moonpool/pull/275))
- **moonpool-assertions**: 64-bit message hash and 2048 assertion slots ([#273](https://github.com/PierreZ/moonpool/pull/273))
- **storage**: Rebuild block I/O as a thin layer over the file provider ([#211](https://github.com/PierreZ/moonpool/pull/211))
- **moonpool-sim**: In-flight faults and end-to-end TCP flow control ([#202](https://github.com/PierreZ/moonpool/pull/202))
- **moonpool-sim**: Faults that never answer — failed disks and black-holed connections ([#199](https://github.com/PierreZ/moonpool/pull/199))
- **moonpool-sim**: Independent process groups and role-aware attrition ([#197](https://github.com/PierreZ/moonpool/pull/197))
- **moonpool-sim**: Floor the simulation subscriber at INFO, configurable via `trace_level` ([#195](https://github.com/PierreZ/moonpool/pull/195))
- **moonpool-sim**: Bound every fault source with chaos_duration ([#194](https://github.com/PierreZ/moonpool/pull/194))
- **core**: Typed metric query and reporting layer ([#191](https://github.com/PierreZ/moonpool/pull/191))
- **sim**: Report application metrics from a custom registry ([#190](https://github.com/PierreZ/moonpool/pull/190))
- Standalone moonpool-buggify crate + exploration-compatible scripted lifecycle faults (#165, #182) ([#188](https://github.com/PierreZ/moonpool/pull/188))
- **storage**: BlockDevice — region-based block contract with a barrier-bounded crash model ([#185](https://github.com/PierreZ/moonpool/pull/185))
- **moonpool-sim**: Add deterministic network fault mask ([#175](https://github.com/PierreZ/moonpool/pull/175))
- **explorer**: Strengthen semantic guidance ([#168](https://github.com/PierreZ/moonpool/pull/168))

### 🐛 Bug Fixes

- Close the Rust and CI findings of the pre-release review ([#576](https://github.com/PierreZ/moonpool/pull/576))
- Bound reliable rpc calls from the network ([#572](https://github.com/PierreZ/moonpool/pull/572)); keep a crash-torn Batched entry ambiguous ([#573](https://github.com/PierreZ/moonpool/pull/573)) ([#574](https://github.com/PierreZ/moonpool/pull/574))
- **moonpool-sim**: Make the safe custom bundle the short path ([#561](https://github.com/PierreZ/moonpool/pull/561))
- **moonpool-sim**: Address the review of the unhealed-wipe change
- **moonpool-sim**: Count an unhealed wipe as damage in replicated fault patterns
- **moonpool-tla**: Handle the edge cases from the #550 review ([#556](https://github.com/PierreZ/moonpool/pull/556))
- **moonpool-sim**: A run counts its assertions on the heap when the shared table fails ([#549](https://github.com/PierreZ/moonpool/pull/549))
- **moonpool-sim**: The shard gate resolves a replica's name when it judges ([#548](https://github.com/PierreZ/moonpool/pull/548))
- **moonpool-sim**: The shard gate counts a hold-down as a lost copy, and a name that reaches nothing as down ([#546](https://github.com/PierreZ/moonpool/pull/546))
- **moonpool-sim**: Pre-release fixes for hints, shard copies and graceful reboots ([#542](https://github.com/PierreZ/moonpool/pull/542))
- **moonpool-sim**: An out-of-band corruption damages only its bytes ([#536](https://github.com/PierreZ/moonpool/pull/536))
- **moonpool-sim**: Runner end-of-run and process lifecycle fixes (#453, #455, #456, #457) ([#520](https://github.com/PierreZ/moonpool/pull/520))
- **moonpool-sim**: Fix network fault model defects ([#518](https://github.com/PierreZ/moonpool/pull/518))
- **moonpool-rpc-sim**: Oracles for refused certificates, drains, missing UTC and redaction ([#529](https://github.com/PierreZ/moonpool/pull/529))
- **moonpool-sim**: Runner-loop fixes (#452, #454, #458, #459, #460, #464) ([#519](https://github.com/PierreZ/moonpool/pull/519))
- **moonpool-sim**: Five storage fixes (#470, #471, #472, #473, #474) ([#517](https://github.com/PierreZ/moonpool/pull/517))
- **moonpool-assertions**: Wait for a slow initializer and clamp quality values ([#508](https://github.com/PierreZ/moonpool/pull/508))
- **moonpool-sim**: Wake a writer parked on a full window only once a third is free
- **moonpool-sim**: Delay namespace operations, queue disk I/O, gate directory-entry loss ([#403](https://github.com/PierreZ/moonpool/pull/403))
- **moonpool-sim**: The shard gate keeps the cache only for whole copies, and counts pending crashes ([#399](https://github.com/PierreZ/moonpool/pull/399))
- **moonpool-sim**: Close the crash and error gaps of the storage model ([#398](https://github.com/PierreZ/moonpool/pull/398))
- **moonpool-sim**: Close the replay gaps of the determinism review ([#395](https://github.com/PierreZ/moonpool/pull/395))
- **moonpool-sim**: Model network failures as TCP shows them ([#394](https://github.com/PierreZ/moonpool/pull/394))
- **moonpool-sim**: A seed must not pass on a stall, a cut sleep or a noisy check ([#392](https://github.com/PierreZ/moonpool/pull/392))
- **moonpool-sim**: A failed writeback asks the shard gate ([#379](https://github.com/PierreZ/moonpool/pull/379))
- **moonpool-sim**: Only a copy with no striped region is whole ([#378](https://github.com/PierreZ/moonpool/pull/378))
- **moonpool-sim**: Run_local drops its body when its process dies ([#357](https://github.com/PierreZ/moonpool/pull/357))
- **moonpool-sim**: A dropped write, sync or set_len still lands ([#348](https://github.com/PierreZ/moonpool/pull/348))
- **moonpool-sim**: A timed reboot asks the harness's HintVeto ([#332](https://github.com/PierreZ/moonpool/pull/332))
- **moonpool-sim**: Draw partitions and clogs as rates per simulated second
- **moonpool-sim**: Count node-local damage against every stripe
- **moonpool-sim**: Don't split a character when truncating report messages
- **moonpool-sim**: Charge accept latency to the connection, not the accept call
- **moonpool-sim**: Turn in-flight bit flips off in the default network config
- Instrument the mutating and fault-injecting entry points
- **moonpool-assertions**: Never silently merge or drop assertion accounting
- **moonpool-sim-examples**: Make example binaries fail on exploration regressions and run-level violations
- **moonpool-sim**: Match the instance label by exact name in qualify_series_key
- **moonpool-sim**: Three small network-engine fixes
- **moonpool-sim**: A storage wipe clears the disk-degradation episode
- **moonpool-sim**: Three storage fault-model fixes
- **moonpool-sim**: Shorten an in-flight read that a truncation overtook
- **moonpool-sim**: Route set_len through the disk-degradation episode
- **moonpool-sim**: A deadlocked seed returns the full report and frees the assertion region
- **moonpool-sim**: The determinism canary judges the replay's own outcome
- **moonpool-sim**: UntilCoverageStable converges without coverage assertions
- **moonpool-sim**: Refuse fault injectors registered without chaos_duration
- **moonpool-sim**: Attrition never reboots a process that is already dead
- **moonpool-sim**: Shutdown resolves sleeps that never registered a waker
- **moonpool-assertions**: Unsigned quality ordering and loud bucket overflow
- **moonpool-sim**: Apply connect_failure_probability as the refusal probability ([#251](https://github.com/PierreZ/moonpool/pull/251)) ([#271](https://github.com/PierreZ/moonpool/pull/271))
- **moonpool-sim**: Keep a synced tail sector durable when the file grows over it ([#242](https://github.com/PierreZ/moonpool/pull/242)) ([#270](https://github.com/PierreZ/moonpool/pull/270))
- Address post-release simulation audit findings ([#241](https://github.com/PierreZ/moonpool/pull/241))
- **moonpool-sim**: Own endpoints — refuse unbound connects, reject double binds ([#240](https://github.com/PierreZ/moonpool/pull/240))
- **moonpool-sim**: Give each process its own file namespace ([#239](https://github.com/PierreZ/moonpool/pull/239))
- **moonpool-sim**: Keep open files alive across unlink and rename-over ([#238](https://github.com/PierreZ/moonpool/pull/238))
- **moonpool-sim**: Make AsyncWrite::close a write shutdown, not a close ([#237](https://github.com/PierreZ/moonpool/pull/237))
- **moonpool-sim**: Kill a process's spawned tasks when the process is killed ([#236](https://github.com/PierreZ/moonpool/pull/236))
- **moonpool-sim**: Run provider-spawned tasks inside the spawner's span ([#235](https://github.com/PierreZ/moonpool/pull/235))
- **moonpool-sim**: Fail the seed when a process panics ([#234](https://github.com/PierreZ/moonpool/pull/234))
- **moonpool-sim**: Refuse a seek before byte zero instead of clamping ([#233](https://github.com/PierreZ/moonpool/pull/233))
- **moonpool-sim**: Refuse the open flags std refuses instead of truncating ([#232](https://github.com/PierreZ/moonpool/pull/232))
- **moonpool-sim**: Count a failing Workload::check() as a failed run ([#231](https://github.com/PierreZ/moonpool/pull/231))
- **moonpool-sim**: Stall partitioned sends instead of dropping them ([#187](https://github.com/PierreZ/moonpool/pull/187))
- **moonpool-sim**: Kill the process task when a crash reboot starts ([#186](https://github.com/PierreZ/moonpool/pull/186))
- **moonpool-assertions**: Report slot table overflow ([#180](https://github.com/PierreZ/moonpool/pull/180))
- **moonpool-sim**: Bound chaos delays and swarm attrition ([#178](https://github.com/PierreZ/moonpool/pull/178))
- Make multi-channel gRPC replay deterministic ([#173](https://github.com/PierreZ/moonpool/pull/173))
- **moonpool-sim**: Make replay lifecycle ordering deterministic ([#172](https://github.com/PierreZ/moonpool/pull/172))
- **explorer**: Enforce reproducible exploration lifecycles

### 📚 Documentation

- Rewrite the README, the book and the crate docs for every feature
- **moonpool-sim**: Fix the Chaos::Attrition link in run_loop.rs
- **moonpool-sim**: An outage the veto holds past the window never strikes
- **moonpool-sim**: Fix broken and stale doc links
- Rebuild the Claude Code skills and agents for moonpool development ([#207](https://github.com/PierreZ/moonpool/pull/207))

### ⚡ Performance

- **moonpool-rpc**: Wake only the session branch that has work ([#560](https://github.com/PierreZ/moonpool/pull/560))
- **moonpool-sim**: The shard gate finds a replica's damaged files once ([#535](https://github.com/PierreZ/moonpool/pull/535))
- **moonpool-sim**: Scan sector bitsets by word, keep the trace level hint ([#401](https://github.com/PierreZ/moonpool/pull/401))
- **moonpool-sim**: Timeline capture switch, quiet hot spans, lazy cancel ([#358](https://github.com/PierreZ/moonpool/pull/358))
- **moonpool-journal**: Recycle dead segments, never zero-fill one ([#352](https://github.com/PierreZ/moonpool/pull/352))
- **moonpool-journal**: One durable write per ordered-commit step (RWF_DSYNC) ([#339](https://github.com/PierreZ/moonpool/pull/339))
- **moonpool-sim**: Don't box a scoped task's future twice

### 🚜 Refactor

- Remove moonpool-hyper and moonpool-calibrate ([#600](https://github.com/PierreZ/moonpool/pull/600))
- Remove RPC load balancing, JWT, the IP allow list and the metric query layer ([#540](https://github.com/PierreZ/moonpool/pull/540))
- **moonpool-core**: Files are positioned only, with one FileCursor
- **moonpool-sim**: One drive helper on SimWorld
- Remove the Orleans analysis, unused public items and six numeric assertion macros
- **moonpool-sim**: Move delivery and fault code out of the network engine
- **moonpool-sim**: Split namespace and completion code out of the storage engine
- **moonpool-sim**: Move the run loop out of runner/builder.rs
- **moonpool-sim**: FaultContext::durable_bytes replaces FaultContext::storage
- **moonpool-sim**: Drop the BarrierViolation and SlowDisk mask families
- **moonpool-sim**: Share the connection-fault direction draw
- **moonpool-sim**: Resolve a process-count range with sim_random_range_or_default
- **moonpool-sim**: Drop start_fault_injectors' impossible error path
- **moonpool-sim**: Share one panic_message for task and process panics
- **moonpool-sim**: One chaos-mode dispatch with a documented draw order
- Simplify and factorize every crate ([#274](https://github.com/PierreZ/moonpool/pull/274))
- Delete dead surface, stop the RNG rewind on restart, make numeric casts safe ([#200](https://github.com/PierreZ/moonpool/pull/200))
- **moonpool-sim**: Isolate resource engines
- **moonpool-sim**: Centralize event scheduling
- Move rust crates under crates

### 🧪 Testing

- **moonpool-sim-examples**: Make the journal simulation able to see fsyncgate ([#569](https://github.com/PierreZ/moonpool/pull/569))
- **moonpool-sim**: Switch the shards off by name
- **moonpool-sim**: A second role gets failure domains from its own .cluster() group

### ⚙️ Miscellaneous Tasks

- Bump toolchain, nix inputs and dependencies ([#371](https://github.com/PierreZ/moonpool/pull/371))
- Bump Rust to 1.99 and update the Nix flake

### 📦 Other

- Merge main into fix/replicated-faults-count-wipes
- Bump flake and Rust 1.100.0; pass clippy pedantic with no allows ([#557](https://github.com/PierreZ/moonpool/pull/557))
- Test-only moonpool dependencies carry no version
- Close packaging metadata gaps across the publishable crates
- One shared random stream, plus a madsim-style determinism canary ([#201](https://github.com/PierreZ/moonpool/pull/201))


## [0.8.0] - 2026-07-09

### 🚀 Features

- **moonpool-sim**: Deterministic executor replaces the tokio runtime
- **moonpool-sim**: Correlate disk stall/throttle episodes per process ([#147](https://github.com/PierreZ/moonpool/pull/147))
- **moonpool-sim**: Dynamic disk stall/throttle episodes ([#126](https://github.com/PierreZ/moonpool/pull/126))
- **moonpool-sim**: Consolidate stop conditions into UntilCoverageStable ([#135](https://github.com/PierreZ/moonpool/pull/135))
- **moonpool-sim**: Buggify-driven config-knob value-perturbation ([#125](https://github.com/PierreZ/moonpool/pull/125))
- **moonpool-sim**: Topology/locality failure domains ([#121](https://github.com/PierreZ/moonpool/pull/121))
- **moonpool-sim**: Long-tail latency distribution (exponential/bimodal) for network + storage ([#67](https://github.com/PierreZ/moonpool/pull/67))
- **moonpool-sim**: Partial read delivery in simulated connections ([#66](https://github.com/PierreZ/moonpool/pull/66))
- **moonpool-sim**: Declarative enable_chaos with per-surface swarm/random modes ([#130](https://github.com/PierreZ/moonpool/pull/130))
- **moonpool-sim**: Swarm testing — workload operation-alphabet subsets
- **moonpool-sim**: Per-pair permanent latency (FDB SimClogging)
- **moonpool-sim**: Swarm testing — per-seed fault-family subsets (core)

### 🐛 Bug Fixes

- Address review findings on the executor branch

### 🚜 Refactor

- **moonpool-core**: Select! enters tokio's expansion with a seeded offset
- Migrate select!/pin!/watch off tokio entropy
- **sim**: Extract sim-upgrade helper in SimStorageProvider
- **sim**: Build peer lists in a single pass
- **moonpool-sim**: Make explorer optional and compile the sim to wasm
- **moonpool-sim**: Cross-validate invariants with plain tracing events

### 🧪 Testing

- **moonpool-sim**: Pin seeds in the flaky failure-accounting test
- **moonpool-sim**: Add Tokio provider conformance suite + migration guide

### 📦 Other

- Drop the tokio_unstable requirement


## [0.7.0] - 2026-06-05

### 🚀 Features

- **sim**: Add CoveragePlateau iteration control
- **core**: Make moonpool-core wasm-buildable and abstract TaskProvider JoinHandle
- **sim**: Add SimTime formatter backed by SimulationLayerHandle

### 🐛 Bug Fixes

- **orchestrator**: Deterministic run-phase virtual-time budget to catch self-perpetuating timers
- **sim**: Prevent flaky capture loss in parallel tests
- **rebase**: Reconcile with main's futures::io and CoveragePlateau

### 🚜 Refactor

- **sim**: Plain-tracing capture + rename timelines to trails
- **sim**: Inline trivial run_simulation wrapper
- **core,sim**: Collapse provider getter forwards via macro
- **sim**: Extract init_sim_tracing helper for example binaries
- **core,sim,transport,derive**: Post-migration cleanup of Send-bounded traits
- **core,sim**: Switch trait impls back to async fn syntax
- **sim**: Swap Rc<RefCell<SimInner>> for Arc<RwLock<SimInner>>, spawn_local for spawn
- **sim**: Drop ?Send from Process/Workload/FaultInjector, switch to build()
- **sim**: Drop unused FaultContext::all_ips
- **sim**: Drop duplicate network/sim/types.rs ConnectionState/ListenerState
- **sim**: Drop dead AcceptFuture/SimTcpListener listener_id fields
- **sim**: Drop unused WakerRegistry::connection_wakers
- **sim**: Drop unused EventQueue::peek_earliest
- **sim**: Drop dead ConnectionState/ListenerState fields
- **sim**: Drop unused wake_send_buffer_waiters wrapper
- **sim**: Drop test-only SimulationLayerHandle::snapshot_event_count
- **sim**: Drop misc unused helpers across chaos/observability/topology/tags/storage
- **sim**: Drop unused InMemoryStorage helpers
- **sim**: Drop unused SimulationReport::check, is_success, and ReportCheckError
- **sim**: Drop unused network config helpers and chaos fields
- **sim**: Drop dead SimWorld connection helpers
- **sim**: Drop unused SimulationBuilder helpers
- **core**: Switch StorageFile IO bounds to futures::io
- **core**: Switch NetworkProvider IO bounds to futures::io
- **sim**: Introduce Clock trait, decouple SimTime from layer handle
- **sim**: Replace Timeline + Invariant with tracing-based SimulationLayer

### 🎨 Styling

- Fix clippy warnings for Rust 1.92

### 🧪 Testing

- **workspace**: Migrate tests/examples to Send-bounded traits

### ⚙️ Miscellaneous Tasks

- **workspace**: Enable clippy pedantic and fix all warnings
- **sim**: Drop stale lib.rs doc examples
- Bump Rust toolchain to 1.95.0

### 📦 Other

- Merge pull request #113 from FlorentinDUBOIS/feat/poll-write-vectored


## [0.6.0] - 2026-03-28

### 🚀 Features

- **moonpool-sim**: Add progress milestones and slow seed warnings
- **moonpool-transport**: Add 24 assertions, 2 buggify points, fix invariant reset and queue metrics
- **moonpool-sim**: Emit fault events to timeline from all injection sites
- **moonpool-sim**: Add event timeline API for temporal invariants
- **moonpool-sim**: Per-process storage fault injection ([#70](https://github.com/PierreZ/moonpool/pull/70))

### 🐛 Bug Fixes

- **moonpool-sim, moonpool-transport**: Replace expect()/unwrap() with Result in library code ([#56](https://github.com/PierreZ/moonpool/pull/56))
- Replace Result<T, String> with domain error enums (C-GOOD-ERR) ([#58](https://github.com/PierreZ/moonpool/pull/58))
- **moonpool-sim**: Replace string-based error matching with StorageError type ([#63](https://github.com/PierreZ/moonpool/pull/63))
- Rename get_ prefixed getters to follow C-GETTER convention

### 🚜 Refactor

- **moonpool**: Remove virtual actor system entirely
- **moonpool-sim**: Rework workload lifecycle with event-loop integration ([#52](https://github.com/PierreZ/moonpool/pull/52))

### 🧪 Testing

- **moonpool**: Add TransportTimelineCheck and per-message timeline events


## [0.5.0] - 2026-03-09

### 🚀 Features

- **sim**: Add details parameter to assertion macros for debug context
- **sim**: Add before_iteration hook and clear methods for multi-seed reset
- **sim**: Show per-seed timeline count in Seeds report section
- **sim,transport**: Replace assert_sometimes!(true) with correct assertion macros
- **moonpool-sim**: Add Process trait and reboot mechanics
- **moonpool-sim**: Add colored terminal display for simulation reports
- Extract moonpool-sim-examples crate for focused sancov coverage
- Add cargo xtask sim for running simulation binaries with sancov
- Move simulation tests to per-crate binary targets for sancov compatibility
- **moonpool-explorer**: Add sancov edge coverage to stats and reporting
- **moonpool-sim**: Add ClientId strategy for workload identity assignment

### 🐛 Bug Fixes

- **sim**: Create fresh tokio runtime per iteration for determinism
- **sim,explorer**: Fix TOCTOU race causing duplicate assertion slots
- **sim,explorer**: Fix duplicate assertion slots and false "was never reached" violations
- **moonpool-sim**: Implement graceful reboot, max_dead enforcement, and review fixes
- **moonpool-sim**: Remove redundant ERROR logs from always-type assertion macros

### 🚜 Refactor

- **moonpool-transport**: Migrate server workloads to Process trait

### ⚙️ Miscellaneous Tasks

- Checkpoint to non-deterministic bug


## [0.4.0] - 2026-02-19

### 🚀 Features

- **moonpool**: Replace control-plane test with AWS DynamoDB metastable failure simulation
- **moonpool-sim**: Enrich simulation report with detailed assertions, buckets, and per-seed metrics
- **moonpool-sim**: Add control-plane RPC exploration test
- **moonpool-explorer**: Add coverage-preserving multi-seed exploration
- **moonpool-explorer**: Add multi-core parallel exploration via sliding window fork loop
- **moonpool**: Backport Antithesis assertion suite — 14 macros, rich shared-memory slots
- **moonpool**: Complete Phases 7-10 — exploration tests, fork points, transport + actor workloads
- **moonpool-sim**: Rewrite builder + orchestrator with Workload lifecycle and two-phase chaos/recovery
- **moonpool-sim**: Add SimContext, Workload, FaultInjector, StateHandle, Invariant types
- **moonpool-sim**: Add assert_always!, assert_sometimes!, assert_sometimes_each! macros
- **moonpool-explorer**: Add adaptive forking, 3-level energy budgets, and exploration report
- **moonpool-explorer**: Add fork-based multiverse exploration crate
- **moonpool-sim**: Add RNG call counting and breakpoints
- **sim**: Add hyper HTTP/1.1 example for moonpool-sim
- **sim**: Integrate SimStorageProvider into SimProviders bundle
- **sim**: Implement SimStorageFile async I/O operations
- **sim**: Add SimStorageProvider wrapping WeakSimWorld
- **sim**: Integrate storage simulation into SimWorld
- **sim**: Add StorageOperation events for simulation
- **sim**: Add InMemoryStorage with deterministic fault injection
- **sim**: Add StorageConfiguration for storage simulation
- **core**: Add StorageProvider and StorageFile traits
- **sim**: Add FDB-aligned chaos features and comprehensive documentation

### 🐛 Bug Fixes

- **moonpool**: Fix metastable replay determinism with seeded tokio runtime
- **moonpool-sim**: Decouple assertion violations from workload errors
- **moonpool-sim**: Resolve deadlock in orchestrator when chaos disrupts connect
- **moonpool-explorer**: Set coverage bitmap in assert_sometimes_each, tune exploration configs
- **moonpool-sim**: Exploration tests were silently skipping assertions
- **moonpool-sim**: Trigger shutdown on any workload completion
- **sim**: Implement TCP half-close (FIN) semantics for graceful connection close
- **sim**: Update imports for rand 0.10 API changes

### 📚 Documentation

- Align documentation with current codebase state
- **moonpool-explorer**: Comprehensive rustdoc with glossary, ASCII diagrams, and walkthrough
- Update all READMEs, CLAUDE.md, and rustdoc for 6-crate architecture
- **sim**: Add storage testing patterns and complete doc coverage

### ⚡ Performance

- **moonpool-sim**: Reduce dungeon exploration to HalfCores, update CLAUDE.md

### 🚜 Refactor

- **moonpool-sim**: Use assert_always! for bug reporting in maze and dungeon
- **moonpool-sim**: Make always-assertions non-panicking (Antithesis style)
- **moonpool-sim**: Remove workload_fn, add WorkloadCount, clean up TODOs
- Unify test naming with slow_simulation_ prefix and nextest profiles
- **moonpool**: Port assertion macros, delete StateRegistry/InvariantCheck
- **moonpool**: Comment out old simulation tests for DX redesign
- **core**: Replace SimulationResult with TimeError in TimeProvider
- **sim**: Simplify storage simulation code
- **sim**: Extract storage operations from world.rs

### 🧪 Testing

- **moonpool-sim**: Add dungeon bug replay test
- **moonpool-sim**: Add maze bug replay test
- **sim**: Expand storage simulation test coverage
- **sim**: Add comprehensive storage simulation tests


## [0.3.0] - 2026-01-25

### 🚜 Refactor

- **transport**: Consolidate provider type params into Providers bundle


## [0.2.2] - 2025-12-18

### 🐛 Bug Fixes

- **docs**: Use correct docs.rs metadata keys for tokio_unstable

### 🚜 Refactor

- **sim**: Extract ConnectionReset error helpers in stream.rs
- **sim**: Extract sim_shutdown_error helper in stream.rs
- **sim,transport**: Remove unused dead code
- **sim**: Simplify MetricsCollector with focused helper methods
- **sim**: Extract event processing into focused handler methods
- **sim**: Remove redundant close_connection_graceful method
- **sim**: Reduce WeakSimWorld boilerplate with weak_forward! macro
- **sim**: Consolidate SimWorld constructors into single create() method


## [0.2.1] - 2025-12-04

### 🐛 Bug Fixes

- **docs**: Add docs.rs config and README for each crate


## [0.2.0] - 2025-12-03

### 🐛 Bug Fixes

- Resolve all clippy warnings and rustdoc issues

### 📚 Documentation

- Consolidate markdown docs into Rust doc comments

### 🚜 Refactor

- Reorganize into 4-crate architecture

