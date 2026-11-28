// SPDX-License-Identifier: GPL-3.0-or-later

//! Read-only event push socket: a second Unix socket where every subscriber
//! receives each fired compositor event as one s-expression line.
//!
//! The eval socket (src/ipc.rs) is request/response and forces a polling
//! consumer; this socket lets an external agent react in real time. The Scheme
//! hook glue (event-stream.scm, called from `run-event-hook!`) serializes each
//! event and hands the finished line to the `wm-publish-event` gsubr, which
//! calls [`publish_line`]. Serialization, sanitization and lock-privacy policy
//! all live in Scheme; this module only owns the socket, the subscriber set and
//! the non-blocking, slow-consumer-safe delivery.
//!
//! Delivery is fan-out with a bounded per-subscriber backlog. Writes are
//! non-blocking so a stalled reader can never block the compositor event loop;
//! a subscriber whose unsent backlog grows past [`MAX_BACKLOG_BYTES`] is
//! evicted (its connection closed) and the eviction logged. A line is written
//! straight to each socket and only the unwritten remainder is buffered, so a
//! healthy subscriber never costs a backlog copy. Write readiness drains pending
//! bytes when readers resume, and writer sources are removed once drained.
//! A bounded journal records publications even without subscribers. Clients
//! take a desktop snapshot with [`cursor`] and then call [`since`] to recover
//! events; the legacy socket is only a latency optimization for waking them.

use std::collections::VecDeque;
use std::io::{ErrorKind, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use smithay::reexports::calloop::{
    EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken,
    generic::Generic,
    ping::{Ping, make_ping},
};

use crate::{MindeState, socket_line::try_write_line};

const MAX_SUBSCRIBERS: usize = 16;
const MAX_BACKLOG_BYTES: usize = 256 * 1024;
// Raw lines are escaped once more in the IPC response. Keep enough headroom
// under the reply encoder's bounds, including pathological control characters.
const MAX_JOURNAL_EVENTS: usize = 128;
const MAX_JOURNAL_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalEvent {
    pub sequence: u64,
    wire: Arc<str>,
}

impl JournalEvent {
    pub fn line(&self) -> &str {
        &self.wire[..self.wire.len() - 1]
    }
}

// Share the contiguous wire line between the journal and every socket.
fn frame(line: &str) -> Arc<str> {
    let buffer = Arc::<[u8]>::new_uninit_slice(line.len() + 1);
    let raw = Arc::into_raw(buffer);
    // SAFETY: raw owns the only reference to the new allocation. Both
    // ranges are valid and disjoint, and the newline initializes the last
    // byte. The slice and str have the same layout and length metadata,
    // and the bytes are UTF-8 by construction.
    unsafe {
        let dst = raw.cast::<u8>().cast_mut();
        std::ptr::copy_nonoverlapping(line.as_ptr(), dst, line.len());
        dst.add(line.len()).write(b'\n');
        Arc::from_raw(raw as *const str)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct JournalPage {
    pub sequence: u64,
    pub gap: bool,
    pub events: Vec<JournalEvent>,
}

enum JournalLine {
    Text(String),
    Framed(Arc<str>),
}

impl JournalLine {
    fn len(&self) -> usize {
        match self {
            Self::Text(line) => line.len(),
            Self::Framed(wire) => wire.len() - 1,
        }
    }

    fn share(&mut self) -> Arc<str> {
        if let Self::Text(line) = self {
            *self = Self::Framed(frame(line));
        }
        let Self::Framed(wire) = self else {
            unreachable!();
        };
        Arc::clone(wire)
    }
}

#[derive(Default)]
struct EventJournal {
    sequence: u64,
    // All entries at or below this watermark have been evicted. Tracking it
    // explicitly also handles one oversized publication with no retained row.
    floor: u64,
    bytes: usize,
    events: VecDeque<(u64, JournalLine)>,
}

impl EventJournal {
    fn record(&mut self, line: &str, wire: Option<Arc<str>>) {
        self.sequence += 1;
        let len = line.len();
        if len > MAX_JOURNAL_BYTES {
            self.events.clear();
            self.bytes = 0;
            self.floor = self.sequence;
            return;
        }
        while self.events.len() >= MAX_JOURNAL_EVENTS || self.bytes + len > MAX_JOURNAL_BYTES {
            let (sequence, evicted) = self.events.pop_front().expect("bounded journal entry");
            self.bytes -= evicted.len();
            self.floor = sequence;
        }
        self.bytes += len;
        let line = wire.map_or_else(|| JournalLine::Text(line.to_owned()), JournalLine::Framed);
        self.events.push_back((self.sequence, line));
    }

    fn since(&mut self, cursor: u64) -> JournalPage {
        let gap = cursor < self.floor || cursor > self.sequence;
        JournalPage {
            sequence: self.sequence,
            gap,
            // A partial suffix is unsafe to apply after a gap; require an
            // explicit resnapshot instead of offering misleading recovery.
            events: if gap {
                Vec::new()
            } else {
                self.events
                    .iter_mut()
                    .skip((cursor - self.floor) as usize)
                    .map(|(sequence, line)| JournalEvent {
                        sequence: *sequence,
                        wire: line.share(),
                    })
                    .collect()
            },
        }
    }
}

/// Current process-local publication sequence. A desktop snapshot reads this
/// after gathering its facts on the compositor thread; a restart requires a
/// new session identifier and snapshot, even when the cursor happens to match.
pub fn cursor() -> u64 {
    subscribers().lock().unwrap().journal.sequence
}

/// Return every retained publication strictly after `cursor`, or an explicit
/// gap when it is no longer possible to supply a complete suffix.
pub fn since(cursor: u64) -> JournalPage {
    subscribers().lock().unwrap().journal.since(cursor)
}

struct Subscriber {
    id: u64,
    stream: UnixStream,
    pending: VecDeque<u8>,
    watcher: Option<RegistrationToken>,
    writer: Option<RegistrationToken>,
}

#[derive(Default)]
struct SubscriberSet {
    journal: EventJournal,
    subscribers: Vec<Subscriber>,
    next_id: u64,
    ping: Option<Ping>,
    retired: Vec<RegistrationToken>,
}

type SharedSubscribers = Arc<Mutex<SubscriberSet>>;

// Publishing may originate on a REPL thread. Only the event-loop callbacks
// manipulate calloop sources; the ping schedules those changes on that thread.
static SUBSCRIBERS: OnceLock<SharedSubscribers> = OnceLock::new();

fn subscribers() -> &'static SharedSubscribers {
    SUBSCRIBERS.get_or_init(|| Arc::new(Mutex::new(SubscriberSet::default())))
}

pub fn socket_path() -> std::io::Result<PathBuf> {
    crate::runtime_dir::socket_path("minde-events.sock")
}

fn try_flush(subscriber: &mut Subscriber) -> std::io::Result<()> {
    while !subscriber.pending.is_empty() {
        let (head, _) = subscriber.pending.as_slices();
        match subscriber.stream.write(head) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(written) => {
                subscriber.pending.drain(..written);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub fn has_subscribers() -> bool {
    !subscribers().lock().unwrap().subscribers.is_empty()
}

/// Preserve order and enforce the ceiling before growing the pending buffer.
fn deliver(subscriber: &mut Subscriber, bytes: &[u8], append_newline: bool) -> std::io::Result<()> {
    try_flush(subscriber)?;
    let mut offset = 0;
    if subscriber.pending.is_empty() {
        if append_newline {
            if try_write_line(&mut subscriber.stream, bytes, &mut offset)? {
                return Ok(());
            }
        } else {
            while offset < bytes.len() {
                match subscriber.stream.write(&bytes[offset..]) {
                    Ok(0) => return Err(ErrorKind::WriteZero.into()),
                    Ok(written) => offset += written,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }
    let remaining = &bytes[offset..];
    if remaining.len() + usize::from(append_newline) > MAX_BACKLOG_BYTES - subscriber.pending.len()
    {
        return Err(std::io::Error::new(
            ErrorKind::OutOfMemory,
            "event subscriber exceeded the backlog ceiling",
        ));
    }
    subscriber.pending.extend(remaining);
    if append_newline {
        subscriber.pending.push_back(b'\n');
    }
    Ok(())
}

impl SubscriberSet {
    fn retire(&mut self, index: usize) {
        let subscriber = self.subscribers.remove(index);
        // The read/write sources own duplicated descriptors. Shutdown closes
        // the connection immediately even if removal must await a main-thread ping.
        let _ = subscriber.stream.shutdown(Shutdown::Both);
        self.retired.extend(subscriber.watcher);
        self.retired.extend(subscriber.writer);
    }

    fn wake(&self) {
        if let Some(ping) = &self.ping {
            ping.ping();
        }
    }
}

fn publish_to(shared: &SharedSubscribers, line: &str) {
    // One ordering for journal replay and the subscription socket, even
    // when publications come from the REPL and compositor concurrently.
    let mut set = shared.lock().unwrap();
    if set.subscribers.is_empty() {
        set.journal.record(line, None);
        return;
    }
    let wire = (line.len() <= MAX_JOURNAL_BYTES).then(|| frame(line));
    let bytes = wire.as_deref().unwrap_or(line).as_bytes();
    let append_newline = wire.is_none();
    let mut changed = false;
    let mut index = 0;
    while index < set.subscribers.len() {
        let subscriber = &mut set.subscribers[index];
        match deliver(subscriber, bytes, append_newline) {
            Ok(()) => {
                changed |= !subscriber.pending.is_empty() && subscriber.writer.is_none();
                index += 1;
            }
            Err(error) => {
                tracing::info!(component = "events", %error,
                    "event subscriber disconnected or evicted");
                set.retire(index);
                changed = true;
            }
        }
    }
    set.journal.record(line, wire);
    if changed {
        set.wake();
    }
}

/// Mirrors one serialized event, appending a newline. Slow readers have a
/// bounded backlog, drained by write readiness even after the last publish.
pub fn publish_line(line: &str) {
    publish_to(subscribers(), line);
}

fn register_writer<D: 'static>(
    handle: &LoopHandle<'static, D>,
    shared: SharedSubscribers,
    id: u64,
    stream: &UnixStream,
) -> Result<RegistrationToken, Box<dyn std::error::Error>> {
    let writer_handle = handle.clone();
    Ok(handle.insert_source(
        Generic::new(stream.try_clone()?, Interest::WRITE, Mode::Level),
        move |_, _, _| {
            let mut set = shared.lock().unwrap();
            let Some(index) = set.subscribers.iter().position(|s| s.id == id) else {
                return Ok(PostAction::Remove);
            };
            let subscriber = &mut set.subscribers[index];
            match try_flush(subscriber) {
                Ok(()) if !subscriber.pending.is_empty() => Ok(PostAction::Continue),
                Ok(()) => {
                    subscriber.writer = None;
                    Ok(PostAction::Remove)
                }
                Err(error) => {
                    tracing::info!(component = "events", %error,
                        "event subscriber disconnected while flushing");
                    // This callback removes its own source via PostAction.
                    subscriber.writer = None;
                    set.retire(index);
                    for token in set.retired.drain(..) {
                        writer_handle.remove(token);
                    }
                    Ok(PostAction::Remove)
                }
            }
        },
    )?)
}

fn register_flush<D: 'static>(
    handle: &LoopHandle<'static, D>,
    shared: SharedSubscribers,
) -> Result<(), Box<dyn std::error::Error>> {
    let (ping, source) = make_ping()?;
    let flush_handle = handle.clone();
    let flush_shared = shared.clone();
    handle.insert_source(source, move |(), _, _| {
        let mut set = flush_shared.lock().unwrap();
        for token in set.retired.drain(..) {
            flush_handle.remove(token);
        }
        let mut index = 0;
        while index < set.subscribers.len() {
            let subscriber = &mut set.subscribers[index];
            if subscriber.pending.is_empty() || subscriber.writer.is_some() {
                index += 1;
                continue;
            }
            match register_writer(
                &flush_handle,
                flush_shared.clone(),
                subscriber.id,
                &subscriber.stream,
            ) {
                Ok(token) => {
                    subscriber.writer = Some(token);
                    index += 1;
                }
                Err(error) => {
                    tracing::warn!(component = "events", %error,
                        "failed to register event subscriber writer");
                    set.retire(index);
                    for token in set.retired.drain(..) {
                        flush_handle.remove(token);
                    }
                }
            }
        }
    })?;
    shared.lock().unwrap().ping = Some(ping);
    Ok(())
}

fn register_subscriber<D: 'static>(
    handle: &LoopHandle<'static, D>,
    shared: &SharedSubscribers,
    stream: UnixStream,
) -> Result<(), Box<dyn std::error::Error>> {
    stream.set_nonblocking(true)?;
    let mut set = shared.lock().unwrap();
    if set.subscribers.len() >= MAX_SUBSCRIBERS {
        tracing::warn!(
            component = "events",
            max = MAX_SUBSCRIBERS,
            "rejecting event subscriber past the connection cap"
        );
        return Ok(());
    }
    let id = set.next_id;
    set.next_id += 1;
    let watcher_shared = shared.clone();
    let watcher_handle = handle.clone();
    let token = handle.insert_source(
        // Linux epoll always reports HUP/ERR, even with empty interest.
        // Watching only those events preserves write-half-closed readers and
        // cannot spin on input or EOF while no event bytes need flushing.
        Generic::new(stream.try_clone()?, Interest::EMPTY, Mode::Level),
        move |_, _, _| {
            let mut set = watcher_shared.lock().unwrap();
            if let Some(index) = set.subscribers.iter().position(|s| s.id == id) {
                set.subscribers[index].watcher = None;
                set.retire(index);
                for token in set.retired.drain(..) {
                    watcher_handle.remove(token);
                }
            }
            Ok(PostAction::Remove)
        },
    )?;
    set.subscribers.push(Subscriber {
        id,
        stream,
        pending: VecDeque::new(),
        watcher: Some(token),
        writer: None,
    });
    tracing::info!(
        component = "events",
        count = set.subscribers.len(),
        "event subscriber connected"
    );
    Ok(())
}

pub fn init(
    event_loop: &mut EventLoop<'static, MindeState>,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = socket_path()?;
    crate::runtime_dir::remove_stale_socket(&path)?;
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let handle = event_loop.handle();
    register_flush(&handle, subscribers().clone())?;
    let listener_handle = handle.clone();
    handle.insert_source(
        Generic::new(listener, Interest::READ, Mode::Level),
        move |_, listener, _state| {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if let Err(error) =
                            register_subscriber(&listener_handle, subscribers(), stream)
                        {
                            tracing::warn!(component = "events", %error,
                                "failed to register event subscriber");
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(error) => {
                        tracing::warn!(component = "events", action = "accept", %error,
                            "failed to accept event subscriber");
                        break;
                    }
                }
            }
            Ok(PostAction::Continue)
        },
    )?;
    tracing::info!(component = "events", path = %path.display(), mode = "0600",
        "event push socket listening");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::time::{Duration, Instant};

    #[test]
    fn journal_returns_ordered_suffix_and_detects_future_cursors() {
        let mut journal = EventJournal::default();
        assert_eq!(journal.since(0).sequence, 0);
        assert!(!journal.since(0).gap);
        journal.record("(focus-window 7)", None);
        journal.record("(automation-result 1 screenshot done)", None);
        let page = journal.since(1);
        assert_eq!(page.sequence, 2);
        assert!(!page.gap);
        assert_eq!(
            page.events,
            vec![JournalEvent {
                sequence: 2,
                wire: frame("(automation-result 1 screenshot done)"),
            }]
        );
        let replayed = journal.since(1);
        assert!(Arc::ptr_eq(&page.events[0].wire, &replayed.events[0].wire));
        assert!(journal.since(2).events.is_empty());
        assert!(journal.since(3).gap);
        assert!(journal.since(3).events.is_empty());
    }

    #[test]
    fn journal_eviction_requires_snapshot_instead_of_partial_replay() {
        let mut journal = EventJournal::default();
        for _ in 0..=MAX_JOURNAL_EVENTS {
            journal.record("(focus-window 7)", None);
        }
        assert_eq!(journal.events.len(), MAX_JOURNAL_EVENTS);
        assert_eq!(journal.floor, 1);
        assert!(journal.since(0).gap);
        assert!(journal.since(0).events.is_empty());
        assert!(!journal.since(1).gap);
        assert_eq!(journal.since(1).events.len(), MAX_JOURNAL_EVENTS);
    }

    #[test]
    fn journal_is_byte_bounded_and_oversized_lines_advance_gap_watermark() {
        let mut journal = EventJournal::default();
        let half = "x".repeat(MAX_JOURNAL_BYTES / 2);
        journal.record(&half, None);
        journal.record(&half, None);
        journal.record("x", None);
        assert_eq!(journal.events.len(), 2);
        assert_eq!(journal.floor, 1);
        assert!(journal.bytes <= MAX_JOURNAL_BYTES);
        journal.record(&"x".repeat(MAX_JOURNAL_BYTES + 1), None);
        assert_eq!(journal.sequence, 4);
        assert_eq!(journal.floor, 4);
        assert_eq!(journal.bytes, 0);
        assert!(journal.since(3).gap);
        assert!(!journal.since(4).gap);
        journal.record("(focus-window 8)", None);
        assert_eq!(journal.since(4).events[0].sequence, 5);
    }

    #[test]
    fn publications_without_subscribers_are_still_recoverable() {
        let before = cursor();
        publish_line("(journal-no-subscribers-test)");
        let page = since(before);
        assert!(!page.gap);
        assert!(
            page.events
                .iter()
                .any(|event| event.line() == "(journal-no-subscribers-test)")
        );
        assert!(page.sequence > before);
    }

    fn fixture() -> (EventLoop<'static, ()>, SharedSubscribers, UnixStream) {
        let event_loop = EventLoop::try_new().unwrap();
        let shared = Arc::new(Mutex::new(SubscriberSet::default()));
        register_flush(&event_loop.handle(), shared.clone()).unwrap();
        let (stream, peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        register_subscriber(&event_loop.handle(), &shared, stream).unwrap();
        (event_loop, shared, peer)
    }

    fn drain(peer: &mut UnixStream, received: &mut Vec<u8>) {
        match peer.read_to_end(received) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => panic!("failed to read events: {error}"),
        }
    }

    fn backpressure(shared: &SharedSubscribers) -> Vec<u8> {
        let mut expected = Vec::new();
        for index in 0..1024 {
            let line = format!("({index:04} {})", "x".repeat(8192));
            publish_to(shared, &line);
            expected.extend_from_slice(line.as_bytes());
            expected.push(b'\n');
            let set = shared.lock().unwrap();
            assert_eq!(set.subscribers.len(), 1);
            if !set.subscribers[0].pending.is_empty() {
                return expected;
            }
        }
        panic!("socket never became backpressured");
    }

    #[test]
    fn resumes_final_backlog_without_a_new_publish_and_preserves_order() {
        let (mut event_loop, shared, mut peer) = fixture();
        let mut expected = backpressure(&shared);
        // Exercise the off-thread publish path, including its coalesced ping.
        let worker_shared = shared.clone();
        std::thread::spawn(move || publish_to(&worker_shared, "(last)"))
            .join()
            .unwrap();
        expected.extend_from_slice(b"(last)\n");
        event_loop.dispatch(Duration::ZERO, &mut ()).unwrap();
        assert!(shared.lock().unwrap().subscribers[0].writer.is_some());

        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while received.len() < expected.len() && Instant::now() < deadline {
            drain(&mut peer, &mut received);
            event_loop
                .dispatch(Duration::from_millis(5), &mut ())
                .unwrap();
        }
        drain(&mut peer, &mut received);
        assert_eq!(received, expected);
        let set = shared.lock().unwrap();
        assert!(set.subscribers[0].pending.is_empty());
        assert!(set.subscribers[0].writer.is_none());
        drop(set);
        // No writable socket is left registered to make an idle loop spin.
        let started = Instant::now();
        event_loop
            .dispatch(Duration::from_millis(30), &mut ())
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(25));
    }

    #[test]
    fn backlog_ceiling_evicts_and_removes_registered_sources() {
        let (mut event_loop, shared, mut peer) = fixture();
        backpressure(&shared);
        event_loop.dispatch(Duration::ZERO, &mut ()).unwrap();
        assert!(shared.lock().unwrap().subscribers[0].writer.is_some());
        publish_to(&shared, &"x".repeat(MAX_BACKLOG_BYTES + 1));
        assert!(shared.lock().unwrap().subscribers.is_empty());
        event_loop.dispatch(Duration::ZERO, &mut ()).unwrap();
        assert!(shared.lock().unwrap().retired.is_empty());
        let mut received = Vec::new();
        // Shutdown makes EOF visible even though sources previously owned dup fds.
        peer.read_to_end(&mut received).unwrap();
        let started = Instant::now();
        event_loop
            .dispatch(Duration::from_millis(30), &mut ())
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(25));
    }

    #[test]
    fn cap_is_checked_before_growing_the_backlog() {
        let (_, shared, _peer) = fixture();
        backpressure(&shared);
        let mut set = shared.lock().unwrap();
        let subscriber = &mut set.subscribers[0];
        let before = subscriber.pending.len();
        let capacity = subscriber.pending.capacity();
        let error = deliver(subscriber, &vec![b'x'; MAX_BACKLOG_BYTES + 1], true).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::OutOfMemory);
        assert_eq!(subscriber.pending.len(), before);
        assert_eq!(subscriber.pending.capacity(), capacity);
    }

    #[test]
    fn disconnect_without_new_events_frees_the_subscription_slot() {
        let (mut event_loop, shared, peer) = fixture();
        drop(peer);
        event_loop
            .dispatch(Duration::from_millis(100), &mut ())
            .unwrap();
        assert!(shared.lock().unwrap().subscribers.is_empty());
        assert!(shared.lock().unwrap().retired.is_empty());
    }

    #[test]
    fn disconnect_during_backpressure_removes_both_sources() {
        let (mut event_loop, shared, peer) = fixture();
        backpressure(&shared);
        event_loop.dispatch(Duration::ZERO, &mut ()).unwrap();
        drop(peer);
        event_loop
            .dispatch(Duration::from_millis(100), &mut ())
            .unwrap();
        assert!(shared.lock().unwrap().subscribers.is_empty());
        assert!(shared.lock().unwrap().retired.is_empty());
    }

    #[test]
    fn write_half_close_keeps_delivery_and_full_close_reclaims_the_slot() {
        let (mut event_loop, shared, mut peer) = fixture();
        peer.shutdown(Shutdown::Write).unwrap();
        let started = Instant::now();
        event_loop
            .dispatch(Duration::from_millis(30), &mut ())
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(25));
        assert_eq!(shared.lock().unwrap().subscribers.len(), 1);
        publish_to(&shared, "(after-half-close)");
        let mut received = Vec::new();
        drain(&mut peer, &mut received);
        assert_eq!(received, b"(after-half-close)\n");
        drop(peer);
        event_loop
            .dispatch(Duration::from_millis(100), &mut ())
            .unwrap();
        assert!(shared.lock().unwrap().subscribers.is_empty());
    }

    #[test]
    fn subscriber_limit_rejects_an_extra_connection() {
        let (event_loop, shared, peer) = fixture();
        let mut peers = vec![peer];
        for _ in 1..MAX_SUBSCRIBERS {
            let (stream, peer) = UnixStream::pair().unwrap();
            register_subscriber(&event_loop.handle(), &shared, stream).unwrap();
            peers.push(peer);
        }
        let (stream, mut rejected) = UnixStream::pair().unwrap();
        register_subscriber(&event_loop.handle(), &shared, stream).unwrap();
        assert_eq!(shared.lock().unwrap().subscribers.len(), MAX_SUBSCRIBERS);
        assert_eq!(rejected.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    #[ignore = "measurement only; run with --ignored --nocapture"]
    fn bench_event_publication() {
        use std::hint::black_box;

        // At 96 bytes per line only the row bound applies. The fixture
        // uses the old copy, two-lock, and contiguous-write path.
        const LINE_BYTES: usize = 96;
        const ROUNDS: usize = 8;
        const WRITES: usize = 4_096;
        const BATCH: usize = 32;
        let line = "x".repeat(LINE_BYTES);

        #[derive(Default)]
        struct Work {
            publication_locks: usize,
            copied_wire_bytes: usize,
        }
        let measure = |legacy: bool, count: usize| {
            let line = black_box(line.as_str());
            let mut work = Work::default();
            let mut peers = Vec::new();
            let subscribers = Arc::new(Mutex::new(SubscriberSet::default()));
            for id in 0..count {
                let (writer, reader) = UnixStream::pair().unwrap();
                writer.set_nonblocking(true).unwrap();
                subscribers.lock().unwrap().subscribers.push(Subscriber {
                    id: id as u64,
                    stream: writer,
                    pending: VecDeque::new(),
                    watcher: None,
                    writer: None,
                });
                peers.push(reader);
            }
            let mut received = [0u8; (LINE_BYTES + 1) * BATCH];
            let old_journal = Mutex::new(VecDeque::<(u64, String)>::new());
            let mut sequence = 0u64;
            let mut floor = 0u64;
            let mut journal_bytes = 0;
            let mut elapsed = Duration::ZERO;
            for _ in 0..(WRITES / BATCH) {
                let started = Instant::now();
                for _ in 0..BATCH {
                    if legacy {
                        let mut old = old_journal.lock().unwrap();
                        work.publication_locks += 1;
                        sequence += 1;
                        while old.len() >= MAX_JOURNAL_EVENTS
                            || journal_bytes + line.len() > MAX_JOURNAL_BYTES
                        {
                            let (evicted, line) = old.pop_front().unwrap();
                            floor = evicted;
                            journal_bytes -= line.len();
                        }
                        journal_bytes += line.len();
                        old.push_back((sequence, line.to_owned()));
                        work.publication_locks += 1;
                        if !subscribers.lock().unwrap().subscribers.is_empty() {
                            let mut bytes = Vec::with_capacity(LINE_BYTES + 1);
                            bytes.extend_from_slice(line.as_bytes());
                            bytes.push(b'\n');
                            work.copied_wire_bytes += bytes.len();
                            work.publication_locks += 1;
                            for subscriber in &mut subscribers.lock().unwrap().subscribers {
                                try_flush(subscriber).unwrap();
                                subscriber.stream.write_all(&bytes).unwrap();
                            }
                        }
                    } else {
                        work.publication_locks += 1;
                        publish_to(&subscribers, line);
                    }
                }
                elapsed += started.elapsed();
                for peer in &mut peers {
                    peer.read_exact(&mut received).unwrap();
                    assert!(received.chunks_exact(LINE_BYTES + 1).all(|wire| {
                        &wire[..LINE_BYTES] == line.as_bytes() && wire[LINE_BYTES] == b'\n'
                    }));
                }
            }
            let locks = WRITES
                * if legacy {
                    2 + usize::from(count > 0)
                } else {
                    1
                };
            assert_eq!(work.publication_locks, locks);
            let (actual_sequence, actual_floor) = if legacy {
                (sequence, floor)
            } else {
                let set = subscribers.lock().unwrap();
                (set.journal.sequence, set.journal.floor)
            };
            assert_eq!(actual_sequence, WRITES as u64);
            assert_eq!(actual_floor, (WRITES - MAX_JOURNAL_EVENTS) as u64);
            assert_eq!(
                work.copied_wire_bytes,
                if legacy && count > 0 {
                    WRITES * (LINE_BYTES + 1)
                } else {
                    0
                }
            );
            elapsed.as_nanos() as f64 / WRITES as f64
        };
        let report = |mut samples: [Vec<f64>; 2]| {
            samples
                .iter_mut()
                .for_each(|times| times.sort_by(f64::total_cmp));
            samples.map(|times| (times[ROUNDS / 2 - 1] + times[ROUNDS / 2]) / 2.0)
        };

        for readers in [0, 1, 16] {
            let mut timings = [Vec::new(), Vec::new()];
            for round in 0..ROUNDS {
                for offset in 0..2 {
                    let index = (round + offset) % 2;
                    timings[index].push(measure(index == 0, readers));
                }
            }
            let [before, after] = report(timings);
            let old_locks = if readers == 0 { 2 } else { 3 };
            let wire_bytes = if readers == 0 { 0 } else { LINE_BYTES + 1 };
            println!(
                "event publish, {readers} readers: {before:.2} -> {after:.2} ns/event, locks {old_locks} -> 1, duplicate wire bytes {wire_bytes} -> 0",
            );
        }

        let mut journal = EventJournal::default();
        let mut old_journal = VecDeque::new();
        for sequence in 1..=(MAX_JOURNAL_EVENTS as u64) {
            journal.record(&line, None);
            old_journal.push_back((sequence, line.clone()));
        }
        // The first replay promotes entries published without subscribers.
        // Measure the steady-state indexed replay after that one-time copy.
        drop(journal.since(0));
        for suffix in [0, 1, MAX_JOURNAL_EVENTS] {
            let iterations = 4_096;
            let mut timings = [Vec::new(), Vec::new()];
            let cursor = (MAX_JOURNAL_EVENTS - suffix) as u64;
            for round in 0..ROUNDS {
                for offset in 0..2 {
                    let index = (round + offset) % 2;
                    let started = Instant::now();
                    let mut visited = 0;
                    for _ in 0..iterations {
                        if index == 0 {
                            let entries = black_box(&old_journal)
                                .iter()
                                .filter(|(sequence, _)| {
                                    visited += 1;
                                    *sequence > black_box(cursor)
                                })
                                .cloned()
                                .collect::<Vec<_>>();
                            assert_eq!(black_box(entries).len(), suffix);
                        } else {
                            let page = black_box(&mut journal).since(black_box(cursor));
                            visited += page.events.len();
                            assert_eq!(black_box(page).events.len(), suffix);
                        }
                    }
                    assert_eq!(
                        visited,
                        iterations
                            * if index == 0 {
                                MAX_JOURNAL_EVENTS
                            } else {
                                suffix
                            }
                    );
                    timings[index].push(started.elapsed().as_nanos() as f64 / iterations as f64);
                }
            }
            let [before, after] = report(timings);
            println!(
                "event replay, {suffix} rows: {before:.2} -> {after:.2} ns/page, entries visited {MAX_JOURNAL_EVENTS} -> {suffix}, copied line bytes {} -> 0",
                suffix * LINE_BYTES,
            );
        }
    }

    #[test]
    fn socket_is_scoped_to_the_current_user() {
        assert_eq!(
            socket_path().unwrap().file_name().unwrap(),
            "minde-events.sock"
        );
    }
}
