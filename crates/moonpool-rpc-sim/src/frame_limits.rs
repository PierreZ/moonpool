//! Frame limits that differ between the runtimes of one run, and requests
//! that end next to them. The delivery and the foundations campaigns share
//! this: a request over a limit is refused before it is sent, and one that
//! just fits is sent.

use moonpool_rpc::protocol::request_envelope_len;
use moonpool_rpc::{ErrorReason, Execution, RpcError};
use moonpool_sim::{RandomProvider, SimContext, assert_always, assert_sometimes};

/// The smallest limit a runtime draws: it holds every other message of the
/// campaigns.
const SMALLEST: u32 = 1024;

/// The frame limit of the runtime at `ip`, drawn once per run (between 1 KiB
/// and 64 KiB, small ones more often), so a restart keeps it and every
/// caller knows it.
pub(crate) fn frame_limit(ctx: &SimContext, ip: &str) -> u32 {
    let key = format!("rpc.frame.limit.{ip}");
    if let Some(limit) = ctx.state().get::<u32>(&key) {
        return limit;
    }
    let most = SMALLEST << ctx.random().random_range(0..7u32);
    let limit = ctx.random().random_range(SMALLEST..most + 1);
    ctx.state().publish(&key, limit);
    limit
}

/// A request that ends next to the smaller of two frame limits.
pub(crate) struct NearLimit {
    /// The caller's own limit.
    own: u32,
    /// The limit of the runtime it calls.
    theirs: u32,
    /// The size that the request's frame should have.
    aim: usize,
}

/// Aim a request from this process to the runtime at `ip`: just below the
/// smaller limit of the two, at it, or just above it.
pub(crate) fn near_limit(ctx: &SimContext, ip: &str) -> NearLimit {
    let own = frame_limit(ctx, ctx.my_ip());
    let theirs = frame_limit(ctx, ip);
    let limit = own.min(theirs);
    let off = ctx.random().random_range(1..16u32);
    let aim = match ctx.random().random_range(0..3u8) {
        0 => limit - off,
        1 => limit,
        _ => limit + off,
    };
    NearLimit {
        own,
        theirs,
        aim: usize::try_from(aim).unwrap_or(usize::MAX),
    }
}

impl NearLimit {
    /// The padding that brings a request to the size aimed at: `encoded`
    /// gives the length of its body with so many bytes of padding.
    pub(crate) fn padding(&self, mut encoded: impl FnMut(usize) -> usize) -> usize {
        let over = request_envelope_len(encoded(self.aim)).saturating_sub(self.aim);
        self.aim.saturating_sub(over)
    }

    /// Judge a single attempt with a request whose body has `body` bytes.
    /// Over the limit it is refused and was never sent; otherwise its size
    /// is no reason to fail.
    pub(crate) fn judge<T>(&self, body: usize, outcome: &Result<T, RpcError>) {
        let size = request_envelope_len(body) as u64;
        let limit = u64::from(self.own.min(self.theirs));
        let too_large = matches!(
            outcome,
            Err(error) if matches!(error.reason(), ErrorReason::FrameTooLarge { .. })
        );
        if size > limit {
            assert_always!(
                matches!(outcome, Err(error) if error.execution() == Execution::NotAdmitted),
                "a request over a frame limit is never sent",
                { "size" => size, "own" => self.own, "theirs" => self.theirs }
            );
            if too_large && self.own <= self.theirs {
                assert_sometimes!(
                    true,
                    "rpc request just over the caller's frame limit refused"
                );
            }
            if too_large && self.own > self.theirs {
                assert_sometimes!(true, "rpc request just over the peer's frame limit refused");
            }
            return;
        }
        assert_always!(
            !too_large,
            "a request within both frame limits is not too large",
            { "size" => size, "own" => self.own, "theirs" => self.theirs }
        );
        if outcome.is_err() {
            return;
        }
        if size == limit {
            assert_sometimes!(true, "rpc request exactly at the frame limit delivered");
        } else {
            assert_sometimes!(true, "rpc request just below the frame limit delivered");
        }
        if self.own != self.theirs {
            assert_sometimes!(true, "rpc runtimes with different frame limits talked");
        }
    }
}
