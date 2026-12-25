// SPDX-License-Identifier: GPL-3.0-or-later
//! Browser control for explicitly opted-in, compositor-identified windows.
pub(crate) mod arguments;
pub(crate) use arguments::help;
pub(crate) mod broker;
mod client;
pub(crate) mod frames;
pub(crate) mod json;
pub(crate) mod procfs;
mod scripts;
mod surfaces;
pub(crate) mod ws;
use crate::output::Output;
use client::Client;
use json::{Json, obj};
use procfs::Endpoint;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;
const TIMEOUT: Duration = Duration::from_secs(8);
const MAX_FRAME: usize = 32 * 1024 * 1024;
pub(crate) const OPS: &[&str] = &[
    "status",
    "tabs",
    "text",
    "eval",
    "find",
    "click",
    "fill",
    "upload",
    "screenshot",
    "batch",
    "surfaces",
];
type Result<T> = std::result::Result<T, Failure>;
#[derive(Clone, Debug)]
pub struct Failure {
    pub code: String,
    pub message: String,
    reason: Option<&'static str>,
    next: Option<String>,
    status: i32,
}
impl Failure {
    fn new(code: &str, msg: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: msg.into(),
            reason: None,
            next: None,
            status: 1,
        }
    }
    pub(super) fn with_reason(mut self, reason: &'static str) -> Self {
        self.reason = Some(reason);
        self
    }
    pub(super) fn with_next(mut self, next: impl Into<String>) -> Self {
        self.next = Some(next.into());
        self
    }
    fn browser(msg: impl Into<String>) -> Self {
        Self::new("browser-error", msg)
    }
    fn at_path(error: io::Error, path: &Path) -> Self {
        let mut failure = Self::from(error);
        let path = path.to_string_lossy();
        let quoted = path.replace('\\', "\\\\").replace('\'', "\\'");
        failure.message.push_str(&format!(": '{quoted}'"));
        failure
    }
    fn transport(msg: &str) -> Self {
        Self {
            status: 3,
            ..Self::new("transport", msg)
        }
    }
    fn json(&self) -> Json {
        let mut reply =
            obj!("ok"=>false,"error"=>self.code.clone(),"message"=>self.message.clone());
        if let Some(reason) = self.reason {
            let _ = reply.set("reason", reason.into());
        }
        if let Some(next) = &self.next {
            let _ = reply.set("next", next.clone().into());
        }
        reply
    }
}
impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        let message = match e.kind() {
            io::ErrorKind::UnexpectedEof => "Debugger closed the connection".into(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "timed out".into(),
            _ => {
                let text = e.to_string();
                e.raw_os_error().map_or(text.clone(), |n| {
                    let description = text
                        .strip_suffix(&format!(" (os error {n})"))
                        .unwrap_or(&text);
                    format!("[Errno {n}] {description}")
                })
            }
        };
        Self::browser(message)
    }
}
/// Arguments following `mindectl browser`, including help and broker mode.
pub fn run_mindectl_browser(args: &[OsString], out: &mut Output) -> i32 {
    run_command(args, out, false)
}
/// Arguments following `mindectl surfaces`. The compositor socket comes from
/// the calling mindectl instance's runtime directory.
pub fn run_mindectl_surfaces(args: &[OsString], out: &mut Output) -> i32 {
    let mut argv = vec!["surfaces".into()];
    argv.extend_from_slice(args);
    run_command(&argv, out, false)
}
/// Standalone helper argv without argv[0]. Only a direct batch reads stdin.
pub fn run_standalone(args: &[OsString], out: &mut Output) -> i32 {
    run_command(args, out, true)
}

fn run_command(args: &[OsString], out: &mut Output, standalone: bool) -> i32 {
    if out.is_captured() {
        run_with_input(args, out, &mut io::empty(), standalone)
    } else {
        run_with_input(args, out, &mut io::stdin().lock(), standalone)
    }
}
pub(crate) fn run_with_input(
    args: &[OsString],
    out: &mut Output,
    input: &mut dyn Read,
    standalone: bool,
) -> i32 {
    let config = match arguments::parse(args, out, standalone) {
        Ok(c) => c,
        Err(status) => return status,
    };
    let result = if let Some(wid) = &config.window {
        run(&config.item, wid, &config.socket, input)
    } else {
        (|| {
            let mut rows = vec![];
            for wid in surfaces::windows(&config.socket)? {
                let entry = match run(&config.item, &wid, &config.socket, input) {
                    Ok((result, _)) => {
                        obj!("window"=>Json::Number(wid),"surfaces"=>result.field("result")?.clone())
                    }
                    Err(e) if matches!(e.code.as_str(), "unknown-window" | "denied-app") => {
                        obj!("window"=>Json::Number(wid),"ok"=>false,"error"=>e.code,"message"=>e.message)
                    }
                    Err(e) => return Err(e),
                };
                rows.push(entry)
            }
            Ok((obj!("ok"=>true,"result"=>rows), 0))
        })()
    };
    output(result, out)
}
fn output(result: Result<(Json, i32)>, out: &mut Output) -> i32 {
    let (answer, status) = result.unwrap_or_else(|e| (e.json(), e.status));
    let _ = writeln!(out.stdout, "{}", answer.output());
    status
}
fn validate(item: &Json) -> Result<&str> {
    let bad = || Failure::new("invalid-operation", "Expected an object with a string op");
    let Json::Object(fields) = item else {
        return Err(bad());
    };
    let op = item
        .get("op")
        .and_then(|s| s.string().ok())
        .ok_or_else(bad)?;
    if !OPS.contains(&op) || matches!(op, "batch" | "surfaces") {
        return Err(Failure::new(
            "invalid-operation",
            format!("Unsupported operation: {op}"),
        ));
    }
    let required: &[&str] = match op {
        "eval" => &["expression"],
        "find" | "click" => &["selector"],
        "fill" => &["selector", "value"],
        "upload" => &["selector", "file"],
        _ => &[],
    };
    if required.iter().any(|k| item.get(k).is_none())
        || fields.iter().any(|(k, v)| match (op, k.as_str()) {
            (_, Some("op")) => !matches!(v, Json::String(_)),
            ("find", Some("all")) => !matches!(v, Json::Bool(_)),
            ("text", Some("selector")) => !matches!(v, Json::String(_)),
            (_, Some(k)) if required.contains(&k) => !matches!(v, Json::String(_)),
            _ => true,
        })
    {
        return Err(Failure::new(
            "invalid-arguments",
            format!("Invalid arguments to {op}"),
        ));
    }
    Ok(op)
}
fn viewport_script(c: &mut Client) -> Result<String> {
    if c.gecko() {
        Ok(scripts::GECKO_VIEWPORT
            .replace("FRAME", &c.call("GetWindowRect", obj!(), false)?.output()))
    } else {
        let metrics = c.call("Page.getLayoutMetrics", obj!(), true)?;
        Ok(scripts::CDP_VIEWPORT.replace(
            "ZOOM",
            &metrics
                .field("cssVisualViewport")?
                .get("zoom")
                .unwrap_or(&1usize.into())
                .output(),
        ))
    }
}
fn operation(c: &mut Client, item: &Json, op: &str) -> Result<Json> {
    match op {
        "tabs" => return c.tabs().map(Json::Array),
        "screenshot" => return Ok(obj!("format"=>"png","data"=>c.screenshot()?)),
        "eval" => return c.evaluate(item.field("expression")?.clone(), obj!()),
        "upload" => {
            return c.upload_file(item.field("selector")?, item.field("file")?.string()?);
        }
        "text" if item.get("selector").is_none() => {
            return c.evaluate_helper("document.body?.innerText ?? ''");
        }
        _ => {}
    }
    let expression = if op == "find" && item.get("all") == Some(&Json::Bool(true)) {
        let viewport = viewport_script(c)?;
        let (before, rest) = scripts::FIND_ALL.split_once("SELECTOR").unwrap();
        format!(
            "{}{}{}",
            before.replace("VIEWPORT", &viewport),
            item.field("selector")?.output(),
            rest
        )
    } else {
        let body = match op {
            "find" => scripts::FIND.replace("VIEWPORT", &viewport_script(c)?),
            "click" => scripts::CLICK.into(),
            "fill" => scripts::FILL.replace("VALUE", &item.field("value")?.output()),
            _ => "return {value: element.innerText ?? element.textContent};".into(),
        };
        let (before, rest) = scripts::ELEMENT.split_once("SELECTOR").unwrap();
        format!(
            "{before}{}{}",
            item.field("selector")?.output(),
            rest.replace("BODY", &body)
        )
    };
    let result = c.evaluate_helper(expression)?;
    if let Some(err) = result.get("error") {
        let code = err.string()?;
        let message = result
            .get("message")
            .and_then(|m| m.string().ok())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if op == "find" && code == "ambiguous" {
                    "find matched multiple elements; narrow the selector or pass --all for read-only discovery".into()
                } else {
                    format!("{op} failed for the selected element")
                }
            });
        return Err(Failure::new(code, message));
    }
    result.field("value").cloned()
}
fn match_tab(tabs: &[Json], title: &str) -> Result<Json> {
    let suffixes = [
        "Google Chrome",
        "Chromium",
        "Brave",
        "Vivaldi",
        "Microsoft Edge",
        "Mozilla Firefox",
        "Firefox",
        "Zen",
        "Zen Browser",
        "LibreWolf",
        "Waterfox",
        "Floorp",
    ];
    let short = [" - ", " — ", " – "]
        .iter()
        .find_map(|sep| {
            let (t, s) = title.rsplit_once(sep)?;
            suffixes
                .iter()
                .any(|n| n.eq_ignore_ascii_case(s))
                .then_some(t)
        })
        .unwrap_or(title);
    let mut matches = tabs.iter().filter(|t| {
        t.get("title")
            .and_then(|v| v.string().ok())
            .is_some_and(|s| !s.is_empty() && (s == title || s == short))
    });
    let first = matches.next().ok_or_else(|| {
        Failure::new(
            "not-found",
            "No browser page matches the compositor window title",
        )
    })?;
    if matches.next().is_some() {
        return Err(Failure::new(
            "ambiguous",
            "Multiple browser pages match the compositor window title",
        ));
    }
    first.field("id").cloned()
}
fn probe(endpoint: &Result<Endpoint>, app: &str) -> Json {
    let protocol = endpoint
        .as_ref()
        .ok()
        .map(Endpoint::protocol)
        .or_else(|| procfs::inferred(app))
        .map(Json::from)
        .unwrap_or(Json::Null);
    let ready = (|| {
        let mut c = Client::open(endpoint.as_ref().map_err(Clone::clone)?)?;
        c.call(
            if c.gecko() {
                "GetWindowHandle"
            } else {
                "Target.getTargets"
            },
            obj!(),
            false,
        )
    })();
    match ready {
        Ok(_) => obj!("protocol"=>protocol,"ready"=>true),
        Err(e) => obj!("protocol"=>protocol,"ready"=>false,"reason"=>e.message),
    }
}
fn run(item: &Json, wid: &str, socket: &Path, input: &mut dyn Read) -> Result<(Json, i32)> {
    if !wid.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Failure {
            status: 2,
            ..Failure::new("invalid-target", "expected a numeric window ID")
        });
    }
    let target = surfaces::identity(socket, wid, false)?;
    let recheck = || {
        if surfaces::identity(socket, wid, true)? != target {
            return Err(Failure::new(
                "window-changed",
                "Compositor window identity changed during request",
            ));
        }
        Ok(())
    };
    let endpoint = procfs::discover(target.pid, &target.app);
    if let Err(e) = &endpoint
        && e.code == "denied-app"
    {
        return Err(e.clone());
    }
    let op = item.field("op")?.string()?;
    if op == "surfaces" {
        return Ok((
            obj!("ok"=>true,"result"=>surfaces::rows(wid,socket,&probe(&endpoint,&target.app))?),
            0,
        ));
    }
    let batch = op == "batch";
    let ops = if batch {
        let mut data = vec![];
        input.take(MAX_FRAME as u64 + 1).read_to_end(&mut data)?;
        if data.len() > MAX_FRAME {
            return Err(Failure::new("frame-limit", "Batch input too large"));
        }
        let Json::Array(items) = json::parse_batch(&data)? else {
            return Err(Failure::new("invalid-batch", "Expected a JSON array"));
        };
        items
    } else {
        vec![item.clone()]
    };
    let mut client = None;
    let mut selected = None;
    let mut completed = vec![];
    for (index, item) in ops.iter().enumerate() {
        let result = (|| {
            let op = validate(item)?;
            let verify = batch || !matches!(op, "status" | "tabs");
            if verify {
                recheck()?
            }
            if !verify && op == "status" {
                return Ok(probe(&endpoint, &target.app));
            }
            let decorate_debug_unavailable = |e: &Failure| {
                let mut err = e.clone();
                if err.code == "debug-unavailable" {
                    err = err
                        .with_reason("no-debug-endpoint")
                        .with_next(format!("mindectl surfaces {wid}"));
                    err.message.push_str(&format!(
                        ". Run mindectl surfaces {wid} to find a ready control method."
                    ));
                }
                err
            };
            let endpoint = endpoint.as_ref().map_err(decorate_debug_unavailable)?;
            let c = match client.as_mut() {
                Some(c) => c,
                None => client
                    .insert(Client::open(endpoint).map_err(|e| decorate_debug_unavailable(&e))?),
            };
            if verify {
                let tabs = c.tabs()?;
                let candidate = match_tab(&tabs, &target.title)?;
                if let Some(id) = &selected {
                    if id != &candidate {
                        return Err(Failure::new(
                            "target-changed",
                            "Browser target changed during batch",
                        ));
                    }
                } else {
                    c.select(&candidate)?;
                    selected = Some(candidate)
                }
                if !c.active()? {
                    return Err(Failure::new(
                        "unverified-target",
                        "The browser window has compositor focus, but focus is outside the matching page (e.g. address bar, tab bar, or modal dialog) or the page is hidden",
                    )
                    .with_reason("page-not-focused"));
                }
                recheck()?;
                if op == "tabs" {
                    return Ok(Json::Array(tabs));
                }
                if op == "status" {
                    return Ok(obj!("protocol"=>endpoint.protocol(),"ready"=>true));
                }
            }
            operation(c, item, op)
        })();
        match result {
            Ok(value) => completed.push(value),
            Err(e) if batch => {
                let mut reply = e.json();
                reply.set("failed_index", index.into())?;
                reply.set("completed", completed.into())?;
                return Ok((reply, e.status));
            }
            Err(e) => return Err(e),
        }
    }
    let answer = if batch {
        obj!("ok"=>true,"results"=>completed)
    } else {
        obj!("ok"=>true,"result"=>completed.pop().unwrap())
    };
    Ok((answer, 0))
}
