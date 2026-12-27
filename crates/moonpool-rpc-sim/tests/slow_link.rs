//! Large frames on a slow link. A frame that takes longer than the ping
//! timeout keeps its session, in both directions, and a link that goes dead
//! in the middle of one is still found.
//!
//! The simulated network has latency but no bandwidth, so the link's speed
//! is a session upgrade ([`SlowWire`]) that paces what each side writes. A
//! write waits for the ones before it, as on a full socket: a ping sits
//! behind the frame that is going out.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::io::{AsyncRead, AsyncWrite};
use moonpool_rpc::security::SecurityConfig;
use moonpool_rpc::{
    Acceptor, AccessClass, Connector, ErrorReason, IncomingRequest, MethodId, PeerContext,
    RpcConfig, RpcDriver, RpcHandle, RpcMethod, RpcStats, SchemaVersion, ServiceRef,
};
use moonpool_sim::{
    Process, RandomProvider, SimContext, SimProviders, SimulationBuilder, SimulationError,
    SimulationResult, TimeProvider, Workload, assert_always, assert_sometimes,
};

const LINK_KEY: &str = "slow_link.link";
const REF_KEY: &str = "slow_link.ref";
/// The server's counters, published every [`TICK`].
const SERVER_STATS_KEY: &str = "slow_link.server.stats";
/// How often a paced write lets bytes through.
const TICK: Duration = Duration::from_millis(20);

/// The link of one run, shared by both ends.
#[derive(Clone)]
struct Link {
    bytes_per_second: usize,
    /// Nothing passes any more, and nobody is told.
    dead: Arc<AtomicBool>,
}

#[derive(Clone)]
struct SlowWire {
    link: Link,
    providers: SimProviders,
}

struct SlowStream<S> {
    inner: S,
    wire: SlowWire,
    /// The wait for the room of the next write.
    wait: Option<BoxFuture<'static, ()>>,
}

impl SlowWire {
    fn wrap<S>(&self, inner: S, peer: &str) -> (SlowStream<S>, PeerContext) {
        let stream = SlowStream {
            inner,
            wire: self.clone(),
            wait: None,
        };
        (stream, PeerContext::new(peer))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Connector<S> for SlowWire {
    type Stream = SlowStream<S>;

    fn connect(
        &self,
        stream: S,
        peer: &str,
    ) -> impl Future<Output = io::Result<(Self::Stream, PeerContext)>> {
        std::future::ready(Ok(self.wrap(stream, peer)))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Acceptor<S> for SlowWire {
    type Stream = SlowStream<S>;

    fn accept(
        &self,
        stream: S,
        peer: &str,
    ) -> impl Future<Output = io::Result<(Self::Stream, PeerContext)>> {
        std::future::ready(Ok(self.wrap(stream, peer)))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for SlowStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for SlowStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Some(wait) = &mut self.wait {
            if wait.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            self.wait = None;
        }
        if self.wire.link.dead.load(Ordering::Relaxed) {
            // The bytes leave this side and arrive nowhere.
            return Poll::Ready(Ok(buf.len()));
        }
        let per_tick = (self.wire.link.bytes_per_second / 50).max(1);
        let take = buf.len().min(per_tick);
        let poll = Pin::new(&mut self.inner).poll_write(cx, &buf[..take]);
        if let Poll::Ready(Ok(_)) = &poll {
            let providers = self.wire.providers.clone();
            self.wait = Some(Box::pin(async move {
                let _ = moonpool_sim::Providers::time(&providers).sleep(TICK).await;
            }));
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct Blob {
    /// The bytes the reply must carry.
    #[prost(uint64, tag = "1")]
    want: u64,
    #[prost(bytes = "vec", tag = "2")]
    data: Vec<u8>,
}

struct Transfer;

impl RpcMethod for Transfer {
    type Request = Blob;
    type Reply = Blob;
    const METHOD: MethodId = MethodId::new(0x0900);
    const SCHEMA: SchemaVersion = SchemaVersion::new(1);
    const NAME: &'static str = "slow_link.transfer";
}

fn failed(what: &str, error: impl std::fmt::Display) -> SimulationError {
    SimulationError::InvalidState(format!("{what}: {error}"))
}

/// The default timing, and frames of up to 1 MiB.
fn config() -> RpcConfig {
    RpcConfig {
        security: SecurityConfig::trusted_network(),
        ..RpcConfig::default()
    }
}

struct Server;

#[async_trait]
impl Process for Server {
    fn name(&self) -> &'static str {
        "server"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let link = loop {
            if let Some(link) = ctx.state().get::<Link>(LINK_KEY) {
                break link;
            }
            let _ = ctx.time().sleep(TICK).await;
        };
        let wire = SlowWire {
            link,
            providers: ctx.providers().clone(),
        };
        let address = format!("{}:4500", ctx.my_ip());
        let (driver, rpc) =
            RpcDriver::listen_with(ctx.providers().clone(), &address, config(), wire)
                .await
                .map_err(|error| failed("listen", error))?;
        let (reference, mut requests) = rpc
            .register::<Transfer>(AccessClass::Public)
            .map_err(|error| failed("register", error))?;
        ctx.state().publish(REF_KEY, reference.to_bytes());
        let serve = async {
            while let Some(IncomingRequest { request, reply }) = requests.recv().await {
                let want = usize::try_from(request.want).unwrap_or(0);
                let _ = reply.send(&Blob {
                    want: request.data.len() as u64,
                    data: vec![7; want],
                });
            }
        };
        let report = async {
            while ctx.time().sleep(TICK).await.is_ok() {
                if let Some(stats) = rpc.stats() {
                    ctx.state().publish(SERVER_STATS_KEY, stats);
                }
            }
        };
        moonpool_sim::select! {
            error = driver.run() => Err(failed("driver", error)),
            () = serve => Ok(()),
            () = report => Ok(()),
            () = ctx.shutdown().cancelled() => Ok(()),
        }
    }
}

/// Whether the link gets free. A ping or a pong can still wait for the room of
/// the next tick, so it is free in a moment, not at once.
async fn soon_free(ctx: &SimContext, rpc: &RpcHandle<SimProviders>, server: SocketAddr) -> bool {
    let mut free = false;
    for _ in 0..10 {
        free |= rpc.moving(server).is_none();
        let _ = ctx.time().sleep(TICK).await;
    }
    free
}

/// The link dies inside a frame, or before one: the handle says after a
/// ping interval that nothing moves, and the session ends in a few seconds.
async fn link_dies(
    ctx: &SimContext,
    rpc: &RpcHandle<SimProviders>,
    reference: &ServiceRef<Transfer>,
    link: &Link,
    injected: &impl Fn() -> u64,
) {
    let random = ctx.random();
    let client = reference.bind(rpc);
    let server = reference.endpoint().address();
    let upload = random.random_bool(0.5);
    let blob = Blob {
        want: if upload { 0 } else { 900_000 },
        data: vec![1; if upload { 900_000 } else { 0 }],
    };
    let cut_after = Duration::from_millis(random.random_range(0..900));
    let cut = async {
        let _ = ctx.time().sleep(cut_after).await;
        link.dead.store(true, Ordering::Relaxed);
        let died = ctx.time().now();
        // The session is still open: only the silence says it.
        let _ = ctx.time().sleep(config().peer.ping_interval * 3 / 2).await;
        assert_always!(
            rpc.moving(server).is_none(),
            "a silent link carries no transfer, also inside a frame"
        );
        died
    };
    let injected_before = injected();
    let (outcome, died) = futures::join!(client.try_get_reply(&blob), cut);
    let found = ctx.time().now().saturating_sub(died);
    let _ = ctx.time().sleep(TICK * 2).await;
    assert_always!(
        matches!(&outcome, Err(error) if *error.reason() == ErrorReason::Disconnected)
            || injected() > injected_before,
        "a dead link ends the session"
    );
    // A wait in progress that saw bytes, a jittered interval and a
    // whole ping timeout.
    assert_always!(
        found <= Duration::from_secs(7),
        "a dead link is found in a few seconds"
    );
}

struct Client;

#[async_trait]
impl Workload for Client {
    fn name(&self) -> &'static str {
        "client"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let random = ctx.random();
        let link = Link {
            bytes_per_second: random.random_range(50_000..500_000),
            dead: Arc::default(),
        };
        ctx.state().publish(LINK_KEY, link.clone());
        let reference = loop {
            if let Some(bytes) = ctx.state().get::<Vec<u8>>(REF_KEY) {
                break ServiceRef::<Transfer>::from_bytes(&bytes)
                    .map_err(|error| failed("reference", error))?;
            }
            let _ = ctx.time().sleep(TICK).await;
        };
        let providers = ctx.providers().clone();
        let wire = SlowWire {
            link: link.clone(),
            providers: providers.clone(),
        };
        // A runtime that listens shares its session with the server, which
        // then may ping on it too.
        let (driver, rpc) = if random.random_bool(0.5) {
            let address = format!("{}:4501", ctx.my_ip());
            RpcDriver::listen_with(providers, &address, config(), wire).await
        } else {
            RpcDriver::client_only_with(providers, config(), wire)
        }
        .map_err(|error| failed("client runtime", error))?;
        let client = reference.bind(&rpc);
        let server = reference.endpoint().address();

        // A counter, summed over both runtimes.
        let both = |counter: fn(&RpcStats) -> u64| {
            rpc.stats().as_ref().map_or(0, counter)
                + ctx
                    .state()
                    .get::<RpcStats>(SERVER_STATS_KEY)
                    .as_ref()
                    .map_or(0, counter)
        };
        // The faults that moonpool-rpc injects itself fail a call too.
        let injected = || both(|stats| stats.injected_overloads + stats.injected_request_cuts);

        let calls = async {
            for _ in 0..4 {
                let size = random.random_range(200_000..1_000_000_usize);
                let upload = random.random_bool(0.5);
                let blob = Blob {
                    want: if upload { 0 } else { size as u64 },
                    data: vec![1; if upload { size } else { 0 }],
                };
                let sent = ctx.time().now();
                let injected_before = injected();
                // What the handle says of the transfer while it runs: a count
                // that grows, or nothing.
                let mut counts = Vec::new();
                let watch = async {
                    loop {
                        let _ = ctx.time().sleep(TICK).await;
                        counts.extend(rpc.moving(server));
                    }
                };
                let outcome = moonpool_sim::select! {
                    biased;
                    outcome = client.try_get_reply(&blob) => outcome,
                    () = watch => unreachable!("the watch has no end"),
                };
                let took = ctx.time().now().saturating_sub(sent);
                // The server publishes its counters once more.
                let _ = ctx.time().sleep(TICK * 2).await;
                let slow = took > config().peer.ping_timeout * 2;
                assert_sometimes!(slow && upload, "a request outlasted the ping timeout");
                assert_sometimes!(slow && !upload, "a reply outlasted the ping timeout");
                assert_always!(
                    outcome.is_ok() || injected() > injected_before,
                    "a slow transfer completes",
                    { "upload" => upload, "size" => size, "took" => format!("{took:?}"),
                      "rate" => link.bytes_per_second,
                      "error" => format!("{:?}", outcome.as_ref().err()) }
                );
                if outcome.is_ok() {
                    assert_always!(
                        counts.is_sorted(),
                        "the bytes of a transfer under way only grow"
                    );
                    // The pace alone gives a transfer ten ticks or more.
                    assert_always!(
                        size < link.bytes_per_second || !counts.is_empty(),
                        "a transfer of a second is seen on its way"
                    );
                    assert_always!(
                        soon_free(ctx, &rpc, server).await,
                        "nothing is on its way once the reply is in"
                    );
                }
                let pause = Duration::from_millis(random.random_range(0..3000));
                let _ = ctx.time().sleep(pause).await;
            }
            let timeouts = both(|stats| stats.ping_timeouts);
            assert_always!(
                timeouts == 0,
                "no ping timed out on a link that carries bytes"
            );

            link_dies(ctx, &rpc, &reference, &link, &injected).await;
            Ok(())
        };
        moonpool_sim::select! {
            error = driver.run() => Err(failed("driver", error)),
            done = calls => done,
        }
    }
}

#[test]
fn a_large_frame_on_a_slow_link_keeps_its_session() {
    let report = SimulationBuilder::new()
        .processes(1, || Box::new(Server))
        .workload_factory(|| Box::new(Client))
        .check_determinism()
        .set_iterations(40)
        .run()
        .expect("simulation configuration is valid");
    report.eprint();
    assert!(
        report.seeds_failing.is_empty() && report.assertion_violations.is_empty(),
        "failing seeds {:?}: {:?}",
        report.seeds_failing,
        report.assertion_violations
    );
    for required in [
        "a request outlasted the ping timeout",
        "a reply outlasted the ping timeout",
    ] {
        assert!(report.reached(required), "never happened: {required}");
    }
}
