// SPDX-License-Identifier: GPL-3.0-or-later

//! Forced connector detection off the event-loop thread.
//!
//! A forced `get_connector` makes the driver re-detect the display, which
//! takes hundreds of milliseconds per unused DP/HDMI port. Run on the loop
//! it stalls input and vblank dispatch. The worker only reads (resource
//! handles plus one forced `get_connector` per port) and returns owned
//! snapshots; mapper assignment and head reconciliation stay on the loop.
//!
//! [`ProbeScheduler`] is the pure bookkeeping: at most one probe per device
//! is in flight, a burst of change events collapses into exactly one fresh
//! probe after completion, and a result is applied only if the device
//! instance and activation generation still match.
//!
//! Lease lifetime: the worker owns a `dup` of the DRM fd, never the
//! `DrmDeviceFd` (its last drop releases DRM master) nor the libseat
//! `SessionDevice`. After removal a worker may briefly keep the open file
//! description alive; its ioctls are read-only, fail once logind revokes the
//! fd, and the result is discarded by the identity check.

use smithay::backend::drm::DrmNode;
use smithay::reexports::{
    calloop::channel::Sender,
    drm::{Device as BasicDevice, control::Device as ControlDevice},
};
use std::{
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);

/// Names one request: which device instance and activation generation it
/// was started for. The registered node stays valid as a lookup key after unplug.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ticket<N> {
    pub(super) node: N,
    instance: u64,
    generation: u64,
}

/// What to do with a finished probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Completion {
    /// Apply a successful snapshot from the current instance and generation.
    pub(super) apply: bool,
    /// Start one fresh probe now.
    pub(super) rescan: bool,
}

/// Per-device coalescing and invalidation state.
#[derive(Debug)]
pub(super) struct ProbeScheduler<N = DrmNode> {
    node: N,
    instance: u64,
    active_generation: u64,
    worker_generation: Option<u64>,
    dirty: bool,
}

impl<N: Copy> ProbeScheduler<N> {
    pub(super) fn new(node: N) -> Self {
        Self {
            node,
            instance: NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed),
            active_generation: 0,
            worker_generation: None,
            dirty: false,
        }
    }

    /// A probe is wanted. `Some` means start it now; `None` means one is
    /// already running and a fresh one follows its completion.
    pub(super) fn request(&mut self) -> Option<Ticket<N>> {
        if self.worker_generation.is_some() {
            self.dirty = true;
            return None;
        }
        self.worker_generation = Some(self.active_generation);
        Some(Ticket {
            node: self.node,
            instance: self.instance,
            generation: self.active_generation,
        })
    }

    /// A request during a scan asks for another sample. The current sample
    /// still advances the other connectors even when one keeps flapping.
    pub(super) fn complete(&mut self, ticket: Ticket<N>) -> Completion {
        if ticket.instance != self.instance || self.worker_generation != Some(ticket.generation) {
            return Completion {
                apply: false,
                rescan: false,
            };
        }
        self.worker_generation = None;
        Completion {
            apply: ticket.generation == self.active_generation,
            rescan: std::mem::take(&mut self.dirty),
        }
    }

    /// The worker still owns its fd. Keep its slot until it reports back.
    pub(super) fn invalidate(&mut self) {
        self.active_generation += 1;
        self.dirty = false;
    }
}

/// A finished probe, delivered through the calloop channel.
pub(in crate::udev) struct ProbeDone<T, N = DrmNode> {
    pub(super) ticket: Ticket<N>,
    pub(super) elapsed: Duration,
    pub(super) result: io::Result<T>,
}

/// Run `probe` on a worker thread and send its result to `tx`.
pub(super) fn spawn<T: Send + 'static, N: Copy + Send + 'static>(
    tx: Sender<ProbeDone<T, N>>,
    ticket: Ticket<N>,
    probe: impl FnOnce() -> io::Result<T> + Send + 'static,
) {
    let tx2 = tx.clone();
    let spawned = std::thread::Builder::new()
        .name("minde-drm-probe".into())
        .spawn(move || {
            let started = Instant::now();
            let result = probe();
            let _ = tx.send(ProbeDone {
                ticket,
                elapsed: started.elapsed(),
                result,
            });
        });
    if let Err(err) = spawned {
        // Report the failure through the same path to release the worker slot.
        let _ = tx2.send(ProbeDone {
            ticket,
            elapsed: Duration::ZERO,
            result: Err(err),
        });
    }
}

/// A plain duplicate of the DRM fd for read-only ioctls on a worker.
pub(super) struct ProbeFd(OwnedFd);

impl ProbeFd {
    pub(super) fn dup(fd: BorrowedFd<'_>) -> io::Result<Self> {
        fd.try_clone_to_owned().map(Self)
    }
}

impl AsFd for ProbeFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl BasicDevice for ProbeFd {}
impl ControlDevice for ProbeFd {}
