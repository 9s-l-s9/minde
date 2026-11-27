// SPDX-License-Identifier: MIT

//! `ext-idle-notify-v1` (version 2) with an activity-timestamp gate.
//!
//! Smithay's `IdleNotifierState` removes and reinserts one calloop timer per
//! listener on EVERY input event, i.e. 2N timer operations per event (2000N
//! per second on a 1 kHz mouse). Its listener list and per-listener state
//! are private, so a caller-side debounce cannot tell whether a listener has
//! already idled. This module implements the same protocol with the same
//! observable events but without per-event timer work:
//!
//! - activity only stores `last_activity` (one `Instant`);
//! - each listener owns at most one timer. When it fires it computes
//!   `deadline = max(last_activity, baseline) + timeout`; if the deadline has
//!   passed (and the listener is not inhibited) it sends `idled` and drops the
//!   timer, otherwise it re-arms itself to the deadline (`ToInstant`), at most
//!   once per timeout period;
//! - activity touches only listeners that have already idled: it sends
//!   `resumed` immediately and re-arms their timers. An idle counter makes the
//!   common "nobody idle" case O(1).
//!
//! `baseline` is the moment the listener was created or last uninhibited,
//! matching Smithay, where those events (re)start the timer from "now".
//! Inhibitors follow Smithay: while inhibited, listeners created with
//! `get_idle_notification` get `resumed` (if idle) and lose their timer;
//! `get_input_idle_notification` listeners ignore the inhibitor. Smithay keys
//! listeners by `wl_seat` and applies activity to the compositor's seat's
//! known `wl_seat`s; minde has exactly one seat, so activity applies to all
//! listeners and the `seat` argument is only validated by the protocol layer.

use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use smithay::reexports::calloop::{
    LoopHandle, RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use smithay::reexports::{
    wayland_protocols::ext::idle_notify::v1::server::{
        ext_idle_notification_v1::ExtIdleNotificationV1,
        ext_idle_notifier_v1::{self, ExtIdleNotifierV1},
    },
    wayland_server::{
        DataInit, Dispatch, DisplayHandle, GlobalDispatch, Resource, backend::GlobalId,
    },
};

pub trait IdleNotifyHandler: Sized + 'static {
    fn idle_notify_state(&mut self) -> &mut IdleNotifyState<Self>;
}

#[derive(Debug)]
struct Slot {
    token: Option<RegistrationToken>,
    /// Creation or last-uninhibit time.
    baseline: Instant,
}

/// User data of one `ext_idle_notification_v1`.
#[derive(Debug)]
pub struct NotificationData {
    is_idle: AtomicBool,
    timeout: Duration,
    ignore_inhibitor: bool,
    slot: Mutex<Slot>,
}

impl NotificationData {
    fn is_idle(&self) -> bool {
        self.is_idle.load(Ordering::Acquire)
    }
    fn set_idle(&self, idle: bool) {
        self.is_idle.store(idle, Ordering::Release);
    }
}

/// Calloop timer operation counters (benchmark/test instrumentation).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TimerStats {
    pub inserts: u64,
    pub removes: u64,
}

#[derive(Debug)]
pub struct IdleNotifyState<D: 'static> {
    global: GlobalId,
    notifications: Vec<ExtIdleNotificationV1>,
    loop_handle: LoopHandle<'static, D>,
    is_inhibited: bool,
    last_activity: Instant,
    idle_count: usize,
    stats: TimerStats,
}

/// (Re)arm the listener's single timer to fire `timeout` from now.
fn arm<D: IdleNotifyHandler>(
    loop_handle: &LoopHandle<'static, D>,
    stats: &mut TimerStats,
    notification: &ExtIdleNotificationV1,
) {
    let Some(data) = notification.data::<NotificationData>() else {
        return;
    };
    let mut slot = data.slot.lock().unwrap();
    if let Some(token) = slot.token.take() {
        loop_handle.remove(token);
        stats.removes += 1;
    }
    let notification = notification.clone();
    let token = loop_handle
        .insert_source(Timer::from_duration(data.timeout), move |_, _, state| {
            fire(state, &notification)
        });
    stats.inserts += 1;
    slot.token = token.ok();
}

fn fire<D: IdleNotifyHandler>(
    state: &mut D,
    notification: &ExtIdleNotificationV1,
) -> TimeoutAction {
    let Some(data) = notification.data::<NotificationData>() else {
        return TimeoutAction::Drop;
    };
    let st = state.idle_notify_state();
    let mut slot = data.slot.lock().unwrap();
    if data.is_idle() || (!data.ignore_inhibitor && st.is_inhibited) {
        slot.token = None;
        return TimeoutAction::Drop;
    }
    let deadline = st.last_activity.max(slot.baseline) + data.timeout;
    if Instant::now() >= deadline {
        notification.idled();
        data.set_idle(true);
        st.idle_count += 1;
        slot.token = None;
        TimeoutAction::Drop
    } else {
        TimeoutAction::ToInstant(deadline)
    }
}

impl<D: IdleNotifyHandler> IdleNotifyState<D> {
    pub fn new(display: &DisplayHandle, loop_handle: LoopHandle<'static, D>) -> Self
    where
        D: GlobalDispatch<ExtIdleNotifierV1, ()>,
    {
        let global = display.create_global::<D, ExtIdleNotifierV1, _>(2, ());
        Self {
            global,
            notifications: Vec::new(),
            loop_handle,
            is_inhibited: false,
            last_activity: Instant::now(),
            idle_count: 0,
            stats: TimerStats::default(),
        }
    }

    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }

    pub fn stats(&self) -> TimerStats {
        self.stats
    }

    pub fn is_inhibited(&self) -> bool {
        self.is_inhibited
    }

    /// Record user activity. O(1) unless some listener is idle.
    pub fn notify_activity(&mut self) {
        // Without listeners nothing reads the timestamp: a listener created
        // later counts from its own creation time (`baseline`).
        if self.notifications.is_empty() {
            return;
        }
        self.notify_activity_at(Instant::now());
    }

    pub fn notify_activity_at(&mut self, now: Instant) {
        self.last_activity = now;
        if self.idle_count == 0 {
            return;
        }
        let Self {
            notifications,
            loop_handle,
            stats,
            idle_count,
            ..
        } = self;
        for notification in notifications.iter() {
            let Some(data) = notification.data::<NotificationData>() else {
                continue;
            };
            if !data.is_idle() {
                continue;
            }
            notification.resumed();
            data.set_idle(false);
            *idle_count -= 1;
            arm(loop_handle, stats, notification);
        }
    }

    /// Inhibit entering idle state (zwp_idle_inhibit_v1).
    pub fn set_is_inhibited(&mut self, inhibited: bool) {
        if self.is_inhibited == inhibited {
            return;
        }
        self.is_inhibited = inhibited;
        let now = Instant::now();
        let Self {
            notifications,
            loop_handle,
            stats,
            idle_count,
            ..
        } = self;
        for notification in notifications.iter() {
            let Some(data) = notification.data::<NotificationData>() else {
                continue;
            };
            if data.ignore_inhibitor {
                continue;
            }
            if inhibited {
                if data.is_idle() {
                    notification.resumed();
                    data.set_idle(false);
                    *idle_count -= 1;
                }
                if let Some(token) = data.slot.lock().unwrap().token.take() {
                    loop_handle.remove(token);
                    stats.removes += 1;
                }
            } else {
                data.slot.lock().unwrap().baseline = now;
                arm(loop_handle, stats, notification);
            }
        }
    }

    fn add(&mut self, notification: ExtIdleNotificationV1) {
        let data = notification.data::<NotificationData>().unwrap();
        if data.ignore_inhibitor || !self.is_inhibited {
            arm(&self.loop_handle, &mut self.stats, &notification);
        }
        self.notifications.push(notification);
    }
}

#[doc(hidden)]
pub fn manager_request<D>(
    state: &mut D,
    request: ext_idle_notifier_v1::Request,
    data_init: &mut DataInit<'_, D>,
) where
    D: IdleNotifyHandler + Dispatch<ExtIdleNotificationV1, NotificationData>,
{
    let (id, timeout, ignore_inhibitor) = match request {
        ext_idle_notifier_v1::Request::GetIdleNotification { id, timeout, .. } => {
            (id, timeout, false)
        }
        ext_idle_notifier_v1::Request::GetInputIdleNotification { id, timeout, .. } => {
            (id, timeout, true)
        }
        ext_idle_notifier_v1::Request::Destroy => return,
        _ => unreachable!(),
    };
    let notification = data_init.init(
        id,
        NotificationData {
            is_idle: AtomicBool::new(false),
            timeout: Duration::from_millis(u64::from(timeout)),
            ignore_inhibitor,
            slot: Mutex::new(Slot {
                token: None,
                baseline: Instant::now(),
            }),
        },
    );
    state.idle_notify_state().add(notification);
}

#[doc(hidden)]
pub fn notification_destroyed<D: IdleNotifyHandler>(
    state: &mut D,
    notification: &ExtIdleNotificationV1,
    data: &NotificationData,
) {
    let st = state.idle_notify_state();
    if let Some(token) = data.slot.lock().unwrap().token.take() {
        st.loop_handle.remove(token);
        st.stats.removes += 1;
    }
    if data.is_idle() {
        data.set_idle(false);
        st.idle_count -= 1;
    }
    st.notifications.retain(|n| n != notification);
}

/// Implement the Wayland dispatch glue for `$state`.
macro_rules! delegate_idle_notify {
    ($state:ty) => {
        impl smithay::reexports::wayland_server::GlobalDispatch<
            smithay::reexports::wayland_protocols::ext::idle_notify::v1::server::ext_idle_notifier_v1::ExtIdleNotifierV1,
            (),
        > for $state
        {
            fn bind(
                _state: &mut Self,
                _handle: &smithay::reexports::wayland_server::DisplayHandle,
                _client: &smithay::reexports::wayland_server::Client,
                resource: smithay::reexports::wayland_server::New<
                    smithay::reexports::wayland_protocols::ext::idle_notify::v1::server::ext_idle_notifier_v1::ExtIdleNotifierV1,
                >,
                _global_data: &(),
                data_init: &mut smithay::reexports::wayland_server::DataInit<'_, Self>,
            ) {
                data_init.init(resource, ());
            }
        }
        impl smithay::reexports::wayland_server::Dispatch<
            smithay::reexports::wayland_protocols::ext::idle_notify::v1::server::ext_idle_notifier_v1::ExtIdleNotifierV1,
            (),
        > for $state
        {
            fn request(
                state: &mut Self,
                _client: &smithay::reexports::wayland_server::Client,
                _resource: &smithay::reexports::wayland_protocols::ext::idle_notify::v1::server::ext_idle_notifier_v1::ExtIdleNotifierV1,
                request: smithay::reexports::wayland_protocols::ext::idle_notify::v1::server::ext_idle_notifier_v1::Request,
                _data: &(),
                _dhandle: &smithay::reexports::wayland_server::DisplayHandle,
                data_init: &mut smithay::reexports::wayland_server::DataInit<'_, Self>,
            ) {
                $crate::idle_notify::manager_request(state, request, data_init);
            }
        }
        impl smithay::reexports::wayland_server::Dispatch<
            smithay::reexports::wayland_protocols::ext::idle_notify::v1::server::ext_idle_notification_v1::ExtIdleNotificationV1,
            $crate::idle_notify::NotificationData,
        > for $state
        {
            fn request(
                _state: &mut Self,
                _client: &smithay::reexports::wayland_server::Client,
                _resource: &smithay::reexports::wayland_protocols::ext::idle_notify::v1::server::ext_idle_notification_v1::ExtIdleNotificationV1,
                _request: smithay::reexports::wayland_protocols::ext::idle_notify::v1::server::ext_idle_notification_v1::Request,
                _data: &$crate::idle_notify::NotificationData,
                _dhandle: &smithay::reexports::wayland_server::DisplayHandle,
                _data_init: &mut smithay::reexports::wayland_server::DataInit<'_, Self>,
            ) {
            }
            fn destroyed(
                state: &mut Self,
                _client: smithay::reexports::wayland_server::backend::ClientId,
                resource: &smithay::reexports::wayland_protocols::ext::idle_notify::v1::server::ext_idle_notification_v1::ExtIdleNotificationV1,
                data: &$crate::idle_notify::NotificationData,
            ) {
                $crate::idle_notify::notification_destroyed(state, resource, data);
            }
        }
    };
}
pub(crate) use delegate_idle_notify;

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::reexports::{
        calloop::EventLoop,
        wayland_server::{Display, protocol::wl_seat::WlSeat},
    };
    use std::{io::Read, io::Write, os::unix::net::UnixStream, sync::Arc};

    struct State {
        idle: IdleNotifyState<State>,
    }
    impl IdleNotifyHandler for State {
        fn idle_notify_state(&mut self) -> &mut IdleNotifyState<Self> {
            &mut self.idle
        }
    }
    delegate_idle_notify!(State);
    impl Dispatch<WlSeat, ()> for State {
        fn request(
            _: &mut Self,
            _: &smithay::reexports::wayland_server::Client,
            _: &WlSeat,
            _: smithay::reexports::wayland_server::protocol::wl_seat::Request,
            _: &(),
            _: &DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
        }
    }

    const IDLED: u16 = 0;
    const RESUMED: u16 = 1;

    struct Harness {
        display: Display<State>,
        state: State,
        event_loop: EventLoop<'static, State>,
        peer: UnixStream,
        notifier: u32,
        seat: u32,
        next_id: u32,
        pending: Vec<u8>,
    }

    impl Harness {
        fn new() -> Self {
            let event_loop = EventLoop::<State>::try_new().unwrap();
            let display = Display::<State>::new().unwrap();
            let mut handle = display.handle();
            let state = State {
                idle: IdleNotifyState::new(&handle, event_loop.handle()),
            };
            let (server, peer) = UnixStream::pair().unwrap();
            peer.set_nonblocking(true).unwrap();
            let client = handle
                .insert_client(server, Arc::new(crate::state::ClientState::default()))
                .unwrap();
            let notifier = client
                .create_resource::<ExtIdleNotifierV1, _, State>(&handle, 2, ())
                .unwrap()
                .id()
                .protocol_id();
            let seat = client
                .create_resource::<WlSeat, _, State>(&handle, 1, ())
                .unwrap()
                .id()
                .protocol_id();
            Self {
                display,
                state,
                event_loop,
                peer,
                notifier,
                seat,
                // Id 1 is wl_display; client ids must be allocated densely.
                next_id: 2,
                pending: Vec::new(),
            }
        }

        fn send(&mut self, object: u32, opcode: u16, payload: &[u32]) {
            let header = ((payload.len() as u32 + 2) * 4) << 16 | u32::from(opcode);
            for word in [object, header].iter().chain(payload) {
                self.peer.write_all(&word.to_ne_bytes()).unwrap();
            }
        }

        /// Returns the new notification's protocol id.
        fn listen(&mut self, timeout_ms: u32, input: bool) -> u32 {
            let id = self.next_id;
            self.next_id += 1;
            let (notifier, seat) = (self.notifier, self.seat);
            self.send(notifier, if input { 2 } else { 1 }, &[id, timeout_ms, seat]);
            self.display.dispatch_clients(&mut self.state).unwrap();
            id
        }

        fn destroy(&mut self, id: u32) {
            self.send(id, 0, &[]);
            self.display.dispatch_clients(&mut self.state).unwrap();
        }

        /// Dispatch the loop once (non-blocking) and collect events.
        fn pump(&mut self) -> Vec<(u32, u16)> {
            self.event_loop
                .dispatch(Some(Duration::ZERO), &mut self.state)
                .unwrap();
            self.collect()
        }

        fn collect(&mut self) -> Vec<(u32, u16)> {
            self.display.flush_clients().unwrap();
            let mut buf = [0u8; 4096];
            while let Ok(n) = self.peer.read(&mut buf) {
                if n == 0 {
                    break;
                }
                self.pending.extend_from_slice(&buf[..n]);
            }
            let mut events = Vec::new();
            while self.pending.len() >= 8 {
                let word =
                    |i: usize| u32::from_ne_bytes(self.pending[i..i + 4].try_into().unwrap());
                let (object, header) = (word(0), word(4));
                let size = (header >> 16) as usize;
                // Object 1 is wl_display (delete_id after a destroy).
                if object != 1 {
                    events.push((object, (header & 0xffff) as u16));
                }
                self.pending.drain(..size);
            }
            events
        }

        /// Pump until `deadline`, returning (time, event) pairs.
        fn run_until(&mut self, deadline: Instant) -> Vec<(Instant, u32, u16)> {
            let mut out = Vec::new();
            while Instant::now() < deadline {
                self.event_loop
                    .dispatch(Some(Duration::from_millis(1)), &mut self.state)
                    .unwrap();
                let now = Instant::now();
                out.extend(self.collect().into_iter().map(|(o, e)| (now, o, e)));
            }
            out
        }
    }

    const T: u32 = 60;

    #[test]
    fn idles_exactly_after_last_activity_never_early() {
        let mut h = Harness::new();
        let id = h.listen(T, false);
        let start = Instant::now();
        h.run_until(start + Duration::from_millis(30));
        h.state.idle.notify_activity();
        let activity = Instant::now();
        let events = h.run_until(start + Duration::from_millis(400));
        let (at, obj, ev) = events[0];
        assert_eq!((obj, ev), (id, IDLED));
        assert!(
            at >= activity + Duration::from_millis(u64::from(T)),
            "early idle"
        );
        assert!(
            at < activity + Duration::from_millis(u64::from(T) + 60),
            "late idle"
        );
        assert_eq!(events.len(), 1);
        // One timer, never reinserted: the ToInstant re-arm is not an insert.
        assert_eq!(
            h.state.idle.stats(),
            TimerStats {
                inserts: 1,
                removes: 0
            }
        );
    }

    #[test]
    fn resumed_is_immediate_and_listener_idles_again() {
        let mut h = Harness::new();
        let id = h.listen(T, false);
        let events = h.run_until(Instant::now() + Duration::from_millis(200));
        assert_eq!(
            events.iter().map(|e| (e.1, e.2)).collect::<Vec<_>>(),
            [(id, IDLED)]
        );
        h.state.idle.notify_activity();
        // No loop dispatch in between: resumed must already be queued.
        assert_eq!(h.collect(), [(id, RESUMED)]);
        let events = h.run_until(Instant::now() + Duration::from_millis(200));
        assert_eq!(
            events.iter().map(|e| (e.1, e.2)).collect::<Vec<_>>(),
            [(id, IDLED)]
        );
    }

    #[test]
    fn zero_timeout_matches_smithay_sequence() {
        let mut h = Harness::new();
        let id = h.listen(0, false);
        assert!(h.collect().is_empty(), "never idles synchronously");
        assert_eq!(h.pump(), [(id, IDLED)]);
        assert!(h.pump().is_empty());
        h.state.idle.notify_activity();
        assert_eq!(h.collect(), [(id, RESUMED)]);
        assert_eq!(h.pump(), [(id, IDLED)]);
        // Activity before the first dispatch still yields a single idled.
        // It resumes the idle listener and leaves the new one alone.
        let id2 = h.listen(0, false);
        h.state.idle.notify_activity();
        assert_eq!(h.collect(), [(id, RESUMED)]);
        let mut idled = h.pump();
        idled.sort();
        assert_eq!(idled, [(id, IDLED), (id2, IDLED)]);
        assert!(h.pump().is_empty());
    }

    #[test]
    fn inhibitor_semantics() {
        let mut h = Harness::new();
        let plain = h.listen(40, false);
        let input = h.listen(40, true);
        h.state.idle.set_is_inhibited(true);
        let ev = h.run_until(Instant::now() + Duration::from_millis(120));
        assert_eq!(
            ev.iter().map(|e| (e.1, e.2)).collect::<Vec<_>>(),
            [(input, IDLED)]
        );
        // Uninhibit: plain listener restarts from "now", never early.
        h.state.idle.set_is_inhibited(false);
        let uninhibited = Instant::now();
        let ev = h.run_until(uninhibited + Duration::from_millis(150));
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0].1, ev[0].2), (plain, IDLED));
        assert!(ev[0].0 >= uninhibited + Duration::from_millis(40));
        // Inhibit while idle: plain gets resumed, input stays idle.
        h.state.idle.set_is_inhibited(true);
        assert_eq!(h.collect(), [(plain, RESUMED)]);
        assert_eq!(h.state.idle.idle_count, 1);
        // Activity resumes the idle input listener and re-arms it only.
        h.state.idle.notify_activity();
        assert_eq!(h.collect(), [(input, RESUMED)]);
    }

    #[test]
    fn listener_created_while_inhibited_waits_for_uninhibit() {
        let mut h = Harness::new();
        h.state.idle.set_is_inhibited(true);
        let plain = h.listen(20, false);
        assert!(
            h.run_until(Instant::now() + Duration::from_millis(80))
                .is_empty()
        );
        h.state.idle.set_is_inhibited(false);
        let ev = h.run_until(Instant::now() + Duration::from_millis(100));
        assert_eq!(
            ev.iter().map(|e| (e.1, e.2)).collect::<Vec<_>>(),
            [(plain, IDLED)]
        );
    }

    #[test]
    fn destroy_removes_timers_and_idle_accounting() {
        let mut h = Harness::new();
        let a = h.listen(30, false);
        let b = h.listen(10_000, false);
        let c = h.listen(10_000, true);
        h.run_until(Instant::now() + Duration::from_millis(80));
        assert_eq!(h.state.idle.idle_count, 1);
        h.destroy(a);
        assert_eq!(h.state.idle.idle_count, 0);
        h.destroy(b);
        h.destroy(c);
        assert!(h.state.idle.notifications.is_empty());
        // `a` fired and dropped its own timer; `b` and `c` were removed.
        assert_eq!(
            h.state.idle.stats(),
            TimerStats {
                inserts: 3,
                removes: 2
            }
        );
        h.state.idle.notify_activity();
        assert!(
            h.run_until(Instant::now() + Duration::from_millis(20))
                .is_empty()
        );
        assert_eq!(h.state.idle.stats().inserts, 3, "nothing left to re-arm");
    }

    #[test]
    fn disconnect_cleans_up() {
        let mut h = Harness::new();
        h.listen(10_000, false);
        h.listen(10_000, false);
        drop(std::mem::replace(
            &mut h.peer,
            UnixStream::pair().unwrap().0,
        ));
        h.display.dispatch_clients(&mut h.state).unwrap();
        assert!(h.state.idle.notifications.is_empty());
        let s = h.state.idle.stats();
        assert_eq!(s.inserts - s.removes, 0, "live timers: {s:?}");
    }

    /// Legacy Smithay behaviour, replicated against the same calloop loop:
    /// per listener per event, remove the pending timer and insert a new one.
    struct Legacy {
        tokens: Vec<Option<smithay::reexports::calloop::RegistrationToken>>,
        timeout: Duration,
        ops: u64,
    }
    impl Legacy {
        fn new(n: usize, timeout: Duration, lh: &LoopHandle<'static, State>) -> Self {
            // Creation-time timer, as in Smithay; not counted as event work.
            let tokens = (0..n)
                .map(|_| {
                    lh.insert_source(Timer::from_duration(timeout), |_, _, _| TimeoutAction::Drop)
                        .ok()
                })
                .collect();
            Self {
                tokens,
                timeout,
                ops: 0,
            }
        }
        fn event(&mut self, lh: &LoopHandle<'static, State>) {
            for slot in &mut self.tokens {
                if let Some(t) = slot.take() {
                    lh.remove(t);
                    self.ops += 1;
                }
                *slot = lh
                    .insert_source(Timer::from_duration(self.timeout), |_, _, _| {
                        TimeoutAction::Drop
                    })
                    .ok();
                self.ops += 1;
            }
        }
        fn clear(&mut self, lh: &LoopHandle<'static, State>) {
            for t in self.tokens.iter_mut().filter_map(Option::take) {
                lh.remove(t);
            }
        }
    }

    fn burst_counters(n: usize) -> (u64, u64) {
        let mut h = Harness::new();
        for _ in 0..n {
            h.listen(10_000, false);
        }
        let lh = h.event_loop.handle();
        let mut legacy = Legacy::new(n, Duration::from_secs(10), &lh);
        let base = Instant::now();
        for i in 0..1000u64 {
            h.state
                .idle
                .notify_activity_at(base + Duration::from_millis(i));
            legacy.event(&lh);
        }
        legacy.clear(&lh);
        let s = h.state.idle.stats();
        (s.inserts + s.removes, legacy.ops)
    }

    #[test]
    fn burst_timer_op_counters() {
        let got: Vec<_> = [0, 1, 8].into_iter().map(burst_counters).collect();
        eprintln!("1000-event burst, timer ops (new, legacy) for 0/1/8 listeners: {got:?}");
        assert_eq!(got, [(0, 0), (1, 2000), (8, 16000)]);
    }

    #[test]
    #[ignore]
    fn burst_timing_interleaved() {
        for n in [0usize, 1, 8] {
            let mut h = Harness::new();
            for _ in 0..n {
                h.listen(10_000, false);
            }
            let lh = h.event_loop.handle();
            let mut legacy = Legacy::new(n, Duration::from_secs(10), &lh);
            let (mut new_t, mut old_t) = (Vec::new(), Vec::new());
            for _ in 0..21 {
                let t = Instant::now();
                for _ in 0..1000 {
                    h.state.idle.notify_activity();
                }
                new_t.push(t.elapsed());
                let t = Instant::now();
                for _ in 0..1000 {
                    legacy.event(&lh);
                }
                old_t.push(t.elapsed());
            }
            new_t.sort();
            old_t.sort();
            eprintln!(
                "{n} listeners, 1000 events: new median {:?}, legacy median {:?}",
                new_t[10], old_t[10]
            );
        }
    }
}
