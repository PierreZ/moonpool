//! Hostname resolution as an optional provider capability.
//!
//! [`NetworkProvider::connect`](crate::NetworkProvider::connect) accepts a
//! `host:port` string and resolves it internally, which hides everything a
//! client with its own address policy needs: the full list of addresses, a
//! lookup failure distinct from a connect failure, and a point where a cached
//! answer can be dropped and asked for again. [`Resolver`] exposes exactly
//! that one step.
//!
//! It is deliberately **not** part of the [`Providers`](crate::Providers)
//! bundle: most code never resolves names, and code that does chooses its own
//! resolver alongside its providers. Caching, time-to-live and invalidation
//! policy belong to the caller, not to the resolver.
//!
//! - [`TokioResolver`] (feature `tokio-providers`) asks the operating system through
//!   `tokio::net::lookup_host`.
//! - `moonpool_sim::ScriptedResolver` answers from a table a simulation edits
//!   while it runs, so name changes, lookup failures and cache invalidation are
//!   deterministic.

use std::future::Future;
use std::io;
use std::net::SocketAddr;

/// Resolves a `host:port` target into socket addresses.
///
/// The target has the same shape as the string
/// [`NetworkProvider::connect`](crate::NetworkProvider::connect) takes. A
/// numeric target (`10.0.1.1:4500`, `[::1]:4500`) resolves to itself without a
/// lookup.
///
/// An `Ok` answer is never empty: an implementation reports a name with no
/// address as an error ([`io::ErrorKind::NotFound`]). The order of the
/// addresses is the resolver's; callers that pick one should do so with their
/// own (seeded) randomness.
pub trait Resolver: Clone + Send + Sync + 'static {
    /// Resolve `target` (`host:port`).
    fn resolve(&self, target: &str) -> impl Future<Output = io::Result<Vec<SocketAddr>>> + Send;
}

/// Split `host:port` into its parts, accepting bracketed IPv6 hosts.
///
/// # Errors
///
/// [`io::ErrorKind::InvalidInput`] when the port is missing or not a number,
/// when the host is empty, when the host has only one bracket, or when an
/// unbracketed host contains `:` (an IPv6 host without brackets is
/// ambiguous: `::1:80` can be `::1` port 80 or `::1:80` with no port).
pub fn split_host_port(target: &str) -> io::Result<(&str, u16)> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("resolver target {target:?} is not host:port"),
        )
    };
    let (host, port) = target.rsplit_once(':').ok_or_else(invalid)?;
    let port = port.parse::<u16>().map_err(|_| invalid())?;
    let host = match host.strip_prefix('[') {
        Some(rest) => rest.strip_suffix(']').ok_or_else(invalid)?,
        None => host,
    };
    if host.is_empty() || host.contains(['[', ']']) {
        return Err(invalid());
    }
    // Only a bracketed host can contain ':' (an IPv6 address).
    if host.contains(':') && !target.starts_with('[') {
        return Err(invalid());
    }
    Ok((host, port))
}

/// Production resolver: the operating system's lookup through
/// `tokio::net::lookup_host`.
#[cfg(feature = "tokio-providers")]
#[derive(Debug, Clone, Copy, Default)]
pub struct TokioResolver;

#[cfg(feature = "tokio-providers")]
impl TokioResolver {
    /// Create an operating-system resolver.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[cfg(feature = "tokio-providers")]
impl Resolver for TokioResolver {
    async fn resolve(&self, target: &str) -> io::Result<Vec<SocketAddr>> {
        let addresses: Vec<SocketAddr> = tokio::net::lookup_host(target).await?.collect();
        if addresses.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{target} resolved to no address"),
            ));
        }
        Ok(addresses)
    }
}

/// Production resolver for a thread-per-core runtime (feature `compio-providers`):
/// the operating system's lookup (`getaddrinfo`) on a short-lived helper
/// thread.
///
/// The lookup blocks, so it must not run on the runtime's own thread. The
/// answer comes back over a channel, thus the future is `Send` and does not
/// need a runtime of its own. It runs under compio, Tokio or any executor.
#[cfg(feature = "compio-providers")]
#[derive(Debug, Clone, Copy, Default)]
pub struct CompioResolver;

#[cfg(feature = "compio-providers")]
impl CompioResolver {
    /// Create an operating-system resolver.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[cfg(feature = "compio-providers")]
impl Resolver for CompioResolver {
    async fn resolve(&self, target: &str) -> io::Result<Vec<SocketAddr>> {
        use std::net::ToSocketAddrs as _;

        // A numeric target needs no lookup, so it needs no thread.
        if let Ok(address) = target.parse::<SocketAddr>() {
            return Ok(vec![address]);
        }
        let (answer, answered) = futures::channel::oneshot::channel();
        let owned = target.to_string();
        std::thread::Builder::new()
            .name("moonpool-resolve".into())
            .spawn(move || {
                let found = owned
                    .to_socket_addrs()
                    .map(Iterator::collect::<Vec<SocketAddr>>);
                // The caller may have stopped waiting; nothing to do then.
                let _ = answer.send(found);
            })?;
        let addresses = answered
            .await
            .map_err(|_| io::Error::other("the resolver thread ended without an answer"))??;
        if addresses.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{target} resolved to no address"),
            ));
        }
        Ok(addresses)
    }
}

#[cfg(test)]
mod tests {
    use super::split_host_port;

    #[test]
    fn splits_names_and_bracketed_ipv6() {
        assert_eq!(
            split_host_port("db.example:4500").ok(),
            Some(("db.example", 4500))
        );
        assert_eq!(split_host_port("[::1]:80").ok(), Some(("::1", 80)));
        assert!(split_host_port("no-port").is_err());
        assert!(split_host_port(":80").is_err());
        assert!(split_host_port("host:99999").is_err());
    }

    #[test]
    fn refuses_ambiguous_and_half_bracketed_hosts() {
        assert!(split_host_port("::1:80").is_err(), "IPv6 needs brackets");
        assert!(split_host_port("[host:80").is_err(), "only an open bracket");
        assert!(split_host_port("host]:80").is_err(), "only a close bracket");
        assert!(split_host_port("[::1]x:80").is_err(), "text after bracket");
        assert!(split_host_port("[]:80").is_err(), "empty brackets");
        assert!(split_host_port("[[::1]]:80").is_err(), "nested brackets");
    }

    #[cfg(feature = "compio-providers")]
    #[test]
    fn compio_resolver_answers_a_literal_without_a_lookup() {
        use super::{CompioResolver, Resolver};
        let literal = futures::executor::block_on(CompioResolver::new().resolve("[::1]:4500"));
        assert_eq!(
            literal.ok(),
            Some(vec!["[::1]:4500".parse().expect("literal address")])
        );
    }

    #[cfg(feature = "tokio-providers")]
    #[tokio::test]
    async fn tokio_resolver_answers_literals_and_localhost() {
        use super::{Resolver, TokioResolver};
        let literal = TokioResolver::new().resolve("127.0.0.1:4500").await;
        assert_eq!(
            literal.ok(),
            Some(vec!["127.0.0.1:4500".parse().expect("literal address")])
        );
        let localhost = TokioResolver::new().resolve("localhost:4500").await;
        assert!(localhost.is_ok_and(|addresses| addresses.iter().all(|a| a.port() == 4500)));
        assert!(TokioResolver::new().resolve("missing-port").await.is_err());
    }
}
