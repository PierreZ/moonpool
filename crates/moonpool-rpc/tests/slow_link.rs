//! Real TCP through a proxy that carries a fixed number of bytes per second.
//! A transfer longer than the ping timeout keeps its session, in both
//! directions, as one large frame and as many small ones, and a link that
//! goes dead in the middle of one is still found. A server behind such a
//! link queues no more replies than its budget allows.
//!
//! `moonpool-rpc-sim` has the same contract under simulation, where a write
//! waits for the one before it. Here the kernel's socket buffers hold the
//! bytes, and a ping waits behind all of them.

#![cfg(feature = "prost")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use moonpool_core::TokioProviders;
use moonpool_rpc::security::SecurityConfig;
use moonpool_rpc::{
    AccessClass, ErrorReason, Execution, IncomingRequest, MethodId, PeerPolicy, RpcConfig,
    RpcDriver, RpcHandle, RpcMethod, SchemaVersion, ServiceRef,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

const BYTES_PER_SECOND: u32 = 1_000_000;
/// Three seconds on the link, three times the ping timeout.
const TRANSFER: usize = 3_000_000;
const PING_TIMEOUT: Duration = Duration::from_secs(1);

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
    const METHOD: MethodId = MethodId::new(0x0901);
    const SCHEMA: SchemaVersion = SchemaVersion::new(1);
    const NAME: &'static str = "slow_link.transfer";
}

fn config() -> RpcConfig {
    RpcConfig {
        security: SecurityConfig::trusted_network(),
        max_frame_bytes: 16 << 20,
        peer: PeerPolicy {
            ping_interval: Duration::from_millis(250),
            ping_timeout: PING_TIMEOUT,
            ..PeerPolicy::default()
        },
        ..RpcConfig::default()
    }
}

/// Carry one direction at `bytes_per_second` until `dead`, then hold the
/// sockets open and carry nothing.
async fn carry(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    dead: Arc<AtomicBool>,
    bytes_per_second: u32,
) {
    let mut chunk = vec![0; 20_000];
    let mut free_at = tokio::time::Instant::now();
    while let Ok(read) = from.read(&mut chunk).await {
        if dead.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        if read == 0 || to.write_all(&chunk[..read]).await.is_err() {
            return;
        }
        let bytes = u32::try_from(read).expect("a chunk is small");
        let cost = Duration::from_secs(1) * bytes / bytes_per_second;
        free_at = free_at.max(tokio::time::Instant::now()) + cost;
        tokio::time::sleep_until(free_at).await;
    }
}

/// A slow link in front of `to`, and its address.
async fn slow_link(to: SocketAddr, dead: Arc<AtomicBool>, bytes_per_second: u32) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("bound");
    tokio::spawn(async move {
        while let Ok((near, _)) = listener.accept().await {
            let Ok(far) = TcpStream::connect(to).await else {
                continue;
            };
            let (near_read, near_write) = near.into_split();
            let (far_read, far_write) = far.into_split();
            tokio::spawn(carry(near_read, far_write, dead.clone(), bytes_per_second));
            tokio::spawn(carry(far_read, near_write, dead.clone(), bytes_per_second));
        }
    });
    address
}

#[derive(Clone, Copy, Debug)]
struct Case {
    /// The requests carry the bytes; else the replies do.
    upload: bool,
    /// The client listens too.
    client_listens: bool,
    /// How many calls at once share [`TRANSFER`].
    calls: usize,
    /// The link dies after this long.
    dies_after: Option<Duration>,
}

/// A server behind a slow link that answers each request with the bytes it
/// wants.
async fn serve(
    config: RpcConfig,
    dead: Arc<AtomicBool>,
    bytes_per_second: u32,
) -> (
    RpcHandle<TokioProviders>,
    tokio::task::JoinHandle<std::io::Error>,
    ServiceRef<Transfer>,
) {
    // The server advertises the link, so its address is needed first.
    let reserved = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let server_address = reserved.local_addr().expect("bound");
    drop(reserved);
    let link = slow_link(server_address, dead, bytes_per_second).await;
    let server_config = RpcConfig {
        advertised_address: Some(link),
        ..config
    };
    let (driver, server) = RpcDriver::listen(
        TokioProviders::new(),
        &server_address.to_string(),
        server_config,
    )
    .await
    .expect("listen");
    let server_driver = tokio::spawn(driver.run());
    let (service, mut requests) = server
        .register::<Transfer>(AccessClass::Public)
        .expect("register");
    tokio::spawn(async move {
        while let Some(IncomingRequest { request, reply }) = requests.recv().await {
            let want = usize::try_from(request.want).expect("a small reply");
            let _ = reply.send(&Blob {
                want: 0,
                data: vec![7; want],
            });
        }
    });
    (server, server_driver, service)
}

async fn run(case: Case) {
    let dead = Arc::new(AtomicBool::new(false));
    let (server, server_driver, service) = serve(config(), dead.clone(), BYTES_PER_SECOND).await;
    let (driver, client) = if case.client_listens {
        RpcDriver::listen(TokioProviders::new(), "127.0.0.1:0", config())
            .await
            .expect("listen")
    } else {
        RpcDriver::client_only(TokioProviders::new(), config()).expect("valid config")
    };
    let client_driver = tokio::spawn(driver.run());

    let size = TRANSFER / case.calls;
    let blob = Blob {
        want: if case.upload { 0 } else { size as u64 },
        data: vec![1; if case.upload { size } else { 0 }],
    };
    let bound = service.bind(&client);
    let started = Instant::now();
    let mut calls = JoinSet::new();
    for _ in 0..case.calls {
        let (bound, blob) = (bound.clone(), blob.clone());
        calls.spawn(async move { bound.try_get_reply(&blob).await });
    }
    if let Some(after) = case.dies_after {
        tokio::time::sleep(after).await;
        dead.store(true, Ordering::Relaxed);
    }
    let outcomes = tokio::time::timeout(Duration::from_secs(30), calls.join_all())
        .await
        .unwrap_or_else(|_| panic!("{case:?} hangs"));
    let took = started.elapsed();
    let timeouts = client.stats().expect("running").ping_timeouts
        + server.stats().expect("running").ping_timeouts;
    for outcome in outcomes {
        if case.dies_after.is_some() {
            let error = outcome.expect_err("the link is dead");
            assert_eq!(error.reason(), &ErrorReason::Disconnected, "{case:?}");
        } else if let Err(error) = outcome {
            panic!("{case:?} failed after {took:?}: {error:?}");
        }
    }
    if case.dies_after.is_some() {
        assert!(timeouts > 0, "{case:?}: a ping found the dead link");
    } else {
        assert!(took > PING_TIMEOUT * 2, "{case:?} took only {took:?}");
        assert_eq!(timeouts, 0, "{case:?}");
    }
    server_driver.abort();
    client_driver.abort();
}

async fn run_all(cases: impl IntoIterator<Item = Case>) {
    let mut running = JoinSet::new();
    for case in cases {
        running.spawn(run(case));
    }
    while let Some(done) = running.join_next().await {
        if let Err(error) = done {
            std::panic::resume_unwind(error.into_panic());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transfer_longer_than_the_ping_timeout_keeps_its_session() {
    let mut cases = Vec::new();
    for upload in [false, true] {
        for client_listens in [false, true] {
            for calls in [1, 100] {
                cases.push(Case {
                    upload,
                    client_listens,
                    calls,
                    dies_after: None,
                });
            }
        }
    }
    run_all(cases).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_that_dies_inside_a_frame_is_found() {
    run_all([false, true].map(|upload| Case {
        upload,
        client_listens: false,
        calls: 1,
        dies_after: Some(Duration::from_millis(1_500)),
    }))
    .await;
}

/// A caller that asks faster than its link carries the replies does not make
/// the server hold them all: over the reply budget its next requests are
/// refused, and never run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_replies_stay_near_their_budget() {
    const REPLY: u64 = 1_000_000;
    const BUDGET: u64 = 4 * REPLY;
    const CALLS: usize = 60;
    let mut limited = config();
    limited.limits.max_reply_bytes_per_connection = BUDGET;
    let (server, _server_driver, service) =
        serve(limited, Arc::new(AtomicBool::new(false)), 20_000_000).await;
    let (driver, client) =
        RpcDriver::client_only(TokioProviders::new(), config()).expect("valid config");
    tokio::spawn(driver.run());

    let bound = service.bind(&client);
    let mut calls = JoinSet::new();
    let mut most = 0;
    for call in 1..=CALLS {
        let bound = bound.clone();
        calls.spawn(async move {
            let blob = Blob {
                want: REPLY,
                data: Vec::new(),
            };
            bound.try_get_reply(&blob).await
        });
        // The next request comes once this one is answered or refused, so
        // at most one reply can go over the budget.
        let stats = loop {
            let stats = server.stats().expect("running");
            if stats.replies_sent == call as u64 {
                break stats;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        most = most.max(stats.queued_reply_bytes);
    }
    let outcomes = tokio::time::timeout(Duration::from_secs(30), calls.join_all())
        .await
        .expect("every call ends");

    // Whole frames count, so a reply is a little larger than its data. The
    // refusals wait in the same queue.
    assert!(
        most <= BUDGET + REPLY + 10_000,
        "{most} bytes of replies queued"
    );
    let refused = outcomes.iter().filter_map(|outcome| outcome.as_ref().err());
    let mut refusals = 0;
    for error in refused {
        assert_eq!(*error.reason(), ErrorReason::Overloaded);
        assert_eq!(error.execution(), Execution::NotAdmitted);
        refusals += 1;
    }
    assert!(refusals > 0, "no request was refused");
    assert!(refusals < CALLS, "every request was refused");
    let stats = server.stats().expect("running");
    assert_eq!(stats.reply_byte_refusals, refusals as u64);
    assert_eq!(stats.queued_reply_bytes, 0, "every reply left");
}
