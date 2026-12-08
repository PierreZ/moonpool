# Using moonpool-sim Standalone
<!-- toc -->

**moonpool-sim is a standalone simulation engine.** It does not ask you to
adopt an actor system or an RPC framework. Provider traits, chaos injection,
assertions and fork-based exploration work with the protocol your application
already speaks: raw TCP, HTTP/1 through hyper, axum behind hyper, or a service
whose database boundary is a trait with an in-memory fake behind it.

Most teams do not design a new networking stack. They run services behind a
load balancer, call databases, and ship features. Moonpool takes control of the
runtime boundaries (time, tasks, sockets, randomness, files) and leaves the
application code recognizable.

## The Technical Foundation

One trait bound makes this possible. It lives in `moonpool-core`:

```rust
pub trait NetworkProvider: Clone + Send + Sync + 'static {
    type TcpStream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    // bind, connect
}
```

`AsyncRead` and `AsyncWrite` here are the runtime-agnostic `futures::io`
traits. `SimTcpStream` implements them, and so does the `Compat`-wrapped
`tokio::net::TcpStream` that `TokioNetworkProvider` hands out in production.
Any library that reads and writes through trait-based I/O can therefore sit on
top of a simulated stream. hyper 1.x defines its own `rt::Read` and
`rt::Write` traits. The axum example of `moonpool-sim-examples` has a small
adapter, `HyperIo`, that implements them over the futures-io shape.

> **Warning: hyper is not deterministic.** hyper and axum were not written for
> a deterministic simulation, and moonpool does not control everything they
> do. A seed of a hyper run may not replay exactly. For this reason moonpool
> publishes no hyper integration: the adapter is example code that you copy.
> For calls between your own processes, use
> [moonpool-rpc](../part4-networking/01-simulating-network.md).

This is a design choice, not luck. The provider traits match the shape the
tokio ecosystem already uses so that existing libraries need no fork.

## Example: HTTP Over Simulated TCP

A hyper HTTP/1.1 server runs with no change over simulated TCP with network
chaos. The server process is short:

```rust
#[async_trait]
impl Process for HyperServer {
    fn name(&self) -> &'static str { "server" }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let listener = ctx.network().bind(ctx.my_ip()).await?;

        // moonpool's select!, not tokio's. `biased;` because shutdown is a
        // guard on the accept, not a peer racing it.
        let (stream, _addr) = moonpool_sim::select! {
            biased;
            result = listener.accept() => result?,
            () = ctx.shutdown().cancelled() => return Ok(()),
        };

        // SimTcpStream is futures-io; HyperIo presents it as hyper IO.
        let io = HyperIo::new(stream);
        hyper::server::conn::http1::Builder::new()
            .serve_connection(io, service_fn(handle_request))
            .await?;
        Ok(())
    }
}
```

From hyper's point of view nothing changed. The HTTP parser, chunked encoding,
keep-alive logic and content-length checks all run for real, over a network
that delays, drops and corrupts bytes.

The client side mirrors it: `ctx.network().connect(addr)`, wrap the stream in
`HyperIo`, hand it to `hyper::client::conn::http1::handshake`. The result is
real request and response cycles over a network that tries to break them.

## Spawning Inside a Simulation

The simulation is **single-threaded by construction**. Every iteration runs on
the [deterministic executor](../part2-foundations/11-executor.md), so every
spawned task runs on the one OS thread that steps the event queue. Determinism
depends on it.

The types that cross trait boundaries are `Send + 'static`: the provider
traits, `SimTcpStream`, `Process`, `Workload` and the `SimContext` you receive.
Application state can use `Arc<RwLock<…>>`, `DashMap` or `Arc<AtomicBool>`
without ceremony. There are two ways to spawn:

```rust
// Through the provider seam. The same call lands on tokio in production
// and on the deterministic executor in simulation.
ctx.task()
    .spawn_task("serve-one", async move { serve_one(stream).await })
    .detach();

// Directly on the executor, for test-only code.
let handle = moonpool_sim::executor::spawn("serve-one", async move {
    serve_one(stream).await
});
```

Prefer `ctx.task().spawn_task(name, future)`. The name shows up when you debug
a seed, and the code stays runnable on `TokioProviders` later.

**Do not use `tokio::spawn`, `tokio::task::spawn_local` or a `LocalSet`.**
There is no tokio runtime inside a simulation. A bare `tokio::spawn` panics,
and `spawn_local` has no `LocalSet` to attach to. When you reach for a `!Send`
workaround, you have left the supported path.

One case still bites. Some third-party connection futures are `!Send` for
reasons unrelated to moonpool. hyper's HTTP/1 `Connection` is the canonical
example: its state machine holds internal `Rc<…>` cells. You cannot spawn it
on any Send-bounded executor, moonpool's included. The fix is to **drive it
inline** next to your other work:

```rust
let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;

// hyper's HTTP/1 connection future is !Send by its own design.
// Race it against the requests instead of spawning it.
moonpool_sim::select! {
    biased;
    result = send_requests(&mut sender) => result?,
    () = conn => {}
}
```

That is a hyper HTTP/1 decision, not a moonpool constraint.

## What This Means For You

If your application talks through trait-based I/O, you can simulate it. With
a library that was not written for a deterministic simulation, such as hyper,
expect less: the run finds bugs, but a seed may not replay exactly. The procedure is:

1. Define a `Process` that binds a listener and serves connections.
2. Define a `Workload` that connects, sends requests and checks the answers.
3. Replace each external dependency with a trait and a fake
   ([Where to Draw the Line](./02-mock-boundaries.md)).
4. Wire them together with `SimulationBuilder`.
5. Run many seeds with chaos enabled.

[Wiring a Web Service](./03-wiring-a-web-service.md) walks through all five
steps with axum. No new programming model is required. Your existing handlers
run over a network that tries to break them.
