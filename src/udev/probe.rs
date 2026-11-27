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

use smithay::reexports::{
    calloop::channel::Sender,
    drm::{
        Device as BasicDevice,
        control::{Device as ControlDevice, connector},
    },
};
use std::{
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);

/// Names one request: which device instance and activation generation it
/// was started for. `key` identifies the node (its `dev_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ticket {
    pub(super) key: u64,
    instance: u64,
    generation: u64,
}

/// What to do with a finished probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Completion {
    /// Apply the snapshot (identity and generation match, nothing newer
    /// was requested meanwhile).
    pub(super) apply: bool,
    /// Start one fresh probe now.
    pub(super) rescan: bool,
}

/// Per-device coalescing and invalidation state.
#[derive(Debug)]
pub(super) struct ProbeScheduler {
    key: u64,
    instance: u64,
    generation: u64,
    in_flight: bool,
    dirty: bool,
}

impl ProbeScheduler {
    pub(super) fn new(key: u64) -> Self {
        Self {
            key,
            instance: NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed),
            generation: 0,
            in_flight: false,
            dirty: false,
        }
    }

    /// A probe is wanted. `Some` means start it now; `None` means one is
    /// already running and a fresh one follows its completion.
    pub(super) fn request(&mut self) -> Option<Ticket> {
        if self.in_flight {
            self.dirty = true;
            return None;
        }
        self.in_flight = true;
        Some(Ticket {
            key: self.key,
            instance: self.instance,
            generation: self.generation,
        })
    }

    /// A worker finished. Stale tickets (other instance, or invalidated
    /// since) change nothing. A current ticket is applied unless a change
    /// event arrived while it ran; then it is superseded by a rescan.
    pub(super) fn complete(&mut self, ticket: Ticket) -> Completion {
        if ticket.instance != self.instance
            || ticket.generation != self.generation
            || !self.in_flight
        {
            return Completion {
                apply: false,
                rescan: false,
            };
        }
        self.in_flight = false;
        let rescan = std::mem::take(&mut self.dirty);
        Completion {
            apply: !rescan,
            rescan,
        }
    }

    /// Pause, resume or removal: outstanding results become stale and a
    /// new request may start at once.
    pub(super) fn invalidate(&mut self) {
        self.generation += 1;
        self.in_flight = false;
        self.dirty = false;
    }
}

/// A finished probe, delivered through the calloop channel.
pub(in crate::udev) struct ProbeDone<T> {
    pub(super) ticket: Ticket,
    pub(super) elapsed: Duration,
    pub(super) result: io::Result<T>,
}

/// Run `probe` on a worker thread and send its result to `tx`.
pub(super) fn spawn<T: Send + 'static>(
    tx: Sender<ProbeDone<T>>,
    ticket: Ticket,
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
        // Report the failure through the same path so in_flight clears.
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

/// Complete forced snapshot of every connector of the device.
pub(super) fn forced_snapshot(drm: &impl ControlDevice) -> io::Result<Vec<connector::Info>> {
    Ok(drm
        .resource_handles()?
        .connectors()
        .iter()
        .filter_map(|handle| drm.get_connector(*handle, true).ok())
        .collect())
}
