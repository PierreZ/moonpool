//! A flipped bit in the header of a frame. Most flips fail the checksum at
//! once. A flip that makes the length larger, below the frame limit, must
//! end the session at once too: without the length guard of protocol
//! version 3 the frame waits for bytes that belong to the frames behind it,
//! swallows them all, and the session that delivers nothing looks alive,
//! because its bytes keep arriving.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::io::{AsyncRead, AsyncWrite};
use futures::stream::FuturesUnordered;
use moonpool_rpc::security::SecurityConfig;
use moonpool_rpc::{
    Acceptor, AccessClass, Connector, IncomingRequest, MethodId, PeerContext, RpcConfig, RpcDriver,
    RpcMethod, SchemaVersion, ServiceRef,
};
use moonpool_sim::{
    Process, RandomProvider, SimContext, SimulationBuilder, SimulationError, SimulationResult,
    TimeProvider, Workload, assert_always, assert_sometimes,
};

const FLIPS_KEY: &str = "corrupt_length.flips";
const REF_KEY: &str = "corrupt_length.ref";
/// The pause between two calls.
const BEAT: Duration = Duration::from_millis(50);
/// How long no call may complete around a flip: a reconnect with its
/// backoff, far below the time to fill a corrupt length.
const LONGEST_GAP: Duration = Duration::from_secs(5);

/// The bit to flip in the next frame of each side, 0 when there is none:
/// one more than its place in the header.
#[derive(Clone, Default)]
struct Flips {
    server: Arc<AtomicU64>,
    client: Arc<AtomicU64>,
}

/// Flips the drawn bit in the next frame that this side writes. A frame of
/// this test is one write, so its header starts the write.
#[derive(Clone)]
struct FlippingWire(Arc<AtomicU64>);

struct FlippingStream<S> {
    inner: S,
    flip: Arc<AtomicU64>,
    /// The `Hello` left: it is not guarded, and the handshake timeout
    /// covers it.
    open: bool,
}

impl FlippingWire {
    fn wrap<S>(&self, inner: S, peer: &str) -> (FlippingStream<S>, PeerContext) {
        let stream = FlippingStream {
            inner,
            flip: Arc::clone(&self.0),
            open: false,
        };
        (stream, PeerContext::new(peer))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Connector<S> for FlippingWire {
    type Stream = FlippingStream<S>;

    fn connect(
        &self,
        stream: S,
        peer: &str,
    ) -> impl Future<Output = io::Result<(Self::Stream, PeerContext)>> {
        std::future::ready(Ok(self.wrap(stream, peer)))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Acceptor<S> for FlippingWire {
    type Stream = FlippingStream<S>;

    fn accept(
        &self,
        stream: S,
        peer: &str,
    ) -> impl Future<Output = io::Result<(Self::Stream, PeerContext)>> {
        std::future::ready(Ok(self.wrap(stream, peer)))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for FlippingStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for FlippingStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let bit = self.flip.load(Ordering::Relaxed);
        if bit == 0 || !self.open {
            let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
            self.open |= matches!(poll, Poll::Ready(Ok(_)));
            return poll;
        }
        let mut copy = buf.to_vec();
        let place = usize::try_from(bit - 1).unwrap_or(0);
        if let Some(byte) = copy.get_mut(place / 8) {
            *byte ^= 1 << (place % 8);
        }
        let poll = Pin::new(&mut self.inner).poll_write(cx, &copy);
        if matches!(poll, Poll::Ready(Ok(_))) {
            self.flip.store(0, Ordering::Relaxed);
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
struct Beat {
    #[prost(bytes = "vec", tag = "1")]
    data: Vec<u8>,
}

struct Echo;

impl RpcMethod for Echo {
    type Request = Beat;
    type Reply = Beat;
    const METHOD: MethodId = MethodId::new(0x0901);
    const SCHEMA: SchemaVersion = SchemaVersion::new(1);
    const NAME: &'static str = "corrupt_length.echo";
}

fn failed(what: &str, error: impl std::fmt::Display) -> SimulationError {
    SimulationError::InvalidState(format!("{what}: {error}"))
}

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
        let flips = loop {
            if let Some(flips) = ctx.state().get::<Flips>(FLIPS_KEY) {
                break flips;
            }
            let _ = ctx.time().sleep(BEAT).await;
        };
        let address = format!("{}:4500", ctx.my_ip());
        let wire = FlippingWire(flips.server);
        let (driver, rpc) =
            RpcDriver::listen_with(ctx.providers().clone(), &address, config(), wire)
                .await
                .map_err(|error| failed("listen", error))?;
        let (reference, mut requests) = rpc
            .register::<Echo>(AccessClass::Public)
            .map_err(|error| failed("register", error))?;
        ctx.state().publish(REF_KEY, reference.to_bytes());
        let serve = async {
            while let Some(IncomingRequest { request, reply }) = requests.recv().await {
                let _ = reply.send(&request);
            }
        };
        moonpool_sim::select! {
            error = driver.run() => Err(failed("driver", error)),
            () = serve => Ok(()),
            () = ctx.shutdown().cancelled() => Ok(()),
        }
    }
}

struct Client;

#[async_trait]
impl Workload for Client {
    fn name(&self) -> &'static str {
        "client"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let random = ctx.random();
        let flips = Flips::default();
        ctx.state().publish(FLIPS_KEY, flips.clone());
        let reference = loop {
            if let Some(bytes) = ctx.state().get::<Vec<u8>>(REF_KEY) {
                break ServiceRef::<Echo>::from_bytes(&bytes)
                    .map_err(|error| failed("reference", error))?;
            }
            let _ = ctx.time().sleep(BEAT).await;
        };
        let wire = FlippingWire(Arc::clone(&flips.client));
        let (driver, rpc) = RpcDriver::client_only_with(ctx.providers().clone(), config(), wire)
            .map_err(|error| failed("client runtime", error))?;
        let client = reference.bind(&rpc);

        let calls = async {
            let mut pending = FuturesUnordered::new();
            let mut completed = ctx.time().now();
            for round in 0..600_u32 {
                // Every ten seconds, one flip in the guard or the length.
                if round % 200 == 100 {
                    let upload = random.random_bool(0.5);
                    let bit = random.random_range(0..64_u64);
                    let side = if upload { &flips.client } else { &flips.server };
                    side.store(bit + 1, Ordering::Relaxed);
                    assert_sometimes!(upload, "a request header was corrupted");
                    assert_sometimes!(!upload, "a reply header was corrupted");
                }
                let beat = Beat {
                    data: vec![1; random.random_range(1..400)],
                };
                let client = &client;
                pending.push(async move { client.try_get_reply(&beat).await.is_ok() });
                let pause = ctx.time().sleep(BEAT);
                futures::pin_mut!(pause);
                loop {
                    moonpool_sim::select! {
                        _ = &mut pause => break,
                        Some(done) = pending.next() => {
                            if done {
                                completed = ctx.time().now();
                            }
                        }
                    }
                }
                let gap = ctx.time().now().saturating_sub(completed);
                assert_always!(
                    gap <= LONGEST_GAP,
                    "calls complete again soon after a corrupt frame header"
                );
            }
            Ok(())
        };
        moonpool_sim::select! {
            error = driver.run() => Err(failed("driver", error)),
            done = calls => done,
        }
    }
}

#[test]
fn a_corrupt_frame_header_ends_the_session_at_once() {
    let report = SimulationBuilder::new()
        .processes(1, || Box::new(Server))
        .workload_factory(|| Box::new(Client))
        .check_determinism()
        .set_iterations(12)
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
        "a request header was corrupted",
        "a reply header was corrupted",
    ] {
        assert!(report.reached(required), "never happened: {required}");
    }
}
