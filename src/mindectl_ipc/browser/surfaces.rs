// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    Failure, Result,
    json::{Json, obj},
    ws,
};
use crate::{paths, transport};
use std::ffi::{CString, OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const UNKNOWN: &str =
    "cannot resolve window identity (unknown window, PID unavailable, or incompatible compositor)";
fn query(socket: &Path, expr: &str, invalid: &str) -> Result<String> {
    // Require a private supplied parent as well as a private resolved parent
    // if the socket is an alias for a different compositor instance.
    if !socket.parent().is_some_and(paths::is_private_directory) {
        return Err(Failure::transport(
            "runtime directory must be private and owned by the calling user",
        ));
    }
    let path = socket
        .canonicalize()
        .map_err(|e| Failure::transport(&Failure::at_path(e, socket).message))?;
    let raw =
        transport::exchange_bytes(&path, expr.as_bytes(), (transport::now_ms() + 2000).into())
            .map_err(|e| Failure::transport(e.message))?;
    let text = std::str::from_utf8(raw.trim_ascii()).map_err(|_| Failure::transport(invalid))?;
    if text == "(ok locked)" {
        return Err(Failure::new("locked", "session is locked"));
    }
    Ok(text.into())
}
const IDENTITY_ERROR: &str = "invalid window identity reply from compositor";
#[derive(PartialEq, Eq)]
pub struct Identity {
    pub pid: u32,
    pub title: String,
    pub app: String,
}
pub fn identity(socket: &Path, wid: &str, focus: bool) -> Result<Identity> {
    let mut value="(and title pid (list pid (map char->integer (string->list (car title))) (map char->integer (string->list (cdr title)))))".to_owned();
    if focus {
        value = format!("(if (eqv? (focused-window-id) {wid}) {value} 'unfocused)")
    }
    let expr = format!(
        "(if (wm-session-locked?) 'locked (let ((title (wm-window-title {wid})) (pid (wm-window-pid {wid}))) (and title pid {value})))"
    );
    let value = query(socket, &expr, IDENTITY_ERROR)?;
    if value == "(ok unfocused)" {
        return Err(Failure::new(
            "unverified-target",
            format!("The requested compositor window ({wid}) must have focus"),
        )
        .with_reason("compositor-not-focused")
        .with_next(format!(
            "mindectl call focus-window! '((window . {wid}))' --wait"
        )));
    }
    if value == "(ok #f)" || value.starts_with("(error ") {
        return Err(Failure::new("unknown-window", UNKNOWN));
    }
    let invalid = || Failure::transport(IDENTITY_ERROR);
    let fields = value
        .strip_prefix("(ok (")
        .and_then(|s| s.strip_suffix(")))"))
        .ok_or_else(invalid)?;
    let (pid, fields) = fields.split_once(" (").ok_or_else(invalid)?;
    if !digits(pid) {
        return Err(invalid());
    }
    let pid = pid.parse().map_err(|_| invalid())?;
    if pid == 0 {
        return Err(Failure::new("unknown-window", UNKNOWN));
    }
    let (title, app) = fields.split_once(") (").ok_or_else(invalid)?;
    let decode = |s: &str| -> Result<String> {
        s.split(' ')
            .filter(|s| !s.is_empty())
            .map(|n| {
                if !digits(n) {
                    return Err(invalid());
                }
                n.parse().ok().and_then(char::from_u32).ok_or_else(invalid)
            })
            .collect()
    };
    Ok(Identity {
        pid,
        title: decode(title)?,
        app: decode(app)?,
    })
}
fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}
pub fn windows(socket: &Path) -> Result<Vec<String>> {
    const INVALID: &str = "invalid window list reply from compositor";
    let reply = query(
        socket,
        "(if (wm-session-locked?) 'locked (map (lambda (window) (assq-ref window 'id)) (vector->list (assq-ref (desktop-snapshot) 'windows))))",
        INVALID,
    )?;
    let list = reply
        .strip_prefix("(ok (")
        .and_then(|s| s.strip_suffix("))"))
        .ok_or_else(|| Failure::transport(INVALID))?;
    if list.is_empty() {
        return Ok(vec![]);
    }
    list.split(' ')
        .map(|id| {
            if !digits(id) {
                return Err(Failure::transport(INVALID));
            }
            let id = id.trim_start_matches('0');
            Ok(if id.is_empty() { "0" } else { id }.to_owned())
        })
        .collect()
}
fn siblings() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
        && dir.join("mindectl").is_file()
    {
        return dir.into();
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts")
}
fn executable(p: &Path) -> bool {
    if !p.is_file() {
        return false;
    }
    let Ok(path) = CString::new(p.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: path remains NUL-terminated throughout access(2).
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}
fn which(name: &OsStr) -> bool {
    let p = Path::new(name);
    if p.components().count() > 1 {
        return executable(p);
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .any(|dir| executable(&dir.join(p)))
}
fn native(dir: &Path, socket: &Path) -> (bool, Vec<OsString>) {
    if socket.file_name() == Some(OsStr::new("minde-ipc.sock")) {
        let ctl = dir.join("mindectl");
        let mut runtime = OsString::from("XDG_RUNTIME_DIR=");
        runtime.push(socket.parent().unwrap_or(Path::new("/")));
        return (
            executable(&ctl),
            vec!["env".into(), runtime, ctl.into_os_string()],
        );
    }
    let root = dir.parent().unwrap_or(dir);
    let modules = [
        Some(root.join("scheme")),
        Some(root.join("share/minde/scheme")),
        std::env::var_os("MINDE_SCHEME_DIR").map(PathBuf::from),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.join("minde/control-client.scm").is_file());
    let guile = std::env::var_os("MINDE_GUILE")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "guile".into());
    let ready = modules.is_some() && which(&guile);
    let mut ctl = vec![guile, "-q".into(), "--no-auto-compile".into()];
    if let Some(p) = modules {
        ctl.extend(["-L".into(), p.into_os_string()])
    }
    ctl.extend([
        "-c".into(),
        "(use-modules (minde control-client)) (exit (control-client-main (cdr (command-line))))"
            .into(),
        socket.as_os_str().into(),
    ]);
    (ready, ctl)
}
// P1 accepts the standalone target form through a11y::run. Keep the
// explicit socket even for non-default compositor instances.
fn probe_tree(wid: &str, socket: &Path) -> bool {
    let args: [OsString; 7] = [
        "tree".into(),
        "--window".into(),
        wid.into(),
        "--ipc-socket".into(),
        socket.as_os_str().into(),
        "--depth".into(),
        "0".into(),
    ];
    crate::a11y::run(&args, &mut crate::output::Output::captured()) == 0
}
pub fn rows(wid: &str, socket: &Path, probe: &Json) -> Result<Json> {
    let dir = siblings();
    let (ready, ctl) = native(&dir, socket);
    let eval = |expr: String| {
        let mut c = ctl.clone();
        c.extend(["eval".into(), expr.into(), "--json".into()]);
        c
    };
    let helper = |name: &str, op: &str| {
        vec![
            dir.join(name).into_os_string(),
            op.into(),
            "--window".into(),
            wid.into(),
            "--ipc-socket".into(),
            socket.as_os_str().into(),
        ]
    };
    let argv = |cmd: Vec<OsString>| {
        Json::Array(cmd.iter().map(|arg| Json::from(arg.as_os_str())).collect())
    };
    let row = |name: &str, ready: bool, cmd: Vec<OsString>| obj!("name" => name, "ready" => ready, "command" => argv(cmd));
    let mut rows = vec![row(
        "native",
        ready,
        eval(format!("(wm-window-geometry {wid})")),
    )];
    if let Some(name) = probe.get("protocol").and_then(|v| v.string().ok()) {
        let available = probe.get("ready") == Some(&Json::Bool(true));
        let mut protocol = row(name, available, helper("minde-browser", "tabs"));
        if !available {
            protocol.set(
                "reason",
                probe
                    .get("reason")
                    .cloned()
                    .unwrap_or_else(|| "debug-unavailable".into()),
            )?;
        }
        rows.push(protocol);
    }
    let available = probe_tree(wid, socket);
    let mut tree = row("a11y", available, helper("minde-a11y", "tree"));
    if !available {
        tree.set("reason", "no-a11y-tree".into())?;
    }
    rows.push(tree);
    let token: String = ws::random::<6>()?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut visual = row(
        "visual",
        ready,
        eval(format!(
            "(and (not (wm-session-locked?)) (wm-screenshot (string-append (wm-screenshot-directory) \"/window-{wid}-{token}.png\") {wid}))"
        )),
    );
    if let Json::Object(ref mut fields) = visual {
        fields.push((
            "tip".into(),
            format!(
                "For gridded capture (or zoomed crop with rect/zoom) and batched window-relative input without manual sleeps, use: mindectl call screenshot '((window . {wid}) (grid . #t))' --wait and mindectl call send-input! '((window . {wid}) (focus . #t) (steps . ((click X Y) (replace \"...\") (key \"Return\"))) (wait-quiet . #t) (screenshot . focused) (grid . #t))' --wait (wait-quiet waits for repaints/dialogs to settle; screenshot focused captures newly opened dialogs and reports focused-window/new-windows/visual-changed)"
            )
            .into(),
        ));
    }
    let mut capture = ctl;
    capture.extend([
        "call".into(),
        "screenshot".into(),
        format!("((window . {wid}) (focus . #t) (grid . 100))").into(),
        "--wait".into(),
        "--json".into(),
    ]);
    visual.set("typed_command", argv(capture))?;
    rows.push(visual);
    // The existing row order is also the preference order after native.
    if let Some(best) = rows
        .iter_mut()
        .skip(1)
        .find(|r| r.get("ready") == Some(&Json::Bool(true)))
    {
        best.set("recommended", true.into())?;
    }
    Ok(Json::Array(rows))
}
