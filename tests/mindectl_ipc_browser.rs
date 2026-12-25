// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise native browser operations against local protocol fixtures.
#![allow(dead_code)]
#[path = "../src/mindectl_ipc/a11y/mod.rs"]
mod a11y;
#[path = "../src/mindectl_ipc/browser/mod.rs"]
mod browser;
#[path = "../src/mindectl_ipc/fallback.rs"]
mod fallback;
#[path = "../src/mindectl_ipc/output.rs"]
mod output;
#[path = "../src/mindectl_ipc/paths.rs"]
mod paths;
#[path = "../src/mindectl_ipc/sexp.rs"]
mod sexp;
#[path = "../src/mindectl_ipc/trace.rs"]
mod trace;
#[path = "../src/mindectl_ipc/transport.rs"]
mod transport;

use browser::{
    broker, frames,
    json::{self, Json, obj},
    ws,
};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
const TITLE: &str = "Résumé ☕";
fn page(id: &str, title: &str) -> Json {
    obj!("targetId"=>id,"title"=>title,"type"=>"page","url"=>"about:blank")
}
fn text() -> String {
    "ß".repeat(380)
}
fn field<'a>(j: &'a Json, k: &str) -> &'a Json {
    j.field(k).unwrap()
}
fn string<'a>(j: &'a Json, k: &str) -> &'a str {
    field(j, k).string().unwrap()
}
fn cp(s: &str) -> String {
    format!(
        "({})",
        s.chars()
            .map(|c| (c as u32).to_string())
            .collect::<Vec<_>>()
            .join(" ")
    )
}
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "minde-browser-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap()
    }
}
struct Server {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}
impl Server {
    fn start<S: Send + 'static>(
        accept: impl Fn() -> std::io::Result<S> + Send + 'static,
        handler: impl Fn(S) + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let handle = thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                match accept() {
                    Ok(conn) => handler(conn),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_micros(200))
                    }
                    Err(e) => panic!("{e}"),
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let result = self.handle.take().unwrap().join();
        if !thread::panicking() {
            result.unwrap()
        }
    }
}
#[derive(Default, Copy, Clone)]
enum Change {
    #[default]
    None,
    Lock,
    Duplicate,
    Replace,
    Navigate,
}
struct State {
    pid: u32,
    title: String,
    app: String,
    windows: Vec<u32>,
    focused: u32,
    locked: bool,
    targets: Vec<Json>,
    active: bool,
    verify_lock: bool,
    change: Change,
    value: Json,
    advertise: Option<u16>,
    calls: Vec<(String, Json)>,
    ipc: Vec<String>,
    pongs: usize,
    disconnects: usize,
}
impl Default for State {
    fn default() -> Self {
        Self {
            pid: 0,
            title: TITLE.into(),
            app: "chromium".into(),
            windows: vec![7, 12],
            focused: 7,
            locked: false,
            targets: vec![page("page-1", TITLE)],
            active: true,
            verify_lock: false,
            change: Change::None,
            value: text().into(),
            advertise: None,
            calls: vec![],
            ipc: vec![],
            pongs: 0,
            disconnects: 0,
        }
    }
}
type Shared = Arc<Mutex<State>>;
fn identity(mut conn: UnixStream, state: &Shared) {
    let mut req = String::new();
    conn.read_to_string(&mut req).unwrap();
    let mut s = state.lock().unwrap();
    s.ipc.push(req.clone());
    assert!(req.contains("wm-session-locked?"));
    let value = if s.locked {
        "locked".into()
    } else if req.contains("desktop-snapshot") {
        format!(
            "({})",
            s.windows
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        )
    } else if s.pid == 0 {
        "#f".into()
    } else if req.contains("focused-window-id")
        && !req.contains(&format!("(eqv? (focused-window-id) {})", s.focused))
    {
        "unfocused".into()
    } else {
        format!("({} {} {})", s.pid, cp(&s.title), cp(&s.app))
    };
    writeln!(conn, "(ok {value})").unwrap()
}
fn exact<const N: usize>(r: &mut impl Read) -> [u8; N] {
    let mut b = [0; N];
    r.read_exact(&mut b).unwrap();
    b
}
fn masked(r: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    let mut header = [0; 2];
    if r.read_exact(&mut header).is_err() {
        return None;
    }
    assert_ne!(header[1] & 128, 0);
    let n = match header[1] & 127 {
        126 => usize::from(u16::from_be_bytes(exact(r))),
        127 => u64::from_be_bytes(exact(r)) as usize,
        n => n as usize,
    };
    let mask = exact::<4>(r);
    let mut b = vec![0; n];
    r.read_exact(&mut b).unwrap();
    for (i, v) in b.iter_mut().enumerate() {
        *v ^= mask[i % 4]
    }
    Some((header[0] & 15, b))
}
fn frame(data: &mut Vec<u8>, opcode: u8, payload: &[u8], fin: bool) {
    data.push(opcode | if fin { 128 } else { 0 });
    match payload.len() {
        0..126 => data.push(payload.len() as u8),
        126..65536 => {
            data.push(126);
            data.extend((payload.len() as u16).to_be_bytes())
        }
        n => {
            data.push(127);
            data.extend((n as u64).to_be_bytes())
        }
    }
    data.extend(payload)
}
fn cdp(conn: TcpStream, state: &Shared) {
    conn.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    conn.set_nodelay(true).unwrap();
    let mut r = BufReader::new(conn);
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    let path = line.split_whitespace().nth(1).unwrap().to_owned();
    let mut key = None;
    loop {
        line.clear();
        assert!(r.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        let (k, v) = line.split_once(':').unwrap();
        if k.eq_ignore_ascii_case("Sec-WebSocket-Key") {
            key = Some(v.trim().to_owned())
        }
    }
    if path == "/json/version" {
        let port = state
            .lock()
            .unwrap()
            .advertise
            .unwrap_or(r.get_ref().local_addr().unwrap().port());
        let body =
            obj!("webSocketDebuggerUrl"=>format!("ws://127.0.0.1:{port}/devtools/browser/test"))
                .compact();
        write!(
            r.get_mut(),
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        return;
    }
    assert_eq!(path, "/devtools/browser/test");
    let accept = ws::accept(&key.unwrap());
    write!(r.get_mut(),"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").unwrap();
    while let Some((op, b)) = masked(&mut r) {
        if op == 10 {
            assert_eq!(b, b"ping");
            state.lock().unwrap().pongs += 1;
            continue;
        }
        assert_eq!(op, 1);
        let req = json::parse(&b).unwrap();
        let method = string(&req, "method");
        let p = field(&req, "params");
        let mut s = state.lock().unwrap();
        s.calls.push((method.into(), p.clone()));
        if method.starts_with("Page.")
            || method.starts_with("Runtime.")
            || method.starts_with("DOM.")
        {
            assert_eq!(string(&req, "sessionId"), "session")
        }
        if method == "Runtime.callFunctionOn" && matches!(s.change, Change::Navigate) {
            assert_eq!(string(p, "objectId"), "verified-global");
            let error = obj!("id"=>field(&req,"id").clone(),"error"=>obj!("message"=>"Execution context was destroyed"));
            let mut bytes = Vec::new();
            frame(&mut bytes, 1, error.compact().as_bytes(), true);
            r.get_mut().write_all(&bytes).unwrap();
            continue;
        }
        let result = match method {
            "Target.getTargets" => obj!("targetInfos"=>s.targets.clone()),
            "Target.attachToTarget" => {
                assert_eq!(p, &obj!("targetId"=>"page-1","flatten"=>true));
                obj!("sessionId"=>"session")
            }
            "Page.getFrameTree" => obj!("frameTree"=>obj!("frame"=>obj!("id"=>"main"))),
            "Page.createIsolatedWorld" => {
                assert_eq!(string(p, "frameId"), "main");
                let id = match string(p, "worldName") {
                    "minde-target" => 73usize,
                    "minde-browser" => 74usize,
                    name => panic!("unexpected world {name}"),
                };
                obj!("executionContextId"=>id)
            }
            "Page.getLayoutMetrics" => {
                obj!("cssVisualViewport"=>obj!("zoom"=>Json::Number("1.25".into())))
            }
            "Runtime.evaluate" | "Runtime.callFunctionOn" => {
                let object = p.get("contextId").is_some();
                let by_value = p.get("returnByValue") != Some(&Json::Bool(false));
                let value = if object {
                    assert!(string(p, "expression").contains("document.hasFocus()"));
                    if s.verify_lock {
                        s.locked = true
                    }
                    s.active.into()
                } else {
                    match s.change {
                        Change::Lock => s.locked = true,
                        Change::Duplicate => s.targets.push(page("page-2", TITLE)),
                        Change::Replace => s.targets = vec![page("page-2", TITLE)],
                        _ => {}
                    }
                    s.value.clone()
                };
                if object && s.active {
                    obj!("result"=>obj!("objectId"=>"verified-global"))
                } else if !by_value {
                    obj!("result"=>obj!("objectId"=>"file-input-1"))
                } else {
                    obj!("result"=>obj!("value"=>value))
                }
            }
            "DOM.setFileInputFiles" => obj!(),
            "Page.captureScreenshot" => obj!("data"=>"mock-png"),
            other => panic!("unexpected CDP method {other}"),
        };
        drop(s);
        let body = obj!("id"=>field(&req,"id").clone(),"result"=>result).compact();
        let mut bytes = vec![];
        frame(&mut bytes, 1, &body.as_bytes()[..7], false);
        frame(&mut bytes, 9, b"ping", true);
        frame(&mut bytes, 0, &body.as_bytes()[7..], true);
        r.get_mut().write_all(&bytes).unwrap()
    }
}
fn marionette(conn: TcpStream, state: &Shared) {
    let mut r = BufReader::new(conn);
    let send = |w: &mut TcpStream, j: Json| {
        let b = j.compact().replace("\\u00df", "ß").replace("\\u2615", "☕");
        write!(w, "{}:{b}", b.len()).unwrap()
    };
    send(
        r.get_mut(),
        obj!("applicationType"=>"gecko","marionetteProtocol"=>3usize),
    );
    loop {
        let mut len = vec![];
        if r.read_until(b':', &mut len).unwrap() == 0 {
            state.lock().unwrap().disconnects += 1;
            return;
        }
        assert_eq!(len.pop(), Some(b':'));
        let mut b = vec![0; std::str::from_utf8(&len).unwrap().parse().unwrap()];
        r.read_exact(&mut b).unwrap();
        let req = json::parse(&b).unwrap();
        let [kind, id, m, p] = req.array().unwrap() else {
            panic!("invalid WebDriver request")
        };
        assert_eq!(kind, &0usize.into());
        let method = m.string().unwrap().strip_prefix("WebDriver:").unwrap();
        let mut s = state.lock().unwrap();
        s.calls.push((method.into(), p.clone()));
        let result = match method {
            "NewSession" => obj!("sessionId"=>"test","capabilities"=>obj!()),
            "GetWindowHandle" => obj!("value"=>"tab"),
            "GetWindowHandles" => Json::Array(vec!["tab".into()]),
            "GetWindowRect" => {
                json::parse(br#"{"x":-1,"y":-1,"width":1162,"height":730}"#).unwrap()
            }
            "GetTitle" => obj!("value"=>TITLE),
            "GetCurrentURL" => obj!("value"=>"about:blank"),
            "SwitchToWindow" => {
                assert_eq!(p, &obj!("handle"=>"tab","focus"=>false));
                obj!()
            }
            "ExecuteScript" if p.get("sandbox").is_some() => {
                assert_eq!(string(p, "sandbox"), "minde-target");
                assert_eq!(field(p, "newSandbox"), &true.into());
                assert!(string(p, "script").contains("document.hasFocus()"));
                obj!("value"=>s.active)
            }
            "ExecuteScript" => obj!("value"=>s.value.clone()),
            "TakeScreenshot" => obj!("value"=>"mock-png"),
            _ => panic!("unexpected Gecko command {method}"),
        };
        drop(s);
        send(
            r.get_mut(),
            Json::Array(vec![1usize.into(), id.clone(), Json::Null, result]),
        )
    }
}
struct Fixture {
    ipc: PathBuf,
    state: Shared,
    servers: Vec<Server>,
    child: Option<Child>,
    temp: Temp,
}
impl Fixture {
    fn new() -> Self {
        let temp = Temp::new();
        let ipc = temp.0.join("control.sock");
        let state = Shared::default();
        let listener = UnixListener::bind(&ipc).unwrap();
        listener.set_nonblocking(true).unwrap();
        let s = state.clone();
        let server = Server::start(
            move || listener.accept().map(|(c, _)| c),
            move |c| identity(c, &s),
        );
        Self {
            ipc,
            state,
            servers: vec![server],
            child: None,
            temp,
        }
    }
    fn setup(gecko: bool) -> Self {
        let mut fixture = Self::new();
        fixture.browser(gecko, true, true, false);
        fixture
    }
    fn browser(&mut self, gecko: bool, inherit: bool, opt_in: bool, explicit: bool) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let profile = self.temp.0.join("profile");
        fs::create_dir(&profile).unwrap();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "read -r line", "browser"]);
        if gecko {
            fs::write(profile.join("MarionetteActivePort"), port.to_string()).unwrap();
            if opt_in {
                cmd.arg("-marionette");
            }
            cmd.arg("-profile").arg(&profile);
            self.state.lock().unwrap().app = "firefox".into()
        } else {
            fs::write(
                profile.join("DevToolsActivePort"),
                format!("{port}\n/devtools/browser/test\n"),
            )
            .unwrap();
            if opt_in {
                cmd.arg(format!(
                    "--remote-debugging-port={}",
                    if explicit { port } else { 0 }
                ));
            }
            cmd.arg(format!("--user-data-dir={}", profile.display()));
        }
        if inherit {
            let fd = listener.as_raw_fd();
            unsafe {
                cmd.pre_exec(move || {
                    if libc::dup2(fd, 200) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let child = cmd.stdin(Stdio::piped()).spawn().unwrap();
        self.state.lock().unwrap().pid = child.id();
        self.child = Some(child);
        listener.set_nonblocking(true).unwrap();
        let s = self.state.clone();
        self.servers.push(Server::start(
            move || listener.accept().map(|(c, _)| c),
            move |c| if gecko { marionette(c, &s) } else { cdp(c, &s) },
        ))
    }
    fn args(&self, op: &str, rest: &[&str], target: bool) -> Vec<OsString> {
        let mut args = vec![
            op.into(),
            "--ipc-socket".into(),
            self.ipc.clone().into_os_string(),
        ];
        if target {
            args.extend(["--window".into(), "7".into()])
        }
        args.extend(rest.iter().map(OsString::from));
        args
    }
    fn raw(&self, op: &str, rest: &[&str], target: bool, input: &str) -> (i32, output::Output) {
        let mut out = output::Output::captured();
        let n = browser::run_with_input(
            &self.args(op, rest, target),
            &mut out,
            &mut input.as_bytes(),
            true,
        );
        (n, out)
    }
    fn invoke(&self, op: &str, rest: &[&str], target: bool, input: &str) -> Json {
        let (n, out) = self.raw(op, rest, target, input);
        let result = json::parse(&out.stdout).unwrap();
        assert_eq!(field(&result, "ok"), &(n == 0).into(), "{result:?}");
        result
    }
    fn run(&self, op: &str, rest: &[&str]) -> Json {
        self.invoke(op, rest, true, "")
    }
    fn batch(&self, items: &str) -> Json {
        self.invoke("batch", &[], true, items)
    }
    fn count(&self, name: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(m, _)| m == name)
            .count()
    }
    fn page_calls(&self) -> Vec<Json> {
        self.state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(m, p)| {
                (m == "Runtime.evaluate" || m == "Runtime.callFunctionOn" || m == "ExecuteScript")
                    && p.get("contextId").is_none()
                    && p.get("sandbox").is_none()
            })
            .map(|(_, p)| p.clone())
            .collect()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            drop(child.stdin.take());
            child.wait().unwrap();
        }
    }
}
fn fail(j: &Json, code: &str) {
    assert_eq!(string(j, "error"), code);
    assert_eq!(field(j, "ok"), &false.into());
    assert!(j.get("result").is_none())
}
fn partial(j: &Json, code: &str, count: usize) {
    fail(j, code);
    assert_eq!(field(j, "failed_index"), &count.into());
    assert_eq!(
        field(j, "completed"),
        &Json::Array(vec![text().into(); count])
    )
}

#[test]
fn cdp_batch_masking_fragmentation_and_byte_lengths() {
    let f = Fixture::setup(false);
    let expression = format!("'{}'", "ü".repeat(180));
    let ops = Json::Array(vec![
        obj!("op"=>"text"),
        obj!("op"=>"eval","expression"=>expression),
    ]);
    assert_eq!(
        field(&f.batch(&ops.compact()), "results"),
        &Json::Array(vec![text().into(); 2])
    );
    assert_eq!(f.count("Target.attachToTarget"), 1);
    assert_eq!(f.count("Page.createIsolatedWorld"), 2);
    assert_eq!(f.page_calls().len(), 2);
    assert!(f.state.lock().unwrap().pongs > 0)
}
#[test]
fn cdp_dom_helpers_use_the_isolated_world_and_eval_uses_the_main_world() {
    let f = Fixture::setup(false);
    f.state.lock().unwrap().value = obj!("value"=>true);
    for (op, args) in [
        ("find", &["--selector", "#hit"][..]),
        ("click", &["--selector", "#hit"]),
        ("fill", &["--selector", "#hit", "--value", "abc"]),
        ("text", &["--selector", "#hit"]),
        ("text", &[]),
        ("eval", &["--expression", "window.pageValue"]),
    ] {
        assert_eq!(field(&f.run(op, args), "ok"), &true.into());
        let calls = f.page_calls();
        let call = calls.last().unwrap();
        if op == "eval" {
            assert!(call.get("contextId").is_none());
        } else {
            assert_eq!(field(call, "objectId"), &"verified-global".into(), "{op}");
        }
    }
}

#[test]
fn cdp_navigation_invalidates_the_verified_helper_target() {
    let f = Fixture::setup(false);
    f.state.lock().unwrap().change = Change::Navigate;
    fail(
        &f.run("click", &["--selector", "#button"]),
        "protocol-error",
    );
    assert_eq!(f.count("Page.createIsolatedWorld"), 1);
    assert_eq!(f.count("Runtime.callFunctionOn"), 1);
}
#[test]
fn cdp_tabs() {
    let f = Fixture::setup(false);
    assert_eq!(
        field(&f.run("tabs", &[]), "result"),
        &Json::Array(vec![
            obj!("id"=>"page-1","title"=>TITLE,"url"=>"about:blank")
        ])
    )
}
#[test]
fn lock_between_batch_operations() {
    let f = Fixture::setup(false);
    f.state.lock().unwrap().change = Change::Lock;
    partial(
        &f.batch(r#"[{"op":"text"},{"op":"eval","expression":"1"}]"#),
        "locked",
        1,
    );
    assert_eq!(f.page_calls().len(), 1)
}
#[test]
fn reject_cross_port_websocket_url() {
    let mut f = Fixture::new();
    f.browser(false, true, true, true);
    let foreign = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    f.state.lock().unwrap().advertise = Some(foreign.local_addr().unwrap().port());
    fail(&f.run("tabs", &[]), "unsafe-endpoint");
    assert!(f.state.lock().unwrap().calls.is_empty())
}
#[test]
fn invalid_batch_operation_stops_before_next_command() {
    let f = Fixture::setup(false);
    partial(
        &f.batch(r#"[{"op":"text"},{"op":"fill","value":"missing selector"},{"op":"text"}]"#),
        "invalid-arguments",
        1,
    );
    assert_eq!(f.page_calls().len(), 1)
}
#[test]
fn ambiguous_tab_title() {
    let f = Fixture::setup(false);
    f.state.lock().unwrap().targets.push(page("page-2", TITLE));
    fail(&f.run("eval", &["--expression", "1"]), "ambiguous");
    assert_eq!(f.count("Runtime.evaluate"), 0)
}
#[test]
fn unique_title_cannot_select_a_background_page() {
    let f = Fixture::setup(false);
    {
        let mut s = f.state.lock().unwrap();
        s.active = false;
        s.targets.push(page("page-2", "Other window"))
    }
    let reply = f.run("click", &["--selector", "button"]);
    fail(&reply, "unverified-target");
    assert_eq!(string(&reply, "reason"), "page-not-focused");
    assert!(f.page_calls().is_empty())
}
#[test]
fn page_from_another_compositor_window_is_refused() {
    let f = Fixture::setup(false);
    f.state.lock().unwrap().focused = 12;
    let reply = f.run("eval", &["--expression", "1"]);
    fail(&reply, "unverified-target");
    assert_eq!(string(&reply, "reason"), "compositor-not-focused");
    assert!(string(&reply, "next").contains("focus-window!"));
    assert!(f.state.lock().unwrap().calls.is_empty())
}
#[test]
fn batch_refuses_same_title_tab_switch() {
    let f = Fixture::setup(false);
    f.state.lock().unwrap().change = Change::Duplicate;
    partial(
        &f.batch(r#"[{"op":"text"},{"op":"click","selector":"button"}]"#),
        "ambiguous",
        1,
    );
    assert_eq!(f.page_calls().len(), 1)
}
#[test]
fn batch_does_not_retarget_if_original_tab_disappears() {
    let f = Fixture::setup(false);
    f.state.lock().unwrap().change = Change::Replace;
    partial(
        &f.batch(r#"[{"op":"text"},{"op":"tabs"}]"#),
        "target-changed",
        1,
    );
    assert_eq!(f.page_calls().len(), 1)
}
#[test]
fn lock_during_target_verification_refuses_mutation() {
    let f = Fixture::setup(false);
    f.state.lock().unwrap().verify_lock = true;
    partial(&f.batch(r#"[{"op":"eval","expression":"1"}]"#), "locked", 0);
    assert!(f.page_calls().is_empty())
}
#[test]
fn marionette_unicode_and_session_cleanup() {
    let f = Fixture::setup(true);
    for n in 1..=2 {
        assert_eq!(
            field(&f.run("eval", &["--expression", "'☕'"]), "result"),
            &text().into()
        );
        until(|| f.state.lock().unwrap().disconnects == n)
    }
    assert_eq!(f.count("NewSession"), 2);
    assert_eq!(f.page_calls().len(), 2)
}
#[test]
fn cdp_find_requests_page_zoom_before_bounds() {
    let f = Fixture::setup(false);
    let value = json::parse(
        br#"{"bounds":{"x":143.75,"y":233.75,"width":75,"height":43.75,"space":"window"}}"#,
    )
    .unwrap();
    f.state.lock().unwrap().value = obj!("value"=>value.clone());
    assert_eq!(
        field(&f.run("find", &["--selector", "#hit"]), "result"),
        &value
    );
    assert_eq!(f.count("Page.getLayoutMetrics"), 1);
    assert!(string(&f.page_calls()[0], "functionDeclaration").contains("const zoom = 1.25;"))
}
#[test]
fn marionette_find_refuses_uncalibrated_viewport() {
    let f = Fixture::setup(true);
    f.state.lock().unwrap().value = obj!("error"=>"viewport-unavailable");
    fail(
        &f.run("find", &["--selector", "#hit"]),
        "viewport-unavailable",
    );
    assert_eq!(f.count("GetWindowRect"), 1);
    let calls = f.page_calls();
    let script = string(&calls[0], "script");
    assert!(script.contains("1162") && script.contains("730"))
}
#[test]
fn foreign_listener_rejected() {
    let mut f = Fixture::new();
    f.browser(false, false, true, false);
    fail(&f.run("text", &[]), "unowned-endpoint");
    assert!(f.state.lock().unwrap().calls.is_empty())
}
#[test]
fn profile_file_without_opt_in() {
    let mut f = Fixture::new();
    f.browser(false, true, false, false);
    let reply = f.run("text", &[]);
    fail(&reply, "debug-unavailable");
    assert_eq!(string(&reply, "reason"), "no-debug-endpoint");
    assert_eq!(string(&reply, "next"), "mindectl surfaces 7");
    assert!(f.state.lock().unwrap().calls.is_empty())
}
#[test]
fn password_manager_denied_before_attach() {
    let f = Fixture::setup(false);
    for app in [
        "com.bitwarden.desktop",
        "org.keepassxc.KeePassXC",
        "1-Password",
        "one.password",
        "lastpass",
        "Proton.Pass",
        "ENPASS",
        "dashlane",
        "nordpass",
        "Password Safe",
        "seahorse",
        "kwallet",
    ] {
        f.state.lock().unwrap().app = app.into();
        fail(&f.run("text", &[]), "denied-app")
    }
    assert!(f.state.lock().unwrap().calls.is_empty())
}
#[test]
fn lock_and_unknown_window() {
    let f = Fixture::setup(false);
    f.state.lock().unwrap().locked = true;
    fail(&f.run("tabs", &[]), "locked");
    {
        let mut s = f.state.lock().unwrap();
        s.locked = false;
        s.pid = 0
    }
    fail(&f.run("tabs", &[]), "unknown-window");
    assert!(f.state.lock().unwrap().calls.is_empty())
}

fn until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out");
        thread::sleep(Duration::from_millis(2))
    }
}
fn names(rows: &Json) -> Vec<&str> {
    rows.array()
        .unwrap()
        .iter()
        .map(|r| string(r, "name"))
        .collect()
}
#[test]
fn surface_window_arguments_and_enumeration() {
    let f = Fixture::setup(false);
    for args in [&["7"][..], &["7", "--json"], &["--window", "7"]] {
        let r = f.invoke("surfaces", args, false, "");
        assert_eq!(
            names(field(&r, "result")),
            ["native", "cdp", "a11y", "visual"]
        )
    }
    for args in [&[][..], &["--json"]] {
        let r = f.invoke("surfaces", args, false, "");
        let windows = field(&r, "result").array().unwrap();
        assert_eq!(windows.len(), 2);
        for (w, id) in windows.iter().zip([7usize, 12]) {
            assert_eq!(field(w, "window"), &id.into());
            let cmd = field(&field(w, "surfaces").array().unwrap()[1], "command")
                .array()
                .unwrap();
            assert_eq!(cmd[3], id.to_string().into())
        }
    }
    f.state.lock().unwrap().windows.clear();
    assert_eq!(
        field(&f.invoke("surfaces", &[], false, ""), "result"),
        &Json::Array(vec![])
    );
    f.state.lock().unwrap().locked = true;
    fail(&f.invoke("surfaces", &[], false, ""), "locked")
}
#[test]
fn reject_duplicate_target_options() {
    let f = Fixture::new();
    for option in ["--window=12", "--ipc-socket=/another.sock", "12"] {
        let (n, out) = f.raw("tabs", &[option], true, "");
        assert_eq!(n, 2);
        assert!(String::from_utf8(out.stderr).unwrap().contains("only once"))
    }
    assert!(f.state.lock().unwrap().ipc.is_empty())
}
#[test]
fn browser_cli_accepts_json_and_positional_eval() {
    let f = Fixture::setup(false);
    assert_eq!(field(&f.run("text", &["--json"]), "result"), &text().into());
    assert_eq!(
        field(&f.run("status", &["--json"]), "result")
            .field("ready")
            .unwrap(),
        &true.into()
    );
    assert_eq!(
        field(&f.run("eval", &["--expression", "1+1", "--json"]), "result"),
        &text().into()
    );
    assert_eq!(field(&f.run("eval", &["1+1"]), "result"), &text().into());
    assert_eq!(
        field(&f.run("eval", &["1+1", "--json"]), "result"),
        &text().into()
    );
    let (n, out) = f.raw("eval", &["1+1", "--expression", "2+2"], true, "");
    assert_eq!(n, 2);
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("eval expression only once")
    );
    let (n, _) = f.raw("eval", &["1+1", "2+2"], true, "");
    assert_eq!(n, 2);
}
#[test]
fn browser_distinguishes_literal_operands_and_option_values_from_switches() {
    let f = Fixture::setup(false);
    f.state.lock().unwrap().value = obj!("value"=>true);
    for flag in ["-h", "--help", "--json", "--"] {
        for args in [["--", flag], ["--expression", flag]] {
            let result = f.run("eval", &args);
            assert_eq!(field(&result, "ok"), &true.into(), "{result:?}");
            let calls = f.page_calls();
            assert_eq!(field(calls.last().unwrap(), "expression"), &flag.into());
        }
        let result = f.run("fill", &["--selector=input", "--value", flag]);
        assert_eq!(field(&result, "ok"), &true.into(), "{result:?}");
        assert!(f.page_calls().last().unwrap().compact().contains(flag));
    }
    for flag in ["--json=1", "--all=true"] {
        let (code, out) = f.raw("text", &[flag], true, "");
        assert_eq!(code, 2);
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("takes no value"));
    }
}

#[test]
fn surfaces_rejects_page_options_with_or_without_window() {
    let f = Fixture::new();
    for target in [true, false] {
        for option in ["--selector", "--expression", "--value", "--file"] {
            let (n, out) = f.raw("surfaces", &[option, "unused"], target, "");
            assert_eq!(n, 2);
            assert!(
                String::from_utf8(out.stderr)
                    .unwrap()
                    .contains("do not apply to surfaces")
            )
        }
    }
    assert!(f.state.lock().unwrap().ipc.is_empty())
}
#[test]
fn cdp_upload_sets_file_input_files_and_validates_path() {
    let f = Fixture::setup(false);
    let sample = f.temp.0.join("resume.txt");
    fs::write(&sample, "synthetic cv").unwrap();
    let reply = f.run(
        "upload",
        &["--selector", "#cv-file", "--file", sample.to_str().unwrap()],
    );
    assert_eq!(field(&reply, "result"), &Json::Bool(true));
    assert_eq!(f.count("DOM.setFileInputFiles"), 1);
    let (_, params) = f
        .state
        .lock()
        .unwrap()
        .calls
        .iter()
        .find(|(m, _)| m == "DOM.setFileInputFiles")
        .cloned()
        .unwrap();
    assert_eq!(string(&params, "objectId"), "file-input-1");
    assert_eq!(
        field(&params, "files"),
        &Json::Array(vec![
            fs::canonicalize(&sample)
                .unwrap()
                .to_string_lossy()
                .into_owned()
                .into()
        ])
    );

    let missing = f.temp.0.join("missing.txt");
    fail(
        &f.run(
            "upload",
            &[
                "--selector",
                "#cv-file",
                "--file",
                missing.to_str().unwrap(),
            ],
        ),
        "invalid-path",
    );
    assert_eq!(f.count("DOM.setFileInputFiles"), 1);
}
#[test]
fn click_script_hints_upload_and_fill_supports_select() {
    let f = Fixture::setup(false);
    f.state.lock().unwrap().value = obj!(
        "error"=>"unsupported-action",
        "message"=>"Use mindectl browser upload --selector ... --file PATH for file inputs"
    );
    let reply = f.run("click", &["--selector", "#cv-file"]);
    fail(&reply, "unsupported-action");
    assert!(string(&reply, "message").contains("upload"));
    let click_call = f.page_calls().pop().unwrap();
    assert!(string(&click_call, "functionDeclaration").contains("type === \"file\""));

    f.state.lock().unwrap().value = obj!("value"=>true);
    let reply = f.run(
        "fill",
        &["--selector", "#role", "--value", "Systems Engineer"],
    );
    assert_eq!(field(&reply, "result"), &Json::Bool(true));
    let fill_call = f.page_calls().pop().unwrap();
    assert!(string(&fill_call, "functionDeclaration").contains("HTMLSelectElement"));
}
#[test]
fn find_all_supports_cdp_gecko_and_batch_while_rejecting_non_find_ops() {
    let payload = json::parse(
        br#"{"matches":[{"tag":"input","id":"email","name":"email","type":"email","role":null,"label":"Work email","disabled":false,"bounds":{"x":10,"y":20,"width":200,"height":30,"space":"window"}},{"tag":"button","id":"next","name":null,"type":"submit","role":null,"label":"Continue","disabled":false,"bounds":null}],"total":2,"truncated":false}"#,
    )
    .unwrap();
    for gecko in [false, true] {
        let f = Fixture::setup(gecko);
        f.state.lock().unwrap().value = obj!("value"=>payload.clone());
        let reply = f.run("find", &["--selector", "input,button", "--all"]);
        assert_eq!(field(&reply, "result"), &payload);
        assert_eq!(
            f.count(if gecko {
                "GetWindowRect"
            } else {
                "Page.getLayoutMetrics"
            }),
            1
        );
        let call = f.page_calls().pop().unwrap();
        let script = string(
            &call,
            if gecko {
                "script"
            } else {
                "functionDeclaration"
            },
        );
        assert!(script.contains("const limit = 50;"));
        assert!(script.contains("truncated: total > limit"));
        assert!(!script.contains("matches.length !== 1"));
        assert!(!script.contains(".value"));
        assert!(script.contains("input,textarea,select,[contenteditable]"));

        let batch = f.batch(r#"[{"op":"find","selector":"input","all":true}]"#);
        assert_eq!(
            field(&batch, "results"),
            &Json::Array(vec![payload.clone()])
        );
    }

    let f = Fixture::setup(false);
    f.state.lock().unwrap().value = obj!("value"=>obj!("bounds"=>Json::Null));
    let single = f.batch(r##"[{"op":"find","selector":"#only","all":false}]"##);
    assert_eq!(
        field(&single, "results"),
        &Json::Array(vec![obj!("bounds"=>Json::Null)])
    );
    let call = f.page_calls().pop().unwrap();
    assert!(string(&call, "functionDeclaration").contains("matches.length !== 1"));

    f.state.lock().unwrap().value = obj!("error"=>"ambiguous");
    let ambiguous = f.run("find", &["--selector", "input"]);
    fail(&ambiguous, "ambiguous");
    assert!(string(&ambiguous, "message").contains("--all"));

    partial(
        &f.batch(r#"[{"op":"find","selector":"input","all":"yes"}]"#),
        "invalid-arguments",
        0,
    );
    partial(
        &f.batch(r#"[{"op":"click","selector":"button","all":false}]"#),
        "invalid-arguments",
        0,
    );
    for op in ["click", "fill", "upload", "text", "eval", "tabs", "batch"] {
        let (n, out) = f.raw(op, &["--all"], true, "");
        assert_eq!(n, 2, "expected usage failure for {op} --all");
        assert!(
            String::from_utf8(out.stderr)
                .unwrap()
                .contains("--all applies only to find")
        );
    }
    let (n, out) = f.raw("surfaces", &["--all"], false, "");
    assert_eq!(n, 2);
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("do not apply to surfaces")
    );
}
#[test]
fn ordered_surfaces_with_commands() {
    let f = Fixture::setup(false);
    let reply = f.run("surfaces", &[]);
    let result = field(&reply, "result");
    assert_eq!(names(result), ["native", "cdp", "a11y", "visual"]);
    let rows = result.array().unwrap();
    assert_eq!(field(&rows[1], "ready"), &true.into());
    for row in rows {
        assert_eq!(
            row.get("reason").is_some(),
            field(row, "ready") == &Json::Bool(false)
        );
        let Json::Object(fields) = row else {
            panic!("expected surface object")
        };
        assert_eq!(
            fields
                .iter()
                .filter(|(_, v)| matches!(v, Json::Array(_)))
                .count(),
            1
        );
        let cmd = field(row, "command").array().unwrap();
        assert!(cmd.iter().all(|v| v.string().is_ok()));
        assert!(cmd.contains(&f.ipc.display().to_string().into()))
    }
    let visual = field(&rows[3], "command").array().unwrap();
    assert_eq!(visual[visual.len() - 4], "screenshot".into());
    let tip = string(&rows[3], "tip");
    assert!(tip.contains("send-input!") && tip.contains("(grid . #t)"));
}

#[test]
fn surfaces_recommend_the_first_ready_helper_and_preserve_capture_target() {
    for (gecko, protocol) in [(false, "cdp"), (true, "marionette")] {
        for available in [true, false] {
            let mut f = Fixture::new();
            f.browser(gecko, true, available, false);
            if !available {
                let socket = f.temp.0.join("minde-ipc.sock");
                std::os::unix::fs::symlink(&f.ipc, &socket).unwrap();
                f.ipc = socket;
            }
            let probe = f.run("status", &[]);
            let reply = f.run("surfaces", &[]);
            let result = field(&reply, "result");
            assert_eq!(names(result), ["native", protocol, "a11y", "visual"]);
            let rows = result.array().unwrap();
            let best = if available { 1 } else { 3 };
            for (i, row) in rows.iter().enumerate() {
                if i == best {
                    assert_eq!(field(row, "ready"), &true.into());
                    assert_eq!(field(row, "recommended"), &true.into());
                } else {
                    assert_eq!(row.get("recommended"), None);
                }
            }
            assert_eq!(field(&rows[1], "ready"), &available.into());
            assert_eq!(rows[1].get("reason"), field(&probe, "result").get("reason"));
            if !available {
                assert!(!string(&rows[1], "reason").is_empty());
            }
            assert_eq!(field(&rows[2], "ready"), &false.into());
            assert_eq!(string(&rows[2], "reason"), "no-a11y-tree");
            let native = field(&rows[0], "command").array().unwrap();
            let visual = field(&rows[3], "command").array().unwrap();
            let (prefix, call) = visual.split_at(visual.len() - 5);
            assert_eq!(prefix, &native[..native.len() - 3]);
            if available {
                assert_eq!(prefix.last(), Some(&f.ipc.display().to_string().into()));
            } else {
                assert_eq!(
                    prefix[1],
                    format!("XDG_RUNTIME_DIR={}", f.temp.0.display()).into()
                );
            }
            assert_eq!(
                call,
                [
                    "call",
                    "screenshot",
                    "((window . 7) (focus . #t) (grid . 100))",
                    "--wait",
                    "--json"
                ]
                .map(Json::from)
            );
        }
    }
}

#[test]
fn control_frames_do_not_consume_message_budget() {
    let msg = br#"["123456"]"#;
    let mut wire = vec![];
    frame(&mut wire, 1, &msg[..msg.len() - 1], false);
    frame(&mut wire, 9, b"ping", true);
    frame(&mut wire, 10, b"pong", true);
    frame(&mut wire, 0, &msg[msg.len() - 1..], true);
    let mut sent = vec![];
    assert_eq!(
        ws::receive(&mut wire.as_slice(), &mut sent, msg.len()).unwrap(),
        Json::Array(vec!["123456".into()])
    );
    assert_eq!(masked(&mut sent.as_slice()), Some((10, b"ping".to_vec())))
}
#[test]
fn reject_noncanonical_extended_lengths() {
    for (marker, n) in [(126, 125u64), (127, 65535), (127, 1 << 63)] {
        let mut b = vec![129, marker];
        if marker == 126 {
            b.extend((n as u16).to_be_bytes())
        } else {
            b.extend(n.to_be_bytes())
        }
        assert_eq!(
            ws::receive(&mut b.as_slice(), &mut vec![], 1024)
                .unwrap_err()
                .code,
            "invalid-frame"
        )
    }
}
#[test]
fn discard_buffered_and_multichunk_frames_through_their_delimiter() {
    for n in [1000, 70000] {
        let mut payload = vec![b'a'; n];
        payload.extend(vec![b'b'; 1000]);
        let mut b = b"{}\0".to_vec();
        b.extend(&payload);
        b.extend(b"\0[]\0");
        let mut r = BufReader::with_capacity(4096, b.as_slice());
        assert!(matches!(frames::read(&mut r,2).unwrap(),frames::Frame::Message(v) if v==obj!()));
        let frames::Frame::Oversized { head, tail } = frames::read(&mut r, 2).unwrap() else {
            panic!()
        };
        assert_eq!(head, &payload[..512]);
        assert_eq!(tail, &payload[payload.len() - 512..]);
        assert!(matches!(
            frames::read(&mut r, 2).unwrap(),
            frames::Frame::Message(Json::Array(_))
        ))
    }
}
#[test]
fn oversized_chromium_reply_fails_only_its_call() {
    let (commands, writer) = pipe();
    let (reader, mut responses) = pipe();
    broker::nonblocking(&writer).unwrap();
    let replies = broker::Replies::default();
    thread::scope(|scope| {
        let drain = scope.spawn(|| replies.drain(reader, 1024, &writer));
        let peer = scope.spawn(move || {
            let mut r = BufReader::new(commands);
            let mut req = vec![];
            r.read_until(0, &mut req).unwrap();
            let nested = format!("{}0{}", "[".repeat(300), "]".repeat(300));
            write!(responses, "{{\"id\":1,\"result\":{nested}}}\0").unwrap();
            req.clear();
            r.read_until(0, &mut req).unwrap();
            let large = "x".repeat(70000);
            write!(responses, "{{\"result\":{{\"value\":\"{large}\"}},\"id\":2}}\0").unwrap();
            req.clear();
            r.read_until(0, &mut req).unwrap();
            write!(responses, "{{\"method\":\"Log.entryAdded\",\"params\":{{\"id\":2,\"text\":\"{large}\"}}}}\0{{\"result\":\"{large}\",\"id\":1}}\0{{\"id\":3,\"result\":\"ok\"}}\0").unwrap()
        });
        let exchange = || {
            replies
                .exchange(
                    &writer,
                    &obj!("id"=>7usize,"method"=>"Runtime.evaluate"),
                    Instant::now() + Duration::from_secs(3),
                )
                .unwrap()
        };
        assert_eq!(
            exchange(),
            obj!("id"=>7usize,"error"=>obj!("message"=>"Invalid CDP JSON frame"))
        );
        assert_eq!(
            exchange(),
            obj!("id"=>7usize,"error"=>obj!("message"=>"CDP pipe message too large"))
        );
        assert_eq!(exchange(), obj!("id"=>7usize,"result"=>"ok"));
        peer.join().unwrap();
        drain.join().unwrap()
    })
}
fn pipe() -> (File, File) {
    let mut fds = [-1; 2];
    unsafe {
        assert_eq!(libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC), 0);
        (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1]))
    }
}
#[test]
fn late_attach_is_detached_after_timeout() {
    let (commands, writer) = pipe();
    let (reader, mut responses) = pipe();
    let replies = broker::Replies::default();
    thread::scope(|scope| {
        scope.spawn(|| replies.drain(reader, 1024, &writer));
        let attach = obj!("id"=>7usize,"method"=>"Target.attachToTarget");
        assert!(
            replies
                .exchange(&writer, &attach, Instant::now() + Duration::from_millis(40))
                .is_err()
        );
        responses
            .write_all(b"{\"id\":1,\"result\":{\"sessionId\":\"late\"}}\0")
            .unwrap();
        drop(responses);
        let mut commands = BufReader::new(commands);
        let mut bytes = vec![];
        commands.read_until(0, &mut bytes).unwrap();
        bytes.clear();
        commands.read_until(0, &mut bytes).unwrap();
        bytes.pop();
        assert_eq!(
            json::parse(&bytes).unwrap(),
            obj!("id"=>0usize,"method"=>"Target.detachFromTarget","params"=>obj!("sessionId"=>"late"))
        );
    });
}

#[test]
fn stalled_pipe_write_respects_deadline_and_poisoned_frame() {
    let (_r, w) = pipe();
    broker::nonblocking(&w).unwrap();
    let replies = broker::Replies::default();
    let req = obj!("id"=>4usize,"method"=>"Runtime.evaluate","params"=>obj!("expression"=>"x".repeat(1024*1024)));
    let start = Instant::now();
    assert!(
        replies
            .exchange(&w, &req, start + Duration::from_millis(150))
            .unwrap_err()
            .message
            .contains("write timed out")
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(
        replies
            .exchange(&w, &req, Instant::now() + Duration::from_secs(1))
            .unwrap_err()
            .message
            .contains("pipe is unusable")
    )
}
#[test]
fn reply_uses_deadline_left_after_write() {
    let (mut r, w) = pipe();
    broker::nonblocking(&w).unwrap();
    let replies = broker::Replies::default();
    let request = obj!("id"=>1usize,"method"=>"Target.getTargets","params"=>"x".repeat(262144));
    let start = Instant::now();
    let worker = thread::spawn(move || {
        thread::sleep(Duration::from_millis(220));
        let mut buf = [0; 65536];
        loop {
            let n = r.read(&mut buf).unwrap();
            if n == 0 || buf[..n].contains(&0) {
                break;
            }
        }
    });
    let error = replies
        .exchange(&w, &request, start + Duration::from_millis(400))
        .unwrap_err();
    assert_eq!(error.message, "CDP pipe timed out");
    assert!(start.elapsed() < Duration::from_millis(580));
    drop(w);
    worker.join().unwrap()
}
#[test]
fn failed_detach_stays_tracked_and_cleanup_attempts_every_session() {
    let (relay, mut conn) = UnixStream::pair().unwrap();
    let mut cleanup = vec![];
    for n in 1..=5 {
        let req = if n <= 3 {
            obj!("id"=>n as usize,"method"=>"Target.attachToTarget")
        } else {
            obj!("id"=>n as usize,"method"=>"Target.detachFromTarget","params"=>obj!("sessionId"=>if n==4{"1"}else{"3"}))
        };
        write!(conn, "{}\0", req.compact()).unwrap()
    }
    conn.shutdown(Shutdown::Write).unwrap();
    let result = broker::relay(relay, |req, end| {
        let id = field(req, "id").clone();
        let result = if string(req, "method") == "Target.attachToTarget" {
            obj!("sessionId"=>id.compact())
        } else if id == 4usize.into() {
            return Ok(obj!("id"=>id,"error"=>obj!("message"=>"detach failed")));
        } else {
            if id == 0usize.into() {
                assert!(end > Instant::now());
                cleanup.push(string(field(req, "params"), "sessionId").to_owned());
                if cleanup.len() == 1 {
                    return Err(json::parse(b"!").unwrap_err());
                }
            }
            obj!()
        };
        Ok(obj!("id"=>id,"result"=>result))
    });
    assert!(result.is_err());
    cleanup.sort();
    assert_eq!(cleanup, ["1", "2"])
}

// Exercise the real broker in a subprocess with an isolated PATH and runtime.
fn fake_chromium(dir: &Path) {
    let sh = Command::new("sh")
        .args(["-c", "command -v bash"])
        .output()
        .unwrap();
    let bash = std::str::from_utf8(&sh.stdout).unwrap().trim();
    let path = dir.join("chromium");
    let script = r#"
[[ -z ${MINDE_ENTRYPOINT+x} && "$1" == --remote-debugging-pipe ]] || exit 9
while IFS= read -r -d '' req <&3; do
  [[ "$req" =~ \"id\":([0-9]+) ]] || exit 10
  printf '{"id":%s,"result":{"targetInfos":[{"targetId":"probe","type":"page","title":"Pipe","url":"about:blank"}]}}\0' "${BASH_REMATCH[1]}" >&4
done
"#;
    fs::write(&path, format!("#!{bash}\n{script}")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap()
}
fn fixture_process(mode: &str, dir: &Path) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    let path = std::env::join_paths(
        std::iter::once(dir.to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    cmd.args(["--exact", "broker_fixture_process", "--nocapture"])
        .env("MINDE_ENTRYPOINT", "minde-browser")
        .env("MINDE_TEST_BROWSER_MODE", mode)
        .env("XDG_RUNTIME_DIR", dir)
        .env("PATH", path);
    cmd
}
#[test]
fn broker_fixture_process() {
    let Ok(mode) = std::env::var("MINDE_TEST_BROWSER_MODE") else {
        return;
    };
    let root = paths::runtime_dir();
    if mode == "client" {
        let mut out = output::Output::captured();
        let args = [
            "tabs".into(),
            "--window".into(),
            "7".into(),
            "--ipc-socket".into(),
            root.join("control.sock").into_os_string(),
        ];
        assert_eq!(
            browser::run_standalone(&args, &mut out),
            0,
            "{:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert_eq!(
            field(&json::parse(&out.stdout).unwrap(), "result"),
            &Json::Array(vec![
                obj!("id"=>"probe","title"=>"Pipe","url"=>"about:blank")
            ])
        );
        return;
    }
    let args = [
        "broker".into(),
        "--chromium".into(),
        "--user-data-dir".into(),
        root.join("browser-profile").into_os_string(),
        "--".into(),
        "--headless".into(),
    ];
    let fds = || fs::read_dir("/proc/self/fd").unwrap().count();
    let before = fds();
    let mut out = output::Output::captured();
    let args = if mode == "broker" {
        vec![
            args[0].clone(),
            args[1].clone(),
            args[4].clone(),
            args[5].clone(),
        ]
    } else {
        args.to_vec()
    };
    let n = browser::run_mindectl_browser(&args, &mut out);
    if mode == "setup-failure" {
        assert_eq!(n, 1);
        assert_eq!(fds(), before);
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        )
    } else {
        let signal: i32 = std::env::var("MINDE_TEST_SIGNAL").unwrap().parse().unwrap();
        assert_eq!(n, 128 + signal, "{}", String::from_utf8_lossy(&out.stdout))
    }
}
#[test]
fn pipe_broker() {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let f = Fixture::new();
        fake_chromium(&f.temp.0);
        let mut broker = broker::Chromium(
            fixture_process("broker", &f.temp.0)
                .env("MINDE_TEST_SIGNAL", signal.to_string())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let dir = f.temp.0.join("minde");
        let mut path = None;
        until(|| {
            path = fs::read_dir(&dir).ok().and_then(|mut iter| {
                iter.find_map(|f| {
                    let p = f.ok()?.path();
                    (p.extension() == Some(OsStr::new("sock"))).then_some(p)
                })
            });
            path.is_some()
        });
        let path = path.unwrap();
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o077, 0);
        let pid = path
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix("chromium-")
            .unwrap()
            .parse()
            .unwrap();
        f.state.lock().unwrap().pid = pid;
        let result = fixture_process("client", &f.temp.0).output().unwrap();
        assert!(
            result.status.success(),
            "{} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        unsafe { libc::kill(broker.0.id() as i32, signal) };
        until(|| broker.0.try_wait().unwrap().is_some());
        assert!(broker.0.wait().unwrap().success());
        assert!(!path.exists());
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        assert!(fs::read_dir(&dir).unwrap().next().is_none());
    }
}
#[test]
fn setup_failure_terminates_child_and_closes_parent_fds() {
    let temp = Temp::new();
    let path = temp.0.join("a".repeat(105));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    fake_chromium(&path);
    let r = fixture_process("setup-failure", &path).output().unwrap();
    assert!(
        r.status.success(),
        "{} {}",
        String::from_utf8_lossy(&r.stdout),
        String::from_utf8_lossy(&r.stderr)
    )
}
#[test]
fn child_ignoring_sigterm_is_killed_and_reaped() {
    let mut child = Command::new("sh")
        .args(["-c", "trap '' TERM; echo ready; read -r line"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "ready\n");
    let pid = child.id();
    let start = Instant::now();
    drop(broker::Chromium(child));
    assert!(start.elapsed() < Duration::from_millis(1500));
    assert_eq!(
        unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) },
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    )
}

#[test]
fn json_and_handshake_reference_vectors() {
    assert_eq!(
        ws::accept("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
    let j = json::parse(
        br#"{"s":"\ud83d\ude03","n":-12.50e+100,"a":[true,null,false],"s":"\ud83d\ude80"}"#,
    )
    .unwrap();
    assert_eq!(string(&j, "s"), "🚀");
    assert_eq!(json::parse(j.compact().as_bytes()).unwrap(), j);
    for bad in [
        b"01".as_slice(),
        b".5",
        b"-",
        b"0.",
        b"1e",
        b"NaN",
        b"Infinity",
        b"[0,]",
        b"true false",
        b"\"\xff\"",
    ] {
        assert!(json::parse(bad).is_err(), "{bad:?}")
    }
}
#[test]
fn port_file_safety() {
    let f = Fixture::setup(false);
    let path = f.temp.0.join("profile/DevToolsActivePort");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
    fail(&f.run("tabs", &[]), "unsafe-endpoint");
    let other = path.with_extension("old");
    fs::rename(&path, &other).unwrap();
    std::os::unix::fs::symlink(other, &path).unwrap();
    fail(&f.run("tabs", &[]), "debug-unavailable");
    assert!(f.state.lock().unwrap().calls.is_empty())
}
#[test]
fn screenshot_and_interpolation() {
    for gecko in [false, true] {
        let f = Fixture::setup(gecko);
        assert_eq!(
            field(&f.run("screenshot", &[]), "result"),
            &obj!("format"=>"png","data"=>"mock-png")
        );
        f.state.lock().unwrap().value = obj!("value"=>true);
        let selector = "input[name='BODY']";
        let value = "SELECTOR \"VALUE\"\n";
        assert_eq!(
            field(
                &f.run("fill", &["--selector", selector, "--value", value]),
                "result"
            ),
            &true.into()
        );
        let calls = f.page_calls();
        let script = string(
            &calls[0],
            if gecko {
                "script"
            } else {
                "functionDeclaration"
            },
        );
        assert!(script.contains(&Json::from(selector).compact()));
        assert!(script.contains(&Json::from(value).compact()));
        assert!(script.contains("dispatchEvent(new Event(\"change\""))
    }
}

#[test]
fn status_probes_the_debugger_and_reports_unavailable_without_attaching() {
    let mut fixture = Fixture::new();
    fixture.browser(false, true, true, true);
    assert_eq!(
        field(&fixture.run("status", &[]), "result"),
        &obj!("protocol" => "cdp", "ready" => true)
    );
    assert_eq!(fixture.count("Target.getTargets"), 1);
    assert_eq!(fixture.count("Target.attachToTarget"), 0);
    let mut unavailable = Fixture::new();
    unavailable.browser(false, true, false, false);
    assert_eq!(
        field(&unavailable.run("status", &[]), "result"),
        &obj!(
            "protocol" => "cdp", "ready" => false, "reason" => "Window PID has no opted-in debugging endpoint"
        )
    );
}

#[test]
fn batch_file_encodings_and_number_serialization() {
    let body = r#"[{"op":"eval","expression":"☕"}]"#;
    let expected = json::parse(body.as_bytes()).unwrap();
    for little in [true, false] {
        let mut utf16 = vec![];
        let mut utf32 = vec![];
        for c in body.encode_utf16() {
            utf16.extend(if little {
                c.to_le_bytes()
            } else {
                c.to_be_bytes()
            });
        }
        for c in body.chars().map(u32::from) {
            utf32.extend(if little {
                c.to_le_bytes()
            } else {
                c.to_be_bytes()
            });
        }
        assert_eq!(json::parse_batch(&utf16).unwrap(), expected);
        assert_eq!(json::parse_batch(&utf32).unwrap(), expected);
    }
    for tie in ["-1893526997252538.2", "15289616641890.812"] {
        assert_eq!(json::parse(tie.as_bytes()).unwrap().output(), tie);
    }
    let encoded = json::parse(b"[-0,-0.0,1.20000,1e1,1e-9,1e20,99999999999999999999999]")
        .unwrap()
        .output();
    assert_eq!(
        encoded,
        "[0, -0.0, 1.2, 10.0, 1e-09, 1e+20, 99999999999999999999999]"
    );
}

#[test]
fn advertised_listener_requires_loopback_and_same_pid_after_connect() {
    let wildcard = TcpListener::bind(("0.0.0.0", 0)).unwrap();
    let port = wildcard.local_addr().unwrap().port();
    assert_eq!(
        browser::procfs::listener_host(std::process::id(), port)
            .unwrap_err()
            .code,
        "unsafe-endpoint"
    );
    let fixture = Fixture::setup(false);
    let pid = fixture.state.lock().unwrap().pid;
    // A connection to a replacement listener is closed before the handshake.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let wrong = browser::procfs::Endpoint::Tcp {
        pid,
        addr: listener.local_addr().unwrap(),
        path: None,
        gecko: false,
    };
    assert_eq!(wrong.tcp().unwrap_err().code, "unowned-endpoint");
    let (mut conn, _) = listener.accept().unwrap();
    let mut bytes = vec![];
    conn.read_to_end(&mut bytes).unwrap();
    assert!(bytes.is_empty());
}

#[test]
fn unix_socket_alias_cannot_bypass_private_parent() {
    let f = Fixture::new();
    let shared = f.temp.0.join("shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
    let listener = UnixListener::bind(shared.join("other.sock")).unwrap();
    let alias = f.temp.0.join("alias.sock");
    std::os::unix::fs::symlink(shared.join("other.sock"), &alias).unwrap();
    let mut out = output::Output::captured();
    let status = browser::run_standalone(
        &[
            "surfaces".into(),
            "--ipc-socket".into(),
            alias.into_os_string(),
        ],
        &mut out,
    );
    assert_eq!(status, 3);
    fail(&json::parse(&out.stdout).unwrap(), "transport");
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn mindectl_entry_points_validate_targets_before_transport() {
    let mut out = output::Output::captured();
    assert_eq!(
        browser::run_mindectl_browser(&["--help".into()], &mut out),
        0
    );
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("window-relative visible bounds")
    );
    let mut out = output::Output::captured();
    assert_eq!(
        browser::run_mindectl_browser(&["tabs".into(), "7".into(), "--window=8".into()], &mut out),
        2
    );
    assert_eq!(out.stderr, b"mindectl: provide --window only once\n");
    let mut out = output::Output::captured();
    assert_eq!(
        browser::run_mindectl_surfaces(&["7".into(), "--window=8".into()], &mut out),
        2
    );
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("provide the window ID only once")
    );
}

#[test]
fn oversized_production_frame_leaves_the_next_message_readable() {
    let limit = 32 * 1024 * 1024;
    let mut data = br#"{"id":9,"result":""#.to_vec();
    data.resize(limit + 1, b'x');
    data.extend(b"\"}\0{\"id\":10}\0");
    let mut reader = BufReader::new(data.as_slice());
    let frames::Frame::Oversized { head, tail } = frames::read(&mut reader, limit).unwrap() else {
        panic!("expected a discarded frame")
    };
    assert!(frames::matches_reply(&head, &tail, 9));
    assert!(!frames::matches_reply(&head, &tail, 10));
    assert!(
        matches!(frames::read(&mut reader,limit).unwrap(),frames::Frame::Message(reply) if field(&reply,"id")==&10usize.into())
    );
}

#[test]
fn javascript_can_return_and_accept_unpaired_utf16_code_units() {
    let value = json::parse(r#"{"\ud800":["a\udc00","😃"]}"#.as_bytes()).unwrap();
    assert_eq!(value.compact(), r#"{"\ud800":["a\udc00","\ud83d\ude03"]}"#);
    for gecko in [false, true] {
        let f = Fixture::setup(gecko);
        f.state.lock().unwrap().value = value.clone();
        let reply = f.batch(r#"[{"op":"eval","expression":"'\ud800'"}]"#);
        assert_eq!(field(&reply, "results"), &Json::Array(vec![value.clone()]));
        let calls = f.page_calls();
        let source = field(&calls[0], if gecko { "script" } else { "expression" });
        assert!(source.compact().contains(r"'\ud800'"));
    }
}

#[test]
fn browser_help_precedes_the_window_and_respects_option_values_and_passthrough() {
    let page = include_str!("../src/mindectl_ipc/browser/help.txt");
    let surfaces = include_str!("../src/mindectl_ipc/browser/surfaces-help.txt");
    for flag in ["--help", "-h"] {
        for op in browser::OPS {
            let expected = if *op == "surfaces" { surfaces } else { page };
            for raw in [vec![*op, flag], vec![*op, "7", flag], vec!["7", *op, flag]] {
                let mut out = output::Output::captured();
                let args: Vec<OsString> = raw.iter().map(OsString::from).collect();
                assert_eq!(browser::run_mindectl_browser(&args, &mut out), 0, "{raw:?}");
                assert!(out.stderr.is_empty());
                assert_eq!(out.stdout, expected.as_bytes());
            }
        }
        let eval = ["eval".into(), "7".into(), "surfaces".into(), flag.into()];
        assert_eq!(browser::help(&eval), Some(page));
        let mut out = output::Output::captured();
        assert_eq!(browser::run_mindectl_surfaces(&[flag.into()], &mut out), 0);
        assert!(out.stderr.is_empty());
        assert_eq!(out.stdout, surfaces.as_bytes());
        assert!(surfaces.starts_with("usage: mindectl surfaces [WINDOW-ID]"));
        let mut out = output::Output::captured();
        assert_eq!(
            browser::run_mindectl_browser(&["broker".into(), flag.into()], &mut out),
            0
        );
        assert!(out.stdout.starts_with(b"usage: minde-browser broker "));
        let before_separator = [
            "broker".into(),
            "--chromium".into(),
            "about:blank".into(),
            flag.into(),
        ];
        assert!(browser::help(&before_separator).is_some());
        for raw in [
            &["eval", "7", "--", flag][..],
            &["fill", "7", "--value", flag],
            &["broker", "--chromium", "--", flag],
            &["broker", "--user-data-dir", flag],
        ] {
            let args: Vec<OsString> = raw.iter().map(OsString::from).collect();
            assert!(browser::help(&args).is_none(), "{raw:?}");
        }
    }
    for phrase in [
        "ready=false",
        "find --selector",
        "click --selector",
        "fill --selector CSS --value",
        "upload --selector CSS --file",
    ] {
        assert!(page.contains(phrase), "{page}");
    }
}
