//! A daemon that takes commands on a Unix socket, and the command line tool of
//! its host, while faults strike the daemon and its disk.

use async_trait::async_trait;
use futures::io::{AsyncReadExt, AsyncWriteExt};
use moonpool_sim::{
    Attrition, AttritionScope, Chaos, ChaosMode, Process, SimContext, SimulationBuilder,
    SimulationReport, SimulationResult, StorageProvider, TimeProvider, UnixListenerTrait,
    UnixSocketProvider, Workload, assert_always, assert_sometimes,
    network::sim::SimNetworkProvider,
};
use std::{
    io::{self, ErrorKind},
    time::Duration,
};

const SOCKET: &str = "run/control.sock";
/// How long the daemon thinks before it reads a command, and before it answers.
const WORK: Duration = Duration::from_millis(100);
/// How often the tool tries a command, ten times per second. Without a fault
/// the daemon is back in ten seconds.
const PATIENCE: usize = 300;

/// Answers each command with its own bytes, one at a time.
struct Daemon {
    /// Whether it deletes the file that its last run left.
    cleans_up: bool,
}

#[async_trait]
impl Process for Daemon {
    fn name(&self) -> &'static str {
        "daemon"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        ctx.storage().create_dir_all("run").await?;
        if self.cleans_up && ctx.storage().exists(SOCKET).await? {
            ctx.storage().delete(SOCKET).await?;
        }
        let listener = ctx.network().bind_unix(SOCKET).await?;
        loop {
            let mut stream = moonpool_sim::select! {
                biased;
                () = ctx.shutdown().cancelled() => return Ok(()),
                accepted = listener.accept() => accepted?,
            };
            // A command is its length and its bytes.
            let mut len = [0; 4];
            stream.read_exact(&mut len).await?;
            let _ = ctx.time().sleep(WORK).await;
            let mut command = vec![0; u32::from_be_bytes(len) as usize];
            stream.read_exact(&mut command).await?;
            let _ = ctx.time().sleep(WORK).await;
            stream.write_all(&command).await?;
        }
    }
}

/// Runs on the host of the daemon, and gives each command until it is answered.
struct Tool;

impl Tool {
    async fn give(network: &SimNetworkProvider, command: &[u8]) -> io::Result<Vec<u8>> {
        let mut stream = network.connect_unix(SOCKET).await?;
        let len = u32::try_from(command.len()).expect("a short command");
        stream.write_all(&len.to_be_bytes()).await?;
        stream.write_all(command).await?;
        let mut answer = vec![0; command.len()];
        stream.read_exact(&mut answer).await.map(|()| answer)
    }
}

#[async_trait]
impl Workload for Tool {
    fn name(&self) -> &'static str {
        "tool"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let daemon = ctx.topology().all_process_ips()[0]
            .parse()
            .expect("a process has an IP address");
        let network = ctx.network().with_disk_of(daemon);
        for number in 0..60_usize {
            // The longest ones do not fit the buffer of a socket.
            let command = vec![7; number % 8 * 40_000];
            let mut tries = 0;
            loop {
                let error = match Self::give(&network, &command).await {
                    Ok(answer) => {
                        assert_always!(answer == command, "an answer is whole");
                        break;
                    }
                    Err(error) => error,
                };
                tries += 1;
                if tries == PATIENCE {
                    return Err(error.into());
                }
                let failure = error.kind();
                assert_sometimes!(failure == ErrorKind::NotFound, "no file yet");
                assert_sometimes!(failure == ErrorKind::ConnectionRefused, "a stale file");
                assert_sometimes!(failure == ErrorKind::BrokenPipe, "it died while we wrote");
                assert_sometimes!(
                    failure == ErrorKind::ConnectionReset,
                    "it died on our bytes"
                );
                assert_sometimes!(failure == ErrorKind::UnexpectedEof, "it died in its answer");
                let _ = ctx.time().sleep(Duration::from_millis(100)).await;
            }
        }
        Ok(())
    }
}

fn run(cleans_up: bool, seeds: u64) -> SimulationReport {
    let seeds: Vec<u64> = (1..=seeds).collect();
    SimulationBuilder::new()
        .processes(1, move || Box::new(Daemon { cleans_up }))
        .workload_factory(|| Box::new(Tool))
        .enable_chaos([
            Chaos::Network(ChaosMode::Swarm),
            Chaos::Storage(ChaosMode::Swarm),
            Chaos::Cpu(ChaosMode::Swarm),
            Chaos::Attrition {
                config: Attrition {
                    prob_graceful: 0.3,
                    prob_crash: 0.5,
                    prob_wipe: 0.2,
                    recovery_delay_ms: None,
                    grace_period_ms: None,
                    interval_ms: None,
                    scope: AttritionScope::PerProcess,
                },
                mode: ChaosMode::Swarm,
            },
        ])
        .chaos_duration(Duration::from_secs(10))
        .check_determinism()
        .set_iterations(seeds.len())
        .set_debug_seeds(seeds)
        .run()
        .expect("simulation configuration is valid")
}

/// Whatever kills the daemon, its next run listens again, the tool gets every
/// answer, and each seed replays.
#[test]
fn a_daemon_that_deletes_its_stale_socket_always_comes_back() {
    // The rarest failure, a daemon that dies while the tool writes, comes in
    // about one seed of twenty.
    let report = run(true, 64);
    assert_eq!(report.failed_runs, 0, "{report}");
    assert!(report.coverage_violations.is_empty(), "{report}");
}

/// The file of a socket outlives a crash, so a daemon that takes the path for
/// free never comes back.
#[test]
fn a_daemon_that_forgets_its_stale_socket_stays_down() {
    assert!(run(false, 32).failed_runs > 0);
}
