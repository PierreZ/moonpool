//! Per-runtime environmental fixtures for the conformance contracts.
//!
//! The contract bodies are identical across providers; the only things that
//! genuinely differ between a real Tokio runtime and the simulation are
//! network addressing and storage paths. `Fixtures` captures exactly that seam
//! so the same contract can run against both.

#[cfg(any(feature = "tokio-providers", feature = "compio-providers"))]
use tempfile::TempDir;

/// Environmental knobs a contract needs that differ per runtime.
pub(crate) trait Fixtures {
    /// Address to pass to `bind()`. Tokio: `"127.0.0.1:0"` (OS-assigned port).
    fn bind_addr(&self) -> String;

    /// Address to `connect()` to, derived from the bound listener's
    /// `local_addr()`. Tokio returns the resolved `127.0.0.1:<port>`.
    fn connect_addr(&self, listener_local_addr: &str) -> String;

    /// A filesystem path for a logical file name. Tokio places it under a
    /// private `TempDir` so tests stay isolated and self-cleaning.
    fn path(&self, name: &str) -> String;

    /// An address that nobody is listening on, where `connect()` must fail.
    /// Returns `None` for runtimes that don't reject unknown targets (so the
    /// contract skips that assertion there).
    fn unbound_addr(&self) -> Option<String>;

    /// Whether a send to an address that no datagram can reach is refused. The
    /// kernel of macOS checks neither the port nor the IP version.
    fn refuses_impossible_destinations(&self) -> bool;
}

/// Fixtures for the runtimes on the real system, Tokio and compio: loopback sockets + a temp directory.
#[cfg(any(feature = "tokio-providers", feature = "compio-providers"))]
pub(crate) struct OsFixtures {
    dir: TempDir,
}

#[cfg(any(feature = "tokio-providers", feature = "compio-providers"))]
impl OsFixtures {
    pub(crate) fn new() -> Self {
        Self {
            dir: TempDir::new().expect("failed to create temp dir"),
        }
    }
}

#[cfg(any(feature = "tokio-providers", feature = "compio-providers"))]
impl Fixtures for OsFixtures {
    fn bind_addr(&self) -> String {
        "127.0.0.1:0".to_string()
    }

    fn connect_addr(&self, listener_local_addr: &str) -> String {
        listener_local_addr.to_string()
    }

    fn path(&self, name: &str) -> String {
        self.dir
            .path()
            .join(name)
            .to_str()
            .expect("temp path is valid UTF-8")
            .to_string()
    }

    fn unbound_addr(&self) -> Option<String> {
        // Port 1 on loopback is privileged and unbound: connect is refused fast.
        Some("127.0.0.1:1".to_string())
    }

    fn refuses_impossible_destinations(&self) -> bool {
        cfg!(target_os = "linux")
    }
}

/// Fixtures for the deterministic simulator: a process-local logical address.
pub(crate) struct SimFixtures;

impl SimFixtures {
    pub(crate) const fn new() -> Self {
        Self
    }
}

impl Fixtures for SimFixtures {
    fn bind_addr(&self) -> String {
        "10.0.1.1:0".to_string()
    }

    fn connect_addr(&self, listener_local_addr: &str) -> String {
        listener_local_addr.to_string()
    }

    fn path(&self, name: &str) -> String {
        name.to_string()
    }

    fn unbound_addr(&self) -> Option<String> {
        Some("10.0.1.1:1".to_string())
    }

    fn refuses_impossible_destinations(&self) -> bool {
        true
    }
}
