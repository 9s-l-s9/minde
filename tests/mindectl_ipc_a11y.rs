// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise the shipped binary against two independent local endpoints. The
//! compositor consumes Scheme until half-close. The bus authenticates EXTERNAL
//! and exchanges binary messages, including unsolicited signals.
#[path = "../src/mindectl_ipc/a11y/wire.rs"]
mod wire;
use std::{
    fs,
    io::{self, Read, Write},
    os::{
        linux::net::SocketAddrExt,
        unix::{
            fs::PermissionsExt,
            net::{SocketAddr, UnixListener, UnixStream},
        },
    },
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use wire::{Reader, Value as V};

const BUS: &str = ":1.23";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const ROW: &str = "((so)(so)(so)iiassusau)";
const TITLE: &str = "\"\\🙂\n";
fn s(v: &str) -> V {
    V::Str(v.into())
}
fn object(path: &str) -> V {
    V::Struct(vec![s(BUS), V::Path(path.into())])
}
fn array(sig: &str, values: impl IntoIterator<Item = V>) -> V {
    V::Array(sig.into(), values.into_iter().collect())
}
fn words(first: u32) -> V {
    array("u", [V::U32(first), V::U32(0)])
}
// Fixture for the "interactive" cases. ENABLED, SENSITIVE, SHOWING, VISIBLE.
const OPERABLE: u32 = (1 << 8) | (1 << 24) | (1 << 25) | (1 << 30);
fn interactive_states(path: &str) -> u32 {
    OPERABLE
        & !match path {
            "/disabled" => 1 << 8,
            "/insensitive" => 1 << 24,
            "/offscreen" => 1 << 25,
            "/hidden" => 1 << 30,
            _ => 0,
        }
}
fn interactive_interfaces(path: &str) -> V {
    let extra = match path {
        "/entry" => "EditableText",
        "/action" | "/hidden" => "Action",
        "/selection" => "Selection",
        "/value" => "Value",
        // The OK button qualifies through its role alone.
        _ => "Component",
    };
    array(
        "s",
        ["Accessible", extra].map(|n| s(&format!("org.a11y.atspi.{n}"))),
    )
}
#[derive(Default)]
struct State {
    case: &'static str,
    queries: Vec<String>,
    calls: Vec<(String, String)>,
    mutations: Vec<String>,
    locked: bool,
    renamed: bool,
    reply: Option<String>,
    address: String,
}
impl State {
    fn children(&self, path: &str) -> Vec<String> {
        let kids: &[&str] = match path {
            ROOT if self.case == "duplicate-window" || self.case == "other-window" => {
                &["/frame", "/other"]
            }
            ROOT => &["/frame"],
            "/frame" | "/child0" if self.case == "wide-deep" => {
                return (0..3000).map(|i| format!("/child{i}")).collect();
            }
            "/frame" if self.case == "other-window" => &[],
            "/other" if self.case == "other-window" => &["/panel"],
            "/frame" if self.case == "duplicate-scope" => &["/panel", "/panel2"],
            "/frame" if self.case == "duplicate-menu" || self.case == "lock-on-ambiguous" => {
                &["/image", "/layer"]
            }
            "/image" if self.case == "duplicate-menu" || self.case == "lock-on-ambiguous" => {
                &["/img-transform"]
            }
            "/layer" if self.case == "duplicate-menu" || self.case == "lock-on-ambiguous" => {
                &["/lay-transform"]
            }
            "/img-transform"
                if self.case == "duplicate-menu" || self.case == "lock-on-ambiguous" =>
            {
                &["/img-flip"]
            }
            "/lay-transform"
                if self.case == "duplicate-menu" || self.case == "lock-on-ambiguous" =>
            {
                &["/lay-flip"]
            }
            "/frame" if self.case == "limit" || self.case == "exact-limit" => {
                let n = if self.case == "limit" { 4096 } else { 4095 };
                return (0..n).map(|i| format!("/child{i}")).collect();
            }
            "/frame" => &["/panel"],
            "/panel" if self.case == "duplicate-widget" || self.case == "stale-ambiguity" => {
                &["/entry", "/ok", "/otherok"]
            }
            "/panel" if self.case.starts_with("interactive") => &[
                "/entry",
                "/plain",
                "/ok",
                "/disabled",
                "/insensitive",
                "/offscreen",
                "/hidden",
                "/action",
                "/selection",
                "/value",
            ],
            "/panel" if self.case.starts_with("labelled-by") => {
                &["/label-name", "/label-ctrl", "/entry", "/ok"]
            }
            "/panel" => &["/entry", "/ok"],
            _ => &[],
        };
        kids.iter().map(|s| (*s).into()).collect()
    }
    fn role(&self, path: &str) -> (u32, &'static str) {
        match path {
            "/frame" | "/other" => (23, "frame"),
            "/panel" if self.case == "locate-menu" => (33, "menu"),
            "/panel" if self.case == "locate-clip" => (68, "viewport"),
            "/panel" | "/panel2" | "/action" | "/selection" | "/value" => (39, "panel"),
            "/image" | "/layer" | "/img-transform" | "/lay-transform" => (33, "menu"),
            "/img-flip" | "/lay-flip" => (35, "menu item"),
            "/entry" if self.case == "password" => (40, "password text"),
            "/entry" if self.case == "extended" => (70, "custom widget"),
            "/entry" => (61, "text"),
            "/ok" | "/otherok" | "/disabled" | "/insensitive" | "/offscreen" | "/hidden" => {
                (43, "push button")
            }
            _ => (29, "label"),
        }
    }
    fn name(&self, path: &str, cache: bool) -> String {
        match path {
            "/frame" => TITLE,
            "/other" if self.case == "other-window" => "Unrelated",
            "/other" => TITLE,
            "/panel" | "/panel2" => "Section",
            "/image" => "Image",
            "/layer" => "Layer",
            "/img-transform" | "/lay-transform" => "Transform",
            "/img-flip" | "/lay-flip" => "Flip Vertically",
            "/label-name" => "Filename",
            "/label-ctrl" => "Wrong Controller",
            "/entry" if self.case.starts_with("labelled-by") => "",
            "/entry" if self.case == "size" => return "é".repeat(1_450_000),
            "/entry" if !cache && (self.renamed || self.case == "stale-name") => "Edited",
            "/entry" => "Übersicht",
            "/ok" => "OK",
            "/otherok" if self.case == "stale-ambiguity" && !cache => "Old",
            "/otherok" => "OK",
            _ => path,
        }
        .into()
    }
    fn cache(&self) -> V {
        if self.case == "qt-cache-signature" {
            return array("((so)(so)(so)a(so)assusau)", []);
        }
        if self.case == "empty" {
            return array(ROW, []);
        }
        let mut rows = vec![];
        let mut todo = vec![("/frame".to_string(), ROOT.to_string(), 0)];
        while let Some((path, parent, i)) = todo.pop() {
            let mut kids = self.children(&path);
            if matches!(self.case, "duplicate-scope" | "duplicate-widget") {
                kids.retain(|n| !matches!(n.as_str(), "/panel2" | "/otherok"));
            }
            let count = kids.len() as i32;
            if path == "/panel" && self.case == "partial" {
                kids.pop();
            }
            for (index, child) in kids.into_iter().enumerate() {
                todo.push((child, path.clone(), index as i32));
            }
            let index = if path == "/ok" && self.case == "bad-index" {
                7
            } else {
                i
            };
            let flags = match (self.case, path.as_str()) {
                ("manages", "/panel") => 1 << 31,
                ("stale-state", "/entry") => 1 << 27,
                ("defunct", "/entry") => 1 << 6,
                (case, path) if case.starts_with("interactive") => interactive_states(path),
                _ => 1 << 8,
            };
            let state = if path == "/entry" && self.case == "short-state" {
                array("u", [])
            } else {
                words(flags)
            };
            let row = V::Struct(vec![
                object(&path),
                object(ROOT),
                object(&parent),
                V::I32(index),
                V::I32(count),
                if self.case.starts_with("interactive") {
                    interactive_interfaces(&path)
                } else {
                    array("s", [])
                },
                s(&self.name(&path, true)),
                V::U32(self.role(&path).0),
                s(""),
                state,
            ]);
            if self.case == "duplicate-row" && path == "/entry" {
                rows.push(row.clone());
            }
            rows.push(row);
        }
        array(ROW, rows)
    }
    fn answer(&mut self, dest: &str, path: &str, member: &str, args: &[V]) -> Option<V> {
        self.calls.push((path.into(), member.into()));
        Some(match member {
            "Hello" => s(":1.90"),
            "GetNameOwner" => s(":1.91"),
            "StartServiceByName" => V::U32(1),
            "GetApplicationBusAddress" => s(&self.address.replace("spi%20socket", "app.sock")),
            "GetAddress" => s(&self.address),
            "GetConnectionUnixProcessID" if self.case == "peer-cache" => V::U32(std::process::id()),
            "GetConnectionUnixProcessID" | "GetProcessId" => V::U32(23),
            "GetItems" if matches!(self.case, "cache-disconnect" | "interactive-disconnect") => {
                return None;
            }
            "GetItems" => self.cache(),
            "GetChildren" if dest == "org.a11y.atspi.Registry" && self.case == "empty-registry" => {
                array("(so)", [])
            }
            "GetChildren" if dest == "org.a11y.atspi.Registry" => array("(so)", [object(ROOT)]),
            "GetChildren" => array("(so)", self.children(path).iter().map(|n| object(n))),
            "GetChildAtIndex" => {
                let [V::I32(i)] = args else { panic!() };
                if matches!(self.case, "moved" | "select-reordered" | "locate-reparent")
                    && path == "/panel"
                {
                    object("/moved")
                } else {
                    object(&self.children(path)[*i as usize])
                }
            }
            "Get" => {
                let prop = args[1].text().unwrap();
                V::Variant(Box::new(match prop {
                    "Name"
                        if self.case == "locate-rename"
                            && path == "/frame"
                            && self.calls.iter().any(|(_, m)| m == "GetExtents") =>
                    {
                        s("Other")
                    }
                    "Name"
                        if self.case == "labelled-by-stale"
                            && path == "/label-name"
                            && self
                                .calls
                                .iter()
                                .filter(|(p, m)| p == "/label-name" && m == "Get")
                                .count()
                                >= 2 =>
                    {
                        s("Changed")
                    }
                    "Name" => {
                        if self.case == "lock-on-ambiguous" && path == "/lay-flip" {
                            self.locked = true;
                        }
                        s(&self.name(path, false))
                    }
                    "ChildCount" => V::I32(self.children(path).len() as i32),
                    "NActions" => V::I32(1),
                    "CharacterCount" => V::I32(5000),
                    "CurrentValue" => V::Double(1.5),
                    "ToolkitName" if self.case == "unknown-toolkit" => s("Other"),
                    "ToolkitName" => s("gtk"),
                    "Version" => s("3.24.51"),
                    _ => panic!("{prop}"),
                }))
            }
            "GetText" => {
                assert_eq!(args, [V::I32(0), V::I32(4096)]);
                s("visible")
            }
            "GetRelationSet" if self.case.starts_with("labelled-by") && path == "/entry" => {
                // Include CONTROLLED_BY (4), a foreign-bus LABELLED_BY (2), and a same-bus
                // LABELLED_BY (2) so only the same-bus LABELLED_BY target resolves.
                array(
                    "(ua(so))",
                    [
                        V::Struct(vec![V::U32(4), array("(so)", [object("/label-ctrl")])]),
                        V::Struct(vec![
                            V::U32(2),
                            array(
                                "(so)",
                                [
                                    V::Struct(vec![s(":1.99"), V::Path("/foreign".into())]),
                                    object("/label-name"),
                                ],
                            ),
                        ]),
                    ],
                )
            }
            "GetRelationSet" => array("(ua(so))", []),
            "GetState" if self.case.starts_with("labelled-by") => words(OPERABLE),
            "GetState" if self.case.starts_with("interactive") => words(interactive_states(path)),
            "GetInterfaces" if self.case.starts_with("interactive") => interactive_interfaces(path),
            "GetState" if self.case == "inspect" => array("u", [V::U32(1 << 8), V::U32(1 << 11)]),
            "GetState" if self.case == "locate-offscreen" && path == "/frame" => words(1 << 30),
            "GetState" if self.case.starts_with("locate") => words((1 << 25) | (1 << 30)),
            "GetRoleName" => s(self.role(path).1),
            "GetRole" => V::U32(self.role(path).0),
            "GetState" => words(if self.case == "disabled" { 0 } else { 1 << 8 }),
            "GetInterfaces" => array(
                "s",
                (if matches!(self.case, "select" | "select-reordered") && path == "/panel" {
                    vec!["Accessible", "Selection"]
                } else if matches!(self.case, "inspect" | "password") && path == "/entry" {
                    vec!["Accessible", "Text", "Value"]
                } else if path == "/entry" {
                    vec!["Accessible", "EditableText"]
                } else {
                    vec!["Accessible", "Component", "Action"]
                })
                .into_iter()
                .map(|n| s(&format!("org.a11y.atspi.{n}"))),
            ),
            "GetExtents" if self.case == "screen" => {
                let r = if args == [V::U32(1)] {
                    [i32::MIN, i32::MIN, 0, 0]
                } else if path == "/frame" {
                    [100, 120, 330, 220]
                } else {
                    [112, 139, 25, 40]
                };
                V::Struct(r.map(V::I32).into())
            }
            "GetExtents" if path == "/frame" => V::Struct([0, 0, 350, 240].map(V::I32).into()),
            "GetExtents" if self.case == "locate-clip" && path == "/panel" => {
                V::Struct([10, 25, 100, 50].map(V::I32).into())
            }
            "GetExtents" => V::Struct([12, 19, 25, 40].map(V::I32).into()),
            "GetName" => s("click"),
            "DoAction" | "GrabFocus" | "SetTextContents" | "SelectChild" => {
                self.mutations.push(format!("{member} {path} {args:?}"));
                if self.case == "lock-on-click" {
                    self.locked = true;
                }
                self.renamed = true;
                if self.case == "lost" {
                    return None;
                }
                V::Bool(self.case != "decline")
            }
            _ => panic!("unexpected {dest} {path} {member} {args:?}"),
        })
    }
}

fn read_line(stream: &mut UnixStream) -> Vec<u8> {
    let mut buf = vec![];
    while !buf.ends_with(b"\r\n") {
        let mut b = [0];
        stream.read_exact(&mut b).unwrap();
        buf.push(b[0]);
        assert!(buf.len() < 1024);
    }
    buf
}
fn write_reply(stream: &mut UnixStream, kind: u8, reply: u32, value: V, dest: &str) {
    let mut msg = vec![b'l', kind, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0];
    for (code, v) in [
        (5, V::U32(reply)),
        (7, s(dest)),
        (8, V::Sig(value.signature())),
    ] {
        wire::encode(
            &mut msg,
            &V::Struct(vec![V::Byte(code), V::Variant(Box::new(v))]),
        )
        .unwrap();
    }
    if kind == 3 {
        wire::encode(
            &mut msg,
            &V::Struct(vec![
                V::Byte(4),
                V::Variant(Box::new(s("org.freedesktop.DBus.Error.UnknownMethod"))),
            ]),
        )
        .unwrap();
    }
    let h = (msg.len() - 16) as u32;
    msg[12..16].copy_from_slice(&h.to_le_bytes());
    wire::pad(&mut msg, 8);
    let start = msg.len();
    wire::encode(&mut msg, &value).unwrap();
    let len = (msg.len() - start) as u32;
    msg[4..8].copy_from_slice(&len.to_le_bytes());
    stream.write_all(&msg).unwrap();
}
fn bus(mut stream: UnixStream, shared: &Mutex<State>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let uid = unsafe { libc::geteuid() }
        .to_string()
        .bytes()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    assert_eq!(
        read_line(&mut stream),
        format!("\0AUTH EXTERNAL {uid}\r\n").as_bytes()
    );
    stream
        .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
        .unwrap();
    assert_eq!(read_line(&mut stream), b"BEGIN\r\n");
    loop {
        let mut fixed = [0; 16];
        if let Err(e) = stream.read_exact(&mut fixed) {
            assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
            break;
        }
        assert_eq!(&fixed[..4], b"l\x01\x00\x01");
        let word = |i| u32::from_le_bytes(fixed[i..i + 4].try_into().unwrap());
        let h = word(12) as usize;
        let mut bytes = vec![0; h.next_multiple_of(8) + word(4) as usize];
        stream.read_exact(&mut bytes).unwrap();
        let mut headers: Vec<String> = vec![String::new(); 10];
        let mut r = Reader::new(&bytes[..h], 0, true);
        while r.pos < h {
            let v = r.decode("(yv)").unwrap();
            let V::Struct(f) = &v[0] else { panic!() };
            let [V::Byte(key), V::Variant(value)] = f.as_slice() else {
                panic!()
            };
            headers[*key as usize] = match &**value {
                V::Path(s) | V::Str(s) | V::Sig(s) => s.clone(),
                _ => panic!(),
            };
        }
        let args = Reader::new(&bytes[h.next_multiple_of(8)..], 0, true)
            .decode(&headers[8])
            .unwrap();
        let dest = &headers[6];
        let member = &headers[3];
        let path = &headers[1];
        let Some(result) = shared.lock().unwrap().answer(dest, path, member, &args) else {
            return;
        };
        if member == "GetAddress" {
            assert_eq!(dest, ":1.91");
            write_reply(&mut stream, 2, word(8), s("bad-address"), ":1.92");
        }
        if member == "Hello" {
            write_reply(&mut stream, 4, word(8), s("signal"), dest);
            write_reply(&mut stream, 2, word(8) + 90, s("different serial"), dest);
        }
        let case = shared.lock().unwrap().case;
        if case == "stalled" && member == "Hello" {
            stream.write_all(b"l").unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
            return;
        }
        if (case == "peer-cache" && member == "GetItems" && !dest.is_empty())
            || case == "indexed-children"
                && (member == "GetConnectionUnixProcessID"
                    || (path == "/panel" && member == "GetChildren"))
        {
            write_reply(&mut stream, 3, word(8), s("unknown method"), dest);
        } else if member == "Hello" && case == "big-endian" {
            write_big_endian_hello(&mut stream, word(8));
        } else {
            write_reply(&mut stream, 2, word(8), result, dest);
        }
    }
}

// Build a complete big-endian method return independently of the codec.
fn write_big_endian_hello(stream: &mut UnixStream, serial: u32) {
    let mut fields = vec![5, 1, b'u', 0];
    fields.extend(serial.to_be_bytes());
    fields.extend([7, 1, b's', 0]);
    let sender = b"org.freedesktop.DBus";
    fields.extend((sender.len() as u32).to_be_bytes());
    fields.extend(sender);
    fields.push(0);
    fields.resize(fields.len().next_multiple_of(8), 0);
    fields.extend([8, 1, b'g', 0, 1, b's', 0]);
    let data = [0, 0, 0, 5, b':', b'1', b'.', b'9', b'0', 0];
    let mut frame = vec![b'B', 2, 0, 1];
    frame.extend((data.len() as u32).to_be_bytes());
    frame.extend(8_u32.to_be_bytes());
    frame.extend((fields.len() as u32).to_be_bytes());
    frame.extend(fields);
    frame.resize(frame.len().next_multiple_of(8), 0);
    frame.extend(data);
    stream.write_all(&frame).unwrap();
}

struct Fixture {
    dir: PathBuf,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    address: String,
}
impl Fixture {
    fn new(case: &'static str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let unique = format!(
            "p1-a11y-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(&unique);
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let (listener, address) = if case == "abstract" {
            (
                UnixListener::bind_addr(
                    &SocketAddr::from_abstract_name(format!("{unique} +")).unwrap(),
                )
                .unwrap(),
                format!("unix:abstract={unique}%20%2B"),
            )
        } else {
            (
                UnixListener::bind(dir.join("spi socket")).unwrap(),
                format!("unix:path={}/spi%20socket", dir.display()),
            )
        };
        let comp = UnixListener::bind(dir.join("minde-ipc.sock")).unwrap();
        let state = Arc::new(Mutex::new(State {
            case,
            address: address.clone(),
            ..State::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = vec![];
        let mut listeners = vec![(listener, true), (comp, false)];
        if case == "peer-cache" {
            listeners.push((UnixListener::bind(dir.join("app.sock")).unwrap(), true));
        }
        for (listener, is_bus) in listeners {
            let shared = state.clone();
            let done = stop.clone();
            listener.set_nonblocking(true).unwrap();
            threads.push(thread::spawn(move || {
                while !done.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut s, _)) if !is_bus => {
                            let mut expr = String::new();
                            s.read_to_string(&mut expr).unwrap();
                            let mut state = shared.lock().unwrap();
                            state.queries.push(expr.clone());
                            let locked = state.locked
                                || state.case == "lock-third" && state.queries.len() >= 3;
                            let reply = if let Some(reply) = &state.reply {
                                reply.as_str()
                            } else if expr == "(wm-session-locked?)" {
                                if locked { "(ok #t)" } else { "(ok #f)" }
                            } else if locked {
                                "(ok locked)"
                            } else if expr.contains("assist-claim") {
                                if expr == r##"(eq? 'granted (assq-ref (guidance! "assist-claim" '("case:1" 42 "click" "push-button" "OK" #f #f)) 'status))"##
                                    && state.queries.iter().filter(|e| e.contains("assist-claim")).count() == 1
                                {
                                    "(ok #t)"
                                } else {
                                    "(ok #f)"
                                }
                            } else if expr.contains("wm-map-surface-rect") {
                                assert!(
                                    expr.contains("(wm-map-surface-rect 42 12 19 25 40 350 240)")
                                );
                                match state.case {
                                    "locate-hidden" => "(ok #f)",
                                    "locate-move" if state.queries.len() >= 3 => {
                                        "(ok (8 -14 42 25 40))"
                                    }
                                    _ => "(ok (7 -14 42 25 40))",
                                }
                            } else if state.case == "surfaces" && expr.contains("(cdr title)") {
                                "(ok (23 (34 92 128578 10) (97 98 99)))"
                            } else if state.case == "retarget" && state.queries.len() == 3 {
                                "(ok (24 (65)))"
                            } else {
                                "(ok (23 (34 92 128578 10)))"
                            };
                            if state.case == "slow-batch" {
                                thread::sleep(Duration::from_millis(750));
                                let _ = s.write_all(reply.as_bytes());
                            } else {
                                s.write_all(reply.as_bytes()).unwrap();
                            }
                        }
                        Ok((s, _)) => bus(s, &shared),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1))
                        }
                        Err(e) => panic!("{e}"),
                    }
                }
            }));
        }
        Self {
            dir,
            state,
            stop,
            threads,
            address,
        }
    }
    fn call(&self, args: &[&str], input: &str) -> Output {
        self.run(args, input, true, false)
    }
    fn run(&self, args: &[&str], input: &str, cache: bool, discovery: bool) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mindectl-ipc"));
        cmd.arg("a11y")
            .args(args)
            .env_remove("MINDE_NO_NATIVE_CTL")
            .env_remove("MINDE_GUILE")
            .env("XDG_RUNTIME_DIR", &self.dir)
            .env(
                "AT_SPI_BUS_ADDRESS",
                if discovery { "" } else { &self.address },
            )
            .env("DBUS_SESSION_BUS_ADDRESS", &self.address)
            .env("MINDE_A11Y_SNAPSHOT", if cache { "1" } else { "0" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
    fn count(&self, path: &str, member: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(p, m)| p == path && m == member)
            .count()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for t in self.threads.drain(..) {
            if !thread::panicking() {
                t.join().unwrap();
            }
        }
        fs::remove_dir_all(&self.dir).unwrap();
    }
}
fn status(output: Output, code: i32) -> String {
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{:.1024} {}",
        stdout,
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}
fn err(f: &Fixture, args: &[&str], code: &str) {
    assert!(status(f.call(args, ""), 1).contains(&format!(r#""error": "{code}""#)));
}
fn tree(f: &Fixture) -> String {
    status(f.call(&["tree", "42"], ""), 0)
}

#[test]
fn surfaces_recommend_a_ready_tree_before_visual_capture() {
    let f = Fixture::new("surfaces");
    let output = Command::new(env!("CARGO_BIN_EXE_mindectl-ipc"))
        .args(["surfaces", "42"])
        .env("XDG_RUNTIME_DIR", &f.dir)
        .env("AT_SPI_BUS_ADDRESS", &f.address)
        .env("DBUS_SESSION_BUS_ADDRESS", &f.address)
        .output()
        .unwrap();
    let result = status(output, 0).split_whitespace().collect::<String>();
    assert_eq!(
        result.matches(r#""recommended":true"#).count(),
        1,
        "{result}"
    );
    let (_, helpers) = result.split_once(r#""name":"a11y""#).unwrap();
    let (a11y, visual) = helpers.split_once(r#""name":"visual""#).unwrap();
    assert!(
        visual.contains(
            r#""call","screenshot","((window.42)(focus.#t)(grid.100))","--wait","--json"]"#
        ),
        "{visual}"
    );
    assert!(
        a11y.contains(r#""ready":true"#) && a11y.contains(r#""recommended":true"#),
        "{result}"
    );
    assert!(!a11y.contains(r#""reason":"#));
}

#[test]
fn unique_window_widget_and_scope_before_mutation() {
    for (case, expected) in [
        ("duplicate-window", "ambiguous"),
        ("duplicate-widget", "ambiguous"),
        ("duplicate-scope", "ambiguous"),
        ("other-window", "not-found"),
        ("disabled", "disabled"),
    ] {
        let f = Fixture::new(case);
        err(
            &f,
            &[
                "click",
                "42",
                "--within-role",
                "panel",
                "--within-name",
                "Section",
                "--role",
                "push-button",
                "--name",
                "OK",
            ],
            expected,
        );
        assert!(f.state.lock().unwrap().mutations.is_empty());
        assert_eq!(f.count("/org/a11y/atspi/cache", "GetItems"), 0);
    }
}
#[test]
fn identity_lock_unicode_peer_and_filesystem_order() {
    let f = Fixture::new("");
    let result = tree(&f);
    assert!(result.contains(r#"\"\\\ud83d\ude42\n"#));
    let expr = f.state.lock().unwrap().queries[0].clone();
    for field in [
        "wm-session-locked?",
        "wm-window-pid 42",
        "wm-window-title 42",
        "char->integer",
    ] {
        assert!(expr.contains(field));
    }
    for (reply, code, key) in [
        ("(ok locked)", 1, "locked"),
        ("(ok #f)", 1, "unknown-window"),
        ("(error bad)", 1, "unknown-window"),
        ("incomplete", 3, "transport"),
        ("(ok (23 (55296)))", 3, "transport"),
    ] {
        f.state.lock().unwrap().reply = Some(reply.into());
        assert!(status(f.call(&["tree", "42"], ""), code).contains(key));
    }
    f.state.lock().unwrap().reply = None;
    fs::create_dir(f.dir.join("public")).unwrap();
    fs::create_dir(f.dir.join("child")).unwrap();
    std::os::unix::fs::symlink(f.dir.join("child"), f.dir.join("public/link")).unwrap();
    let path = f.dir.join("public/link/../minde-ipc.sock");
    status(
        f.call(
            &[
                "tree",
                "--window",
                "42",
                "--ipc-socket",
                path.to_str().unwrap(),
            ],
            "",
        ),
        0,
    );
    status(
        f.call(
            &[
                "tree",
                "--window",
                "42",
                "--ipc-socket",
                "/nonexistent/socket",
            ],
            "",
        ),
        3,
    );
    f.state.lock().unwrap().locked = true;
    err(&f, &["tree", "--pid", "23", "--title", TITLE], "locked");
}
#[test]
fn cli_rejects_duplicate_targets_before_ipc() {
    let f = Fixture::new("");
    for flag in ["--window=43", "--ipc-socket=/another.sock"] {
        let output = f.call(&["tree", "42", flag], "");
        assert!(String::from_utf8_lossy(&output.stderr).contains("only once"));
        assert_eq!(status(output, 2), "");
    }
    let negative = f.call(&["tree", "--window", "-1"], "");
    assert!(status(negative, 2).contains("invalid-target"));
    assert!(f.state.lock().unwrap().queries.is_empty());
}
#[test]
fn assistant_permit_is_consumed_at_the_last_identity_check() {
    let f = Fixture::new("");
    let args = [
        "click",
        "42",
        "--role",
        "push-button",
        "--name",
        "OK",
        "--permit",
        "case:1",
    ];
    // Widget discovery and ambiguity handling run before the permit
    // check. An unavailable target cannot spend an authorized click.
    let mut missing = args;
    missing[5] = "Missing";
    err(&f, &missing, "not-found");
    assert!(
        !f.state
            .lock()
            .unwrap()
            .queries
            .iter()
            .any(|e| e.contains("assist-claim"))
    );
    status(f.call(&args, ""), 0);
    err(&f, &args, "not-authorized");
    let mut invalid = args;
    invalid[7] = "case:1\") (error \"oops\"";
    err(&f, &invalid, "not-authorized");
    let state = f.state.lock().unwrap();
    assert_eq!(state.mutations.len(), 1);
    assert!(
        state
            .queries
            .last()
            .unwrap()
            .contains(r#"case:1\") (error \"oops\""#)
    );
    drop(state);
    status(f.call(&["batch", "42", "--permit", "case:1"], "[]"), 2);
    status(
        f.call(&["focus", "42", "--permit", "case:1", "--name", "OK"], ""),
        2,
    );
}
#[test]
fn complete_partial_empty_and_invalid_cache_lists() {
    let f = Fixture::new("");
    let expected = tree(&f);
    assert!(expected.contains(r"\u00dcbersicht"));
    assert_eq!(f.count("/org/a11y/atspi/cache", "GetItems"), 1);
    for p in ["/frame", "/panel", "/entry", "/ok"] {
        assert_eq!(f.count(p, "GetChildren"), 0);
    }
    for case in [
        "partial",
        "empty",
        "qt-cache-signature",
        "bad-index",
        "manages",
        "stale-state",
        "short-state",
        "defunct",
        "duplicate-row",
    ] {
        let f = Fixture::new(case);
        assert_eq!(tree(&f), expected, "{case}");
        assert!(f.count("/panel", "GetChildren") > 0, "{case}");
    }
    let f = Fixture::new("");
    assert_eq!(
        status(f.run(&["tree", "42"], "", false, false), 0),
        expected
    );
    assert_eq!(f.count("/org/a11y/atspi/cache", "GetItems"), 0);
}
#[test]
fn stale_selector_misses_ambiguity_and_reparenting_retry_live() {
    let f = Fixture::new("stale-name");
    err(&f, &["find", "42", "--name", "Übersicht"], "not-found");
    status(f.call(&["find", "42", "--name", "Edited"], ""), 0);
    assert!(f.count("/panel", "GetChildren") >= 2);
    let f = Fixture::new("stale-ambiguity");
    status(f.call(&["find", "42", "--name", "OK"], ""), 0);
    assert!(f.count("/panel", "GetChildren") > 0);
    let f = Fixture::new("moved");
    status(f.call(&["find", "42", "--name", "OK"], ""), 0);
    assert!(f.count("/panel", "GetChildren") > 0);
}
#[test]
fn scope_depth_and_4096_node_boundary() {
    let f = Fixture::new("");
    let args = ["tree", "42", "--within-name", "Section", "--depth", "1"];
    let body = status(f.call(&args, ""), 0);
    assert!(body.contains(r#"{"depth": 0, "role": "panel", "name": "Section"}"#));
    assert!(body.contains(r"\u00dcbersicht"));
    err(
        &f,
        &["tree", "42", "--within-name", "Section", "--depth", "0"],
        "not-found",
    );
    let wide = Fixture::new("wide-deep");
    let output = wide.run(&["tree", "42"], "", false, false);
    assert!(status(output, 1).contains("tree-limit"));
    assert_eq!(wide.count("/child0", "GetChildren"), 1);
    err(&Fixture::new("limit"), &["tree", "42"], "tree-limit");
    assert_eq!(
        tree(&Fixture::new("exact-limit"))
            .matches(r#""depth": "#)
            .count(),
        4096
    );
}
const INTERACTIVE: &str = concat!(
    r#"[{"depth": 2, "role": "text", "name": "\u00dcbersicht"}, "#,
    r#"{"depth": 2, "role": "push-button", "name": "OK"}, "#,
    r#"{"depth": 2, "role": "panel", "name": "/action"}, "#,
    r#"{"depth": 2, "role": "panel", "name": "/selection"}]"#,
);
#[test]
fn interactive_tree_keeps_only_operable_widgets_cached_and_live() {
    let expected = format!(r#"{{"ok": true, "result": {INTERACTIVE}}}"#);
    let args = ["tree", "42", "--interactive"];
    let f = Fixture::new("interactive");
    assert_eq!(status(f.call(&args, ""), 0).trim(), expected);
    // Cached rows carry the filter bits, so no per-widget calls are needed.
    for member in ["GetState", "GetInterfaces", "GetRoleName"] {
        assert_eq!(f.count("/entry", member), 0, "{member}");
    }
    assert_eq!(
        status(f.run(&args, "", false, false), 0).trim(),
        expected,
        "snapshot disabled"
    );
    assert!(f.count("/entry", "GetState") > 0);
    let lost = Fixture::new("interactive-disconnect");
    assert_eq!(status(lost.call(&args, ""), 0).trim(), expected);

    let shallow = ["tree", "42", "--interactive", "--depth", "1"];
    assert_eq!(
        status(f.call(&shallow, ""), 0).trim(),
        r#"{"ok": true, "result": []}"#
    );
    let full = tree(&f);
    assert_eq!(full.matches(r#""depth": "#).count(), 12);
    assert!(full.contains("/plain") && full.contains("/hidden"));
}
#[test]
fn interactive_flag_is_rejected_outside_tree_before_ipc() {
    let f = Fixture::new("interactive");
    for args in [
        &["find", "42", "--name", "OK", "--interactive"][..],
        &["click", "42", "--interactive", "--name", "OK"],
        &["batch", "42", "--interactive"],
        &["tree", "42", "--interactive=true"],
    ] {
        let output = f.call(args, "");
        assert!(String::from_utf8_lossy(&output.stderr).contains("--interactive"));
        assert_eq!(status(output, 2), "");
    }
    assert!(f.state.lock().unwrap().queries.is_empty());
}
#[test]
fn batch_interactive_applies_to_one_tree_item() {
    let f = Fixture::new("interactive");
    let body = status(
        f.call(
            &["batch", "42"],
            r#"[{"op":"tree","interactive":true},{"op":"tree","interactive":false},{"op":"tree"}]"#,
        ),
        0,
    );
    let prefix = format!(r#"{{"ok":true,"results":[{INTERACTIVE},[{{"depth": 0, "role": "frame""#);
    assert!(body.starts_with(&prefix), "{body}");
    assert_eq!(body.matches("/plain").count(), 2);
    for item in [
        r#"{"op":"tree","interactive":1}"#,
        r#"{"op":"tree","interactive":"true"}"#,
        r#"{"op":"find","name":"OK","interactive":true}"#,
    ] {
        let body = status(f.call(&["batch", "42"], &format!("[{item}]")), 1);
        assert!(
            body.contains(r#""error": "invalid-option""#) && body.contains("interactive"),
            "{body}"
        );
    }
}
#[test]
fn gtk_private_peer_supplies_request_local_cache() {
    let f = Fixture::new("peer-cache");
    f.state.lock().unwrap().reply =
        Some(format!("(ok ({} (34 92 128578 10)))", std::process::id()));
    assert!(tree(&f).contains("Section"));
    assert_eq!(f.count("/org/a11y/atspi/cache", "GetItems"), 2);
    assert_eq!(f.count("/panel", "GetChildren"), 0);
}
#[test]
fn batch_deadline_covers_every_operation() {
    let f = Fixture::new("slow-batch");
    let operations = [r#"{"op":"tree","depth":0}"#; 25].join(",");
    let start = Instant::now();
    let output = status(f.call(&["batch", "42"], &format!("[{operations}]")), 1);
    assert!(output.contains("failed_index") && output.contains("completed"));
    assert!(start.elapsed() < Duration::from_secs(17));
    assert!(f.state.lock().unwrap().queries.len() < 25);
}

#[test]
fn batch_success_pid_title_and_first_failure() {
    let f = Fixture::new("");
    let start = r#"{"op":"find","name":"Übersicht"}"#;
    let edit = r#"{"op":"set-text","name":"\u00dcbersicht","value":""}"#;
    let click = r#"{"op":"click","name":"OK"}"#;
    let found = r#"{"role": "text", "name": "\u00dcbersicht", "bounds": null}"#;
    let body = status(
        f.call(&["batch", "42"], &format!("[{start},{edit},{click}]")),
        0,
    );
    assert_eq!(
        body.trim(),
        format!(r#"{{"ok":true,"results":[{found},true,true]}}"#)
    );
    assert_eq!(f.state.lock().unwrap().mutations.len(), 2);
    let f = Fixture::new("");
    status(
        f.call(
            &["batch", "--pid", "23", "--title", TITLE],
            &format!("[{click}]"),
        ),
        0,
    );
    assert_eq!(f.state.lock().unwrap().queries, ["(wm-session-locked?)"; 3]);
    let f = Fixture::new("");
    let body = status(
        f.call(
            &["batch", "42"],
            &format!(r#"[{start},{{"op":"find","name":"Missing"}},{click}]"#),
        ),
        1,
    );
    assert!(body.contains(&format!(r#""failed_index": 1, "completed": [{found}]"#)));
    assert!(f.state.lock().unwrap().mutations.is_empty());
}
#[test]
fn batch_rechecks_lock_and_identity_both_before_and_after_selection() {
    let click = r#"{"op":"click","name":"OK"}"#;
    for (case, first, next, idx, code) in [
        (
            "lock-third",
            r#"{"op":"find","name":"Übersicht"}"#,
            click,
            1,
            "locked",
        ),
        (
            "lock-on-click",
            click,
            r#"{"op":"inspect","name":"Übersicht"}"#,
            1,
            "locked",
        ),
        ("retarget", click, click, 0, "unknown-window"),
    ] {
        let f = Fixture::new(case);
        let reply = f.call(&["batch", "42"], &format!("[{first},{next}]"));
        assert!(reply.stderr.is_empty());
        let body = status(reply, 1);
        assert!(
            body.contains(&format!(r#""error": "{code}""#))
                && body.contains(&format!(r#""failed_index": {idx}"#)),
            "{body}"
        );
        let st = f.state.lock().unwrap();
        assert_eq!(st.mutations.len(), usize::from(case == "lock-on-click"));
        if case == "lock-on-click" {
            assert_eq!(st.queries.len(), 4);
            assert!(body.contains(r#""completed": [true]"#));
        }
    }
}
#[test]
fn mutation_invalidates_getitems_and_lost_reply_never_replays() {
    let f = Fixture::new("");
    let body = status(
        f.call(
            &["batch", "42"],
            r#"[{"op":"tree"},{"op":"click","name":"OK"},{"op":"tree"}]"#,
        ),
        0,
    );
    assert!(body.contains(r"\u00dcbersicht") && body.contains("Edited"));
    assert_eq!(f.count("/org/a11y/atspi/cache", "GetItems"), 1);
    let f = Fixture::new("lost");
    let body = status(f.call(&["click", "42", "--name", "OK"], ""), 3);
    assert!(body.contains("transport"));
    assert_eq!(f.state.lock().unwrap().mutations.len(), 1);
}
#[test]
fn output_byte_limit_preserves_completed_mutations() {
    let f = Fixture::new("size");
    let body=status(f.call(&["batch","42"],r#"[{"op":"focus","name":"OK"},{"op":"tree"},{"op":"tree"},{"op":"click","name":"OK"}]"#),1);
    assert!(body.len() <= 16 << 20);
    for part in [
        r#""code": "response-too-large""#,
        r#""failed_index": 2"#,
        r#""completed": [true,["#,
    ] {
        assert!(body.contains(part));
    }
    assert_eq!(f.state.lock().unwrap().mutations.len(), 1);
}
#[test]
fn validate_entire_batch_and_separate_streams() {
    let f = Fixture::new("");
    let output = f.call(&["batch", "42"], "[]");
    assert!(output.stderr.is_empty());
    assert_eq!(status(output, 0).trim(), r#"{"ok":true,"results":[]}"#);
    let output = f.call(&["tree", "42", "--bad-option"], "");
    assert!(String::from_utf8_lossy(&output.stderr).contains("--bad-option"));
    assert!(status(output, 2).is_empty());
    for (input, code) in [
        ("[1]", "invalid-operation"),
        ("[{\"op\":\"tree\",\"what\":1}]", "invalid-option"),
        ("[{\"op\":\"tree\",\"depth\":false}]", "invalid-option"),
        ("[{\"op\":\"click\",\"name\":\"OK\"},]", "invalid-batch"),
    ] {
        let body = status(f.call(&["batch", "42"], input), 1);
        assert!(body.contains(code), "{body}");
    }
    assert!(f.state.lock().unwrap().mutations.is_empty());
    assert_eq!(f.count("/org/freedesktop/DBus", "Hello"), 0);
}
#[test]
fn session_bus_discovery_abstract_socket_and_request_local_bus() {
    for case in ["", "abstract", "big-endian"] {
        let f = Fixture::new(case);
        let body = status(f.run(&["tree", "42"], "", true, true), 0);
        assert!(body.contains(r"\u00dcbersicht"));
        assert_eq!(f.count("/org/a11y/bus", "GetAddress"), 1);
        assert_eq!(f.count("/org/freedesktop/DBus", "Hello"), 2);
    }
}
#[test]
fn shared_compositor_directory_refused_before_any_query() {
    let f = Fixture::new("");
    fs::set_permissions(&f.dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(status(f.call(&["tree", "42"], ""), 3).contains("transport"));
    assert!(f.state.lock().unwrap().queries.is_empty());
}

#[test]
fn both_endian_orders_alignment_variants_dicts_and_scalar_widths() {
    assert!(array("u", []).array("u").unwrap().is_empty());
    let mut bytes = vec![];
    let values = vec![
        V::Byte(255),
        V::Bool(true),
        V::I16(-303),
        V::U16(65530),
        V::I32(-123),
        V::U32(76543),
        V::I64(-11223344),
        V::U64(u64::MAX),
        V::Double(3.5),
        s("ß"),
        V::Path("/path".into()),
        V::Sig("(a{sv})".into()),
        V::Struct(vec![array(
            "{sv}",
            [V::Dict(vec![s("text"), V::Variant(Box::new(s("🙂")))])],
        )]),
    ];
    for v in &values {
        wire::encode(&mut bytes, v).unwrap();
    }
    let mut r = Reader::new(&bytes, 0, true);
    assert_eq!(r.decode(&wire::signature(&values)).unwrap(), values);
    assert_eq!(r.pos, bytes.len());
    // Independently assembled big-endian y(ni)av with a double in a variant.
    let mut bytes = vec![
        42, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xfe, 0, 0, 0, 0, 1, 0, 0, 0, 0, 12, 1, b'd', 0, 0,
    ];
    bytes.extend(3.5_f64.to_be_bytes());
    assert_eq!(
        Reader::new(&bytes, 0, false).decode("y(ni)av").unwrap(),
        [
            V::Byte(42),
            V::Struct(vec![V::I16(-2), V::I32(256)]),
            array("v", [V::Variant(Box::new(V::Double(3.5)))])
        ]
    );
    for (sig, bytes) in [
        ("a()", vec![0; 4]),
        ("b", vec![7, 0, 0, 0]),
        ("v", vec![1, b'a', 0]),
        ("au", vec![5, 0, 0, 0, 0, 0, 0, 0, 0]),
    ] {
        assert!(Reader::new(&bytes, 0, true).decode(sig).is_err());
    }
}

/// Linux stores the listener's credentials at listen time. With a subordinate
/// UID mapping we can prove that neither protocol sends its first byte to a
/// foreign process. Guix build containers may disable nested user namespaces.
#[test]
fn foreign_listener_receives_neither_scheme_nor_sasl() {
    const CHILD: &str = "MINDE_TEST_FOREIGN_A11Y_LISTENER";
    if std::env::var_os(CHILD).is_some() {
        // Drop credentials in this dedicated process after the loader has
        // resolved the test binary and any libraries in a private profile.
        assert_eq!(unsafe { libc::setgid(1) }, 0);
        assert_eq!(unsafe { libc::setuid(1) }, 0);
        let mut peers = Vec::new();
        for name in ["compositor", "bus"] {
            let server = UnixListener::bind(name).unwrap();
            fs::set_permissions(name, fs::Permissions::from_mode(0o666)).unwrap();
            server.set_nonblocking(true).unwrap();
            peers.push(server);
        }
        fs::write("ready", []).unwrap();
        for server in peers {
            let end = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                match server.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
                        break;
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < end =>
                    {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) => panic!("foreign peer: {e}"),
                }
            }
        }
        return;
    }
    let f = Fixture::new("");
    let directory = f.dir.join("foreign");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o733)).unwrap();
    let opts = [
        "--map-root-user",
        "--map-auto",
        "--setuid",
        "1",
        "--setgid",
        "1",
    ];
    if !Command::new("unshare")
        .args(opts)
        .arg("true")
        .status()
        .is_ok_and(|s| s.success())
    {
        eprintln!("foreign UID integration requires subordinate UID mappings");
        return;
    }
    let mut child = Command::new("unshare")
        .args(["--map-root-user", "--map-auto"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "foreign_listener_receives_neither_scheme_nor_sasl",
        ])
        .env(CHILD, "1")
        .current_dir(&directory)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while !directory.join("ready").is_file() {
        if child.try_wait().unwrap().is_some() {
            panic!("{:?}", child.wait_with_output().unwrap());
        }
        assert!(std::time::Instant::now() < end);
        thread::sleep(Duration::from_millis(5));
    }
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = directory.join("compositor");
    let body = status(
        f.call(
            &[
                "tree",
                "--window",
                "42",
                "--ipc-socket",
                socket.to_str().unwrap(),
            ],
            "",
        ),
        3,
    );
    assert!(body.contains("calling user ID"), "{body}");
    let o = Command::new(env!("CARGO_BIN_EXE_mindectl-ipc"))
        .args(["a11y", "tree", "42"])
        .env_remove("MINDE_NO_NATIVE_CTL")
        .env_remove("MINDE_GUILE")
        .env("XDG_RUNTIME_DIR", &f.dir)
        .env(
            "AT_SPI_BUS_ADDRESS",
            format!("unix:path={}", directory.join("bus").display()),
        )
        .output()
        .unwrap();
    assert!(status(o, 1).contains("untrusted D-Bus peer UID"));
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn inspected_text_value_states_custom_roles_and_password_redaction() {
    let f = Fixture::new("inspect");
    let body = status(f.call(&["inspect", "42", "--name", "Übersicht"], ""), 0);
    for part in [
        r#""states": ["enabled", "read-only"]"#,
        r#""text": "visible""#,
        r#""text_truncated": true"#,
        r#""value": 1.5"#,
    ] {
        assert!(body.contains(part), "{body}");
    }
    let f = Fixture::new("password");
    let body = status(f.call(&["inspect", "42", "--name", "Übersicht"], ""), 0);
    assert!(body.contains(r#""text": null"#) && body.contains(r#""value": null"#));
    assert_eq!(f.count("/entry", "GetText"), 0);
    let f = Fixture::new("extended");
    assert!(tree(&f).contains("custom-widget"));
}
#[test]
fn select_focus_invoke_bounds_and_declined_actions() {
    let reordered = Fixture::new("select-reordered");
    err(
        &reordered,
        &["select", "42", "--name", "Section", "--value", "OK"],
        "stale-target",
    );
    assert!(reordered.state.lock().unwrap().mutations.is_empty());
    let f = Fixture::new("select");
    status(
        f.call(&["select", "42", "--name", "Section", "--value", "OK"], ""),
        0,
    );
    status(f.call(&["focus", "42", "--name", "OK"], ""), 0);
    status(
        f.call(&["invoke", "42", "--name", "OK", "--action", "click"], ""),
        0,
    );
    assert_eq!(
        f.state.lock().unwrap().mutations,
        [
            "SelectChild /panel [I32(1)]",
            "GrabFocus /ok []",
            "DoAction /ok [I32(0)]"
        ]
    );
    err(
        &f,
        &["invoke", "42", "--name", "OK", "--action", "Click"],
        "unsupported-action",
    );
    let f = Fixture::new("decline");
    err(&f, &["click", "42", "--name", "OK"], "action-failed");
    let f = Fixture::new("screen");
    let body = status(f.call(&["find", "42", "--name", "OK"], ""), 0);
    assert!(
        body.contains(
            r#""bounds": {"x": 12, "y": 19, "width": 25, "height": 40, "space": "window"}"#
        )
    );
}
#[test]
fn locate_requires_an_unchanged_root_and_real_window_extents() {
    let args = ["locate", "42", "--name", "OK"];
    let f = Fixture::new("locate");
    let body = status(f.call(&args, ""), 0);
    assert!(body.contains(r#""status": "verified""#));
    assert!(body.contains(r#""x": -14, "y": 42, "width": 25, "height": 40, "space": "logical""#));
    for (case, reason) in [
        ("screen", "screen-fallback"),
        ("unknown-toolkit", "unsupported-toolkit"),
        ("locate-move", "changed"),
        ("locate-hidden", "unverified-surface"),
    ] {
        let f = Fixture::new(case);
        let body = status(f.call(&args, ""), 0);
        assert!(
            body.contains(r#""status": "unavailable""#) && body.contains(reason),
            "{body}"
        );
        assert!(!body.contains("logical"));
        assert!(f.state.lock().unwrap().mutations.is_empty());
    }
    let missing = status(f.call(&["locate", "42", "--name", "Übersicht"], ""), 0);
    assert!(missing.contains("no-bounds"));
    let f = Fixture::new("duplicate-widget");
    err(&f, &args, "ambiguous");
    assert_eq!(f.count("/org/a11y/atspi/cache", "GetItems"), 0);
    assert!(f.state.lock().unwrap().mutations.is_empty());
}
#[test]
fn locate_checks_the_whole_path_including_a_named_scope() {
    for (case, reason) in [
        ("locate-menu", "separate-surface"),
        ("locate-clip", "clipped"),
        ("locate-reparent", "changed"),
        ("locate-rename", "changed"),
        ("locate-offscreen", "hidden"),
    ] {
        let f = Fixture::new(case);
        let body = status(
            f.call(
                &["locate", "42", "--within-name", "Section", "--name", "OK"],
                "",
            ),
            0,
        );
        assert!(
            body.contains(r#""status": "unavailable""#)
                && body.contains(reason)
                && !body.contains("logical"),
            "{case}: {body}"
        );
        assert!(f.state.lock().unwrap().mutations.is_empty());
    }
}

#[test]
fn native_calls_are_independent_of_old_daemon_and_pid_mode_needs_no_compositor() {
    let f = Fixture::new("");
    let old_dir = f.dir.join("minde");
    fs::create_dir(&old_dir).unwrap();
    let listener = UnixListener::bind(old_dir.join("a11y.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::remove_file(f.dir.join("minde-ipc.sock")).unwrap();
    for _ in 0..2 {
        status(f.call(&["tree", "--pid", "23", "--title", TITLE], ""), 0);
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(f.count("/org/freedesktop/DBus", "Hello"), 2);
    assert!(f.state.lock().unwrap().queries.is_empty());
    err(&f, &["tree", "--pid", "24", "--title", TITLE], "not-found");
}

#[test]
fn lost_optional_cache_exchange_reconnects_and_resolves_target_live() {
    let f = Fixture::new("cache-disconnect");
    assert!(tree(&f).contains(r"\u00dcbersicht"));
    assert_eq!(f.count("/org/freedesktop/DBus", "Hello"), 2);
    assert_eq!(
        f.count("/org/freedesktop/DBus", "GetConnectionUnixProcessID"),
        2
    );
    assert_eq!(f.count("/panel", "GetChildren"), 1);
}

#[test]
fn stalled_partial_dbus_frame_times_out_before_dispatch() {
    let f = Fixture::new("stalled");
    assert!(status(f.call(&["click", "42", "--name", "OK"], ""), 1).contains("time limit"));
    assert!(f.state.lock().unwrap().mutations.is_empty());
}
#[test]
fn indexed_children_and_pid_fallback() {
    let f = Fixture::new("indexed-children");
    status(f.run(&["find", "42", "--name", "OK"], "", false, false), 0);
    assert_eq!(f.count(ROOT, "GetProcessId"), 1);
    assert_eq!(f.count("/panel", "GetChildAtIndex"), 2);
}
#[test]
fn discover_session_bus_at_default_runtime_path() {
    let f = Fixture::new("");
    std::os::unix::fs::symlink(f.dir.join("spi socket"), f.dir.join("bus")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_mindectl-ipc"))
        .args(["a11y", "tree", "42"])
        .env_remove("MINDE_NO_NATIVE_CTL")
        .env_remove("MINDE_GUILE")
        .env_remove("AT_SPI_BUS_ADDRESS")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env("XDG_RUNTIME_DIR", &f.dir)
        .output()
        .unwrap();
    assert!(status(out, 0).contains(r"\u00dcbersicht"));
    assert_eq!(f.count("/org/a11y/bus", "GetAddress"), 1);
}

#[test]
fn window_lookup_distinguishes_empty_registry_pid_and_title_mismatch() {
    let empty = Fixture::new("empty-registry");
    let body = status(
        empty.call(&["tree", "--pid", "23", "--title", TITLE], ""),
        1,
    );
    assert!(body.contains(r#""error": "not-found""#), "{body}");
    assert!(body.contains(r#""reason": "registry-empty""#), "{body}");

    let f = Fixture::new("");
    let bad_pid = status(f.call(&["tree", "--pid", "24", "--title", TITLE], ""), 1);
    assert!(bad_pid.contains(r#""error": "not-found""#), "{bad_pid}");
    assert!(
        bad_pid.contains(r#""reason": "app-not-found""#),
        "{bad_pid}"
    );
    assert!(
        !bad_pid.contains("23") && !bad_pid.contains("Übersicht"),
        "{bad_pid}"
    );

    let bad_title = status(
        f.call(&["tree", "--pid", "23", "--title", "Different Window"], ""),
        1,
    );
    assert!(bad_title.contains(r#""error": "not-found""#), "{bad_title}");
    assert!(
        bad_title.contains(r#""reason": "frame-not-found""#),
        "{bad_title}"
    );
    assert!(!bad_title.contains(TITLE), "{bad_title}");
}

#[test]
fn ambiguous_match_reports_ancestor_breadcrumbs_for_disambiguation() {
    let f = Fixture::new("duplicate-menu");
    let body = status(f.call(&["find", "42", "--name", "Flip Vertically"], ""), 1);
    assert!(body.contains(r#""error": "ambiguous""#), "{body}");
    assert!(body.contains("--within-name"), "{body}");
    assert!(
        body.contains("Image") && body.contains("Transform"),
        "{body}"
    );
    assert!(body.contains("Layer"), "{body}");
    // Disambiguating with --within-name succeeds cleanly.
    let ok = status(
        f.call(
            &[
                "find",
                "42",
                "--within-name",
                "Image",
                "--name",
                "Flip Vertically",
            ],
            "",
        ),
        0,
    );
    assert!(ok.contains(r#""ok": true"#), "{ok}");

    // Locking mid-lookup must discard breadcrumb diagnostics and report locked.
    let locked = Fixture::new("lock-on-ambiguous");
    let body = status(locked.call(&["find", "42", "--role", "menu-item"], ""), 1);
    assert!(body.contains(r#""error": "locked""#), "{body}");
    assert!(
        !body.contains("Image") && !body.contains("Layer") && !body.contains("Flip Vertically"),
        "{body}"
    );
}

#[test]
fn wave4_a11y_json_flag_set_text_error_empty_title_role_mismatch_and_bounds() {
    let f = Fixture::new("interactive");
    // Bare --json is accepted as a no-op; --json=val is rejected.
    let ok = status(f.call(&["tree", "42", "--interactive", "--json"], ""), 0);
    assert_eq!(
        ok.trim(),
        format!(r#"{{"ok": true, "result": {INTERACTIVE}}}"#)
    );
    let bad_json = f.call(&["tree", "42", "--json=true"], "");
    assert_eq!(status(bad_json, 2), "");

    // Positional text and unknown options on set-text never echo sensitive payloads.
    let bad_set = f.call(
        &[
            "set-text",
            "42",
            "--role",
            "text",
            "--name",
            "Übersicht",
            "secret-val",
        ],
        "",
    );
    let stderr = String::from_utf8_lossy(&bad_set.stderr).into_owned();
    assert_eq!(status(bad_set, 2), "");
    assert!(stderr.contains("--value TEXT"), "{stderr}");
    assert!(!stderr.contains("secret-val"), "{stderr}");
    let bad_flag = f.call(&["set-text", "42", "--SECRET-TOKEN"], "");
    let stderr_flag = String::from_utf8_lossy(&bad_flag.stderr).into_owned();
    assert_eq!(status(bad_flag, 2), "");
    assert!(!stderr_flag.contains("SECRET-TOKEN"), "{stderr_flag}");
    let value_flag_missing = f.call(&["set-text", "42", "--name", "OK", "--value"], "");
    assert_eq!(status(value_flag_missing, 2), "");
    let value_attached_json = status(
        f.call(&["set-text", "42", "--role", "text", "--value=--json"], ""),
        0,
    );
    assert!(
        value_attached_json.contains(r#""ok": true"#),
        "{value_attached_json}"
    );

    // Empty window title reports distinct reason empty-title.
    let empty_title = status(f.call(&["tree", "--pid", "23", "--title", ""], ""), 1);
    assert!(
        empty_title.contains(r#""error": "invalid-target""#),
        "{empty_title}"
    );
    assert!(
        empty_title.contains(r#""reason": "empty-title""#),
        "{empty_title}"
    );

    // --bounds includes focused, editable, bounds and bounds_source.
    let with_bounds = status(f.call(&["tree", "42", "--interactive", "--bounds"], ""), 0);
    assert!(with_bounds.contains(r#""focused": false"#), "{with_bounds}");
    assert!(with_bounds.contains(r#""editable": true"#), "{with_bounds}");
    assert!(
        with_bounds.contains(r#""bounds_source": "window""#),
        "{with_bounds}"
    );

    // --bounds outside tree is rejected.
    let bad_bounds = f.call(&["find", "42", "--name", "OK", "--bounds"], "");
    assert_eq!(status(bad_bounds, 2), "");

    // Role mismatch on exact name reports the actual role list.
    let menu = Fixture::new("duplicate-menu");
    let mismatch = status(
        menu.call(
            &["find", "42", "--role", "menu-item", "--name", "Image"],
            "",
        ),
        1,
    );
    assert!(mismatch.contains(r#""error": "not-found""#), "{mismatch}");
    assert!(
        mismatch.contains(r#""reason": "role-mismatch""#),
        "{mismatch}"
    );
    assert!(mismatch.contains(r#"as role [\"menu\"]"#), "{mismatch}");
}

#[test]
fn wave6_a11y_labelled_by_resolves_unnamed_input_and_ignores_controlled_by() {
    let f = Fixture::new("labelled-by");

    // tree --interactive --bounds exposes the same-bus LABELLED_BY (2) target
    // while ignoring CONTROLLED_BY (4) and foreign-bus targets.
    let tree_out = status(f.call(&["tree", "42", "--interactive", "--bounds"], ""), 0);
    assert!(
        tree_out.contains(r#""role": "text", "name": "", "label": "Filename""#),
        "{tree_out}"
    );
    assert!(
        !tree_out.contains(r#""label": "Wrong Controller""#),
        "{tree_out}"
    );

    // CONTROLLED_BY (4) must never match --name.
    err(
        &f,
        &["find", "42", "--role", "text", "--name", "Wrong Controller"],
        "not-found",
    );

    // Same-bus LABELLED_BY (2) resolves both find and set-text on the unnamed input.
    let found = status(
        f.call(&["find", "42", "--role", "text", "--name", "Filename"], ""),
        0,
    );
    assert!(found.contains(r#""ok": true"#), "{found}");

    let set = status(
        f.call(
            &[
                "set-text",
                "42",
                "--role",
                "text",
                "--name",
                "Filename",
                "--value",
                "renamed.png",
            ],
            "",
        ),
        0,
    );
    assert!(set.contains(r#""ok": true"#), "{set}");
    assert!(
        f.state
            .lock()
            .unwrap()
            .mutations
            .iter()
            .any(|m| m.starts_with("SetTextContents /entry")),
        "expected SetTextContents on /entry: {:?}",
        f.state.lock().unwrap().mutations
    );

    // If the live LABELLED_BY target changes before mutation, set-text must
    // refuse and leave the widget untouched.
    let stale = Fixture::new("labelled-by-stale");
    err(
        &stale,
        &[
            "set-text",
            "42",
            "--role",
            "text",
            "--name",
            "Filename",
            "--value",
            "should-not-write",
        ],
        "not-found",
    );
    assert!(stale.state.lock().unwrap().mutations.is_empty());
}

#[test]
fn operation_help_precedes_target_checks_but_never_consumes_option_values() {
    let f = Fixture::new("interactive");
    let help = include_str!("../src/mindectl_ipc/a11y/help.txt");
    for phrase in [
        r#"[{"op": "tree", "interactive": true, "bounds": true}]"#,
        "depth 6",
        "4096",
        "labelled-by",
        "--value=TEXT",
    ] {
        assert!(help.contains(phrase), "{help}");
    }
    for op in [
        "tree", "find", "locate", "inspect", "focus", "invoke", "click", "set-text", "select",
        "batch",
    ] {
        for flag in ["-h", "--help"] {
            for args in [&[op, flag][..], &[op, "42", flag]] {
                let output = f.call(args, "");
                assert!(output.stderr.is_empty());
                assert_eq!(status(output, 0), help);
            }
        }
    }
    for flag in ["--json=1", "--interactive=false", "--bounds=true"] {
        let output = f.call(&["tree", "42", flag], "");
        assert!(String::from_utf8_lossy(&output.stderr).contains("takes no value"));
        assert_eq!(status(output, 2), "");
    }
    let missing = f.call(&["set-text", "42", "--value"], "");
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--value requires a value"));
    assert_eq!(status(missing, 2), "");
    assert!(f.state.lock().unwrap().queries.is_empty());
    let example = help
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("[{"))
        .unwrap();
    let result = status(f.call(&["batch", "42"], example), 0);
    assert!(result.contains(r#""bounds":"#), "{result}");
    for flag in ["-h", "--help"] {
        err(&f, &["find", "42", "--name", flag], "not-found");
        status(
            f.call(&["set-text", "42", "--role", "text", "--value", flag], ""),
            0,
        );
        let invalid = f.call(&["tree", "42", "--", flag], "");
        assert!(!invalid.stderr.is_empty());
        assert_eq!(status(invalid, 2), "");
    }
    for value in ["--value=--help", "--value=-h"] {
        status(f.call(&["set-text", "42", "--role", "text", value], ""), 0);
    }
    let state = f.state.lock().unwrap();
    assert_eq!(state.mutations.len(), 4);
    assert!(state.mutations[0].contains("-h"));
    assert!(state.mutations[1].contains("--help"));
    assert!(state.mutations[2].contains("--help"));
    assert!(state.mutations[3].contains("-h"));
}

#[test]
fn separator_ends_a11y_options_before_or_after_target() {
    let f = Fixture::new("");
    let expected = tree(&f);
    for args in [
        &["tree", "42", "--"][..],
        &["--", "tree", "42"],
        &["tree", "--", "42"],
        &["--json", "tree", "--", "42"],
        &["tree", "--json", "--", "42"],
    ] {
        assert_eq!(status(f.call(args, ""), 0), expected, "{args:?}");
    }
}
