// SPDX-License-Identifier: MIT

use super::probe::*;
use smithay::reexports::calloop::{
    EventLoop,
    channel::{self, Event},
    timer::{TimeoutAction, Timer},
};
use std::time::Duration;
use std::{io, time::Instant};

const PORTS: u32 = 4;
const PORT_DELAY: Duration = Duration::from_millis(50);

fn slow_probe() -> io::Result<Vec<u32>> {
    let mut ports = Vec::new();
    for port in 0..PORTS {
        std::thread::sleep(PORT_DELAY);
        ports.push(port);
    }
    Ok(ports)
}

#[test]
fn burst_collapses_into_one_fresh_probe() {
    let mut s = ProbeScheduler::new(1);
    let first = s.request().expect("idle device starts a probe");
    for _ in 0..10 {
        assert!(s.request().is_none());
    }
    let done = s.complete(first);
    assert_eq!(
        done,
        Completion {
            apply: true,
            rescan: true
        }
    );
    let second = s.request().expect("rescan starts exactly one probe");
    assert!(s.request().is_none());
    assert_eq!(
        s.complete(second),
        Completion {
            apply: true,
            rescan: true
        }
    );
    let third = s.request().unwrap();
    assert_eq!(
        s.complete(third),
        Completion {
            apply: true,
            rescan: false
        }
    );
}

#[test]
fn quiet_probe_is_applied() {
    let mut s = ProbeScheduler::new(1);
    let t = s.request().unwrap();
    assert!(s.complete(t).apply);
    assert!(s.request().is_some());
}

#[test]
fn removal_pause_and_resume_discard_outstanding_results() {
    let discarded = Completion {
        apply: false,
        rescan: false,
    };
    // Pause (and resume, which invalidates identically) while in flight.
    for _ in 0..2 {
        let mut s = ProbeScheduler::new(1);
        let old = s.request().unwrap();
        s.invalidate();
        assert_eq!(s.complete(old), discarded);
        // A fresh request after the invalidation is independent and applies.
        let new = s.request().unwrap();
        assert_eq!(s.complete(old), discarded);
        assert!(s.complete(new).apply);
    }
    // Removal: the scheduler is invalidated, the node then disappears.
    let mut s = ProbeScheduler::new(1);
    let old = s.request().unwrap();
    s.invalidate();
    assert_eq!(s.complete(old), discarded);
    // Same-node replacement: a new instance never accepts the old ticket.
    let mut old_dev = ProbeScheduler::new(7);
    let ticket = old_dev.request().unwrap();
    let mut replacement = ProbeScheduler::new(7);
    let fresh = replacement.request().unwrap();
    assert_eq!(replacement.complete(ticket), discarded);
    assert!(replacement.complete(fresh).apply);
}

#[test]
fn dirty_flag_does_not_survive_invalidation() {
    let mut s = ProbeScheduler::new(1);
    let t = s.request().unwrap();
    assert!(s.request().is_none());
    s.invalidate();
    let _ = s.complete(t);
    let t2 = s.request().unwrap();
    assert!(s.complete(t2).apply);
}

#[test]
fn vt_switches_wait_for_the_executing_worker_before_one_followup() {
    let mut s = ProbeScheduler::new("card0");
    let running = s.request().unwrap();
    assert_eq!(running.node, "card0");
    for _ in 0..8 {
        s.invalidate(); // pause
        s.invalidate(); // resume
        assert!(s.request().is_none());
        assert!(s.request().is_none());
    }
    assert_eq!(
        s.complete(running),
        Completion {
            apply: false,
            rescan: true
        }
    );
    let fresh = s.request().unwrap();
    assert_eq!(
        s.complete(fresh),
        Completion {
            apply: true,
            rescan: false
        }
    );
}

struct Harness {
    sched: ProbeScheduler<u64>,
    tx: channel::Sender<ProbeDone<Vec<u32>, u64>>,
    started: usize,
    applied: usize,
    last_beat: Instant,
    max_gap: Duration,
    finished: bool,
}

impl Harness {
    fn request(&mut self) {
        if let Some(ticket) = self.sched.request() {
            self.started += 1;
            spawn(self.tx.clone(), ticket, slow_probe);
        }
    }
}

fn new_harness(event_loop: &EventLoop<'static, Harness>) -> Harness {
    let (tx, rx) = channel::channel::<ProbeDone<Vec<u32>, u64>>();
    event_loop
        .handle()
        .insert_source(rx, |event, _, h: &mut Harness| {
            if let Event::Msg(done) = event {
                assert_eq!(done.result.unwrap().len(), PORTS as usize);
                let c = h.sched.complete(done.ticket);
                h.applied += usize::from(c.apply);
                if c.rescan {
                    h.request();
                } else {
                    h.finished = true;
                }
            }
        })
        .unwrap();
    event_loop
        .handle()
        .insert_source(Timer::from_duration(Duration::from_millis(5)), |_, _, h| {
            let now = Instant::now();
            h.max_gap = h.max_gap.max(now - h.last_beat);
            h.last_beat = now;
            TimeoutAction::ToDuration(Duration::from_millis(5))
        })
        .unwrap();
    Harness {
        sched: ProbeScheduler::new(1),
        tx,
        started: 0,
        applied: 0,
        last_beat: Instant::now(),
        max_gap: Duration::ZERO,
        finished: false,
    }
}

/// Returns (max heartbeat gap, probes started, applied).
fn run(offloaded: bool) -> (Duration, usize, usize) {
    let mut event_loop: EventLoop<'static, Harness> = EventLoop::try_new().unwrap();
    let mut h = new_harness(&event_loop);
    // A burst of ten change events, 10 ms apart, starting immediately.
    let mut burst = 0;
    event_loop
        .handle()
        .insert_source(Timer::from_duration(Duration::ZERO), move |_, _, h| {
            burst += 1;
            if offloaded {
                h.request();
            } else {
                // Legacy: every change event probes synchronously on the loop.
                h.started += 1;
                slow_probe().unwrap();
                h.applied += 1;
                if burst == 3 {
                    h.finished = true;
                }
            }
            if burst < 10 && !h.finished {
                TimeoutAction::ToDuration(Duration::from_millis(10))
            } else {
                TimeoutAction::Drop
            }
        })
        .unwrap();
    h.last_beat = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !h.finished && Instant::now() < deadline {
        event_loop
            .dispatch(Some(Duration::from_millis(1)), &mut h)
            .unwrap();
    }
    assert!(h.finished);
    (h.max_gap, h.started, h.applied)
}

#[test]
fn loop_dispatches_a_sentinel_during_a_blocked_probe() {
    use std::sync::{Arc, Barrier};

    let mut event_loop = EventLoop::<bool>::try_new().unwrap();
    let (sentinel, source) = channel::channel();
    event_loop
        .handle()
        .insert_source(source, |event, _, dispatched| {
            if let Event::Msg(()) = event {
                *dispatched = true;
            }
        })
        .unwrap();
    let (tx, rx) = channel::channel();
    let ticket = ProbeScheduler::new(1).request().unwrap();
    let release = Arc::new(Barrier::new(2));
    let worker = release.clone();
    spawn(tx, ticket, move || {
        sentinel.send(()).unwrap();
        worker.wait();
        Ok(())
    });

    let mut dispatched = false;
    event_loop.dispatch(None, &mut dispatched).unwrap();
    assert!(dispatched);
    assert!(matches!(
        rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    release.wait();
    rx.recv().unwrap().result.unwrap();
}

#[test]
#[ignore = "wall-clock connector probe benchmark"]
fn measure_probe_latency() {
    let mut legacy = Vec::new();
    let mut new = Vec::new();
    for _ in 0..2 {
        legacy.push(run(false));
        new.push(run(true));
    }
    eprintln!(
        "probe bench: legacy max gaps {:?} probes {:?}; offloaded max gaps {:?} probes {:?}",
        legacy.iter().map(|r| r.0).collect::<Vec<_>>(),
        legacy.iter().map(|r| r.1).collect::<Vec<_>>(),
        new.iter().map(|r| r.0).collect::<Vec<_>>(),
        new.iter().map(|r| r.1).collect::<Vec<_>>(),
    );
}
