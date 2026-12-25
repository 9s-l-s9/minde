// SPDX-License-Identifier: GPL-3.0-or-later

//! Command dispatch: the argument handling of `scripts/mindectl` followed by
//! `control-client-main`, in the same order of effects. Whatever this module
//! cannot decide with certainty goes to the Guile client, before a request
//! was sent as a fresh run and afterwards as a replay of the exchanges.

use super::fallback::{self, Exchange};
use super::json;
use super::output::Output;
use super::paths;
use super::sexp::{self, Datum, ReadError};
use super::transport::{self, TransportError, Verdict, Wake, now_ms};
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

// Shared by the native client, Guile client and shell launcher.
const USAGE: &str = include_str!("../../scheme/minde/control-usage.txt");
const COMMAND_HELP: &str = include_str!("../../scheme/minde/control-help.txt");

fn version(program: &str) -> String {
    format!(
        "{program} ({}) {} ({})\n\
         Copyright (C) 2026 Samuel Schmidt\n\
         License {} (GNU GPL version 3 or later).\n\
         This is free software. You may change and redistribute it.\n\
         There is NO WARRANTY, to the extent permitted by law.\n\
         Minde home page: {}\n\
         Report bugs at {}/issues\n",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        env!("MINDE_BUILD_REVISION"),
        env!("CARGO_PKG_LICENSE"),
        env!("CARGO_PKG_REPOSITORY"),
        env!("CARGO_PKG_REPOSITORY"),
    )
}

/// Resolve local information before tracing, delegation, IPC or reading
/// stdin. Bridge parsers own their option arities and broker passthrough.
pub fn local_info(tool: Option<&str>, args: &[OsString]) -> Option<String> {
    let first = args.first()?.to_str()?;
    if matches!(first, "--version" | "-V") {
        return Some(version(match tool {
            Some("a11y") => "minde-a11y",
            Some("browser") => "minde-browser",
            _ => "mindectl",
        }));
    }
    let help = match tool {
        Some("a11y") => super::a11y::help(args, true),
        Some("browser") => super::browser::help(args),
        _ => match first {
            "a11y" => super::a11y::help(&args[1..], false),
            "browser" => super::browser::help(&args[1..]),
            "surfaces" => super::browser::help(args),
            "batch" => super::batch::help(&args[1..]),
            "mcp" => super::mcp::help(&args[1..]),
            _ => return control_help(args),
        },
    };
    help.map(str::to_owned)
}

/// Scan once per consumer without interpreting Scheme data or option values.
/// Help, diagnostics and the batch/MCP guards must agree with the parser on
/// which words are operands, including after the first unconsumed "--".
enum Argument<'a> {
    Operand(&'a str),
    Flag(&'a str),
    Value(&'a str, &'a str),
    UnexpectedValue(&'a str),
    Unknown(&'a str),
}

fn control_arguments<'a>(
    mut words: impl Iterator<Item = &'a str>,
) -> impl Iterator<Item = Argument<'a>> {
    let mut operands_only = false;
    std::iter::from_fn(move || {
        let mut word = words.next()?;
        if !operands_only && word == "--" {
            operands_only = true;
            word = words.next()?;
        }
        if operands_only || !(word.starts_with("--") || word == "-h") {
            return Some(Argument::Operand(word));
        }
        let (name, joined) = word
            .split_once('=')
            .map_or((word, None), |(key, value)| (key, Some(value)));
        Some(match name {
            "--session" | "--revision" | "--request-id" | "--timeout-ms" | "--count"
            | "--output" => match joined.or_else(|| words.next()) {
                Some(value) => Argument::Value(name, value),
                None => Argument::Unknown(name),
            },
            "--machine" | "--scheme" | "--json" | "--backtrace" | "--live" | "--wait"
            | "--events" | "-h" | "--help" => {
                if joined.is_some() {
                    Argument::UnexpectedValue(name)
                } else {
                    Argument::Flag(name)
                }
            }
            _ => Argument::Unknown(word),
        })
    })
}

pub(crate) fn control_operands(args: &[OsString]) -> impl Iterator<Item = &str> {
    control_arguments(args.iter().map(|arg| arg.to_str().unwrap_or_default())).filter_map(|arg| {
        if let Argument::Operand(word) = arg {
            Some(word)
        } else {
            None
        }
    })
}

pub(crate) fn stream_help(args: &[OsString]) -> bool {
    args.iter()
        .take_while(|word| *word != "--")
        .any(|word| word == "-h" || word == "--help")
}

fn control_help(args: &[OsString]) -> Option<String> {
    let mut command = None;
    let mut action = None;
    let mut help = false;
    for arg in control_arguments(args.iter().map(|arg| arg.to_str().unwrap_or_default())) {
        match arg {
            Argument::Flag("-h" | "--help") => {
                help = true;
                break;
            }
            Argument::Operand(word) if command.is_none() => command = Some(word),
            Argument::Operand(word) if command == Some("call") && action.is_none() => {
                action = Some(word);
            }
            _ => {}
        }
    }
    if !help {
        return None;
    }
    let Some(command) = command else {
        return Some(USAGE.to_owned());
    };
    let Some(page) = COMMAND_HELP
        .split("\n\n")
        .find(|page| page.split_ascii_whitespace().nth(2) == Some(command))
    else {
        return Some(USAGE.to_owned());
    };
    let mut text = format!("{}\n", page.trim_end());
    if let Some(name) = action
        && name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_!?".contains(&b))
    {
        text = text.replace("ACTION", name);
    }
    Some(text)
}

const BAD_COMMAND: &str = "invalid command or arguments; run mindectl --help";
const MAX_TIMEOUT_MS: i64 = 3_600_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Human,
    Scheme,
    Json,
}

/// An exception in the Scheme client.
enum Thrown {
    /// `(throw 'client-error MESSAGE)`: reported as `invalid-argument`.
    Client(String),
    /// Anything else, reported as `client-error`.
    Other,
}

/// Why the straight-line native path stopped.
enum Abort {
    Throw(Thrown),
    /// Native code cannot be certain what Guile does: rerun it in Guile.
    Unsure,
    /// A command that is only implemented by the Guile client.
    Delegate,
    Exit(i32),
}

fn client_error(message: impl Into<String>) -> Abort {
    Abort::Throw(Thrown::Client(message.into()))
}

/// Whether a locale name such as `en_US.utf8` or `C.UTF-8@x` names the UTF-8
/// codeset, compared the way glibc normalizes codesets.
fn names_utf8(locale: &str) -> bool {
    let Some((_, codeset)) = locale.split_once('.') else {
        return false;
    };
    let codeset = codeset.split('@').next().unwrap_or_default();
    codeset
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|byte| byte.to_ascii_lowercase())
        .eq(*b"utf8")
}

/// Whether Guile would write non-ASCII text as UTF-8 in this locale.
///
/// Read from the environment in glibc's order of precedence instead of
/// asking `setlocale`, which loads locale data and takes longer than the
/// rest of a command (1.4 to 2 ms measured). A locale without an explicit
/// UTF-8 codeset counts as not UTF-8, which only sends the command to Guile.
/// The one case this cannot see is a UTF-8 name whose locale is not
/// installed: Guile then warns and writes escapes, this client writes UTF-8.
fn utf8_locale() -> bool {
    static CACHE: OnceLock<bool> = OnceLock::new();
    *CACHE.get_or_init(|| {
        ["LC_ALL", "LC_CTYPE", "LANG"]
            .into_iter()
            .find_map(|name| std::env::var_os(name).filter(|value| !value.is_empty()))
            .is_some_and(|value| value.to_str().is_some_and(names_utf8))
    })
}

/// `assq-ref` with `#f` for a missing key.
fn assq(value: &Datum, key: &str) -> Datum {
    value
        .assq_ref(key)
        .map_or(Datum::Bool(false), std::borrow::Cow::into_owned)
}

fn sym(name: &str) -> Datum {
    Datum::Sym(name.to_string())
}

fn written(value: &Datum) -> String {
    sexp::to_written(value)
}

/// `(car reply)` is `error`; replies are validated envelopes.
fn is_error(reply: &Datum) -> bool {
    reply
        .as_list()
        .is_some_and(|items| items.first().is_some_and(|head| head.is_sym("error")))
}

/// `(cadr reply)`.
fn payload(reply: &Datum) -> Datum {
    reply
        .as_list()
        .and_then(|items| items.get(1))
        .cloned()
        .unwrap_or(Datum::Bool(false))
}

/// How an option value reads: `string->number`, restricted to what native
/// code decides with certainty.
enum Number {
    Natural(String),
    /// A number that is not a nonnegative exact integer, or no number.
    Rejected,
}

fn parse_number(value: &str) -> Result<Number, Abort> {
    let (negative, digits) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        let trimmed = digits.trim_start_matches('0');
        return Ok(if negative && !trimmed.is_empty() {
            Number::Rejected
        } else {
            Number::Natural(if trimmed.is_empty() { "0" } else { trimmed }.to_string())
        });
    }
    // Guile numbers begin with one of these ("#x10", "1e3", "10/2", "+inf.0").
    match value.as_bytes().first() {
        Some(b'0'..=b'9' | b'+' | b'-' | b'.' | b'#') => Err(Abort::Delegate),
        _ => Ok(Number::Rejected),
    }
}

fn saturating(digits: &str) -> u64 {
    digits.parse().unwrap_or(u64::MAX)
}

/// The parsed option list, newest first like `acons`.
struct Options(Vec<(String, Datum)>);

impl Options {
    fn push(&mut self, name: &str, value: Datum) {
        self.0.insert(0, (name.to_string(), value));
    }

    /// `(option options NAME #f)`, with `#f` and a missing entry alike
    /// reported as `None`.
    fn get(&self, name: &str) -> Option<&Datum> {
        self.0
            .iter()
            .find(|(entry, _)| entry == name)
            .map(|(_, value)| value)
            .filter(|value| !value.is_false())
    }

    fn number(&self, name: &str) -> Option<u64> {
        match self.get(name) {
            Some(Datum::Int(digits)) => Some(saturating(digits)),
            _ => None,
        }
    }
}

fn parse_options<'a>(arguments: &[&'a str]) -> Result<(Vec<&'a str>, Options), Abort> {
    let mut positionals = Vec::new();
    let mut options = Options(Vec::new());
    for argument in control_arguments(arguments.iter().copied()) {
        match argument {
            Argument::Operand(word) => positionals.push(word),
            Argument::Flag(name) => options.push(name, Datum::Bool(true)),
            Argument::UnexpectedValue(name) => {
                return Err(client_error(format!("{name} takes no value")));
            }
            Argument::Unknown(word) => {
                return Err(client_error(format!(
                    "unknown or incomplete option: {word}"
                )));
            }
            Argument::Value(head, value) => {
                if matches!(head, "--revision" | "--timeout-ms" | "--count") {
                    let Number::Natural(digits) = parse_number(value)? else {
                        return Err(client_error(format!(
                            "{head} requires a nonnegative integer"
                        )));
                    };
                    if head == "--timeout-ms"
                        && (digits == "0" || saturating(&digits) > MAX_TIMEOUT_MS as u64)
                    {
                        return Err(client_error("--timeout-ms must be between 1 and 3600000"));
                    }
                    if head == "--count" && digits == "0" {
                        return Err(client_error("--count must be positive"));
                    }
                    options.push(head, Datum::Int(digits));
                } else {
                    let text = sexp::string(value).ok_or(Abort::Unsure)?;
                    options.push(head, text);
                }
            }
        }
    }
    Ok((positionals, options))
}

fn command_kind(command: &str, args: &[&str]) -> &'static str {
    match command {
        "query" => {
            if args == ["desktop"] {
                "desktop"
            } else {
                "windows"
            }
        }
        "call" | "wait" => "action",
        "help" => {
            if args.is_empty() {
                "help"
            } else {
                "description"
            }
        }
        "events-since" => "events",
        "capabilities" => "capabilities",
        "search" => "search",
        "request" => "request",
        _ => "raw",
    }
}

fn validate_options(command: &str, options: &Options) -> Result<(), Abort> {
    for (name, _) in &options.0 {
        let applies = match name.as_str() {
            "--session" => matches!(command, "call" | "wait" | "events-since"),
            "--revision" | "--request-id" | "--wait" => command == "call",
            "--count" => command == "watch",
            "--live" => command == "check-config",
            "--output" => command == "report",
            "--events" => command == "subscribe",
            "--timeout-ms" => !matches!(command, "watch" | "repl"),
            _ => command != "repl",
        };
        if !applies {
            return Err(client_error(format!("{name} does not apply to {command}")));
        }
    }
    Ok(())
}

/// The `perform-action!` form of `parse-call`, already written.
struct Call {
    action: String,
    arguments: String,
}

fn parse_call(args: &[&str]) -> Result<Call, Abort> {
    let &[name, source] = args else {
        return Err(client_error(BAD_COMMAND));
    };
    let action = sexp::symbol(name).ok_or(Abort::Unsure)?;
    let datum = match sexp::read_one(source) {
        Ok(datum) => datum,
        Err(ReadError::Invalid) if source.bytes().all(|byte| byte.is_ascii_whitespace()) => {
            return Err(client_error("expected exactly one Scheme datum"));
        }
        // Empty-versus-invalid and trailing data pick different messages.
        Err(_) => return Err(Abort::Unsure),
    };
    Ok(Call {
        action: written(&action),
        arguments: written(&datum),
    })
}

fn call_expression(call: &Call, options: &Options) -> String {
    let mut text = format!(
        "(perform-action! (quote {}) (quote {})",
        call.action, call.arguments
    );
    for (name, keyword) in [
        ("--session", "#:session"),
        ("--revision", "#:if-revision"),
        ("--request-id", "#:request-id"),
    ] {
        if let Some(value) = options.get(name) {
            text.push(' ');
            text.push_str(keyword);
            text.push(' ');
            sexp::write(value, &mut text);
        }
    }
    text.push(')');
    text
}

fn build_expression(command: &str, args: &[&str], options: &Options) -> Result<String, Abort> {
    Ok(match (command, args) {
        ("eval", [expression]) => (*expression).to_string(),
        ("capabilities", []) => "(capabilities)".to_string(),
        ("help", []) => "(help)".to_string(),
        ("help", [name]) => {
            let name = sexp::symbol(name).ok_or(Abort::Unsure)?;
            format!("(describe-action (quote {}))", written(&name))
        }
        ("search", [query]) => {
            let query = sexp::string(query).ok_or(Abort::Unsure)?;
            format!("(search-actions {})", written(&query))
        }
        ("query", ["desktop"]) => "(desktop-snapshot)".to_string(),
        ("query", ["windows"]) => "((@@ (minde control) windows-snapshot))".to_string(),
        ("request", []) => "(new-action-request)".to_string(),
        ("events-since", [sequence]) => {
            let Number::Natural(digits) = parse_number(sequence)? else {
                return Err(client_error("sequence must be a nonnegative integer"));
            };
            match options.get("--session") {
                Some(session) => format!("(events-since {digits} #:session {})", written(session)),
                None => format!("(events-since {digits})"),
            }
        }
        _ => return Err(client_error(BAD_COMMAND)),
    })
}

/// The reply the catch-all handler of `control-client-main` prints.
fn handler_reply(thrown: &Thrown) -> Datum {
    let (code, message, stage, started, effects) = match thrown {
        Thrown::Client(message) => (
            "invalid-argument",
            message.as_str(),
            "validation",
            Datum::Bool(false),
            false,
        ),
        Thrown::Other => (
            "client-error",
            "invalid command arguments or reply",
            "client",
            sym("unknown"),
            true,
        ),
    };
    let pair = |key: &str, value: Datum| Datum::cons(sym(key), value);
    Datum::List(
        vec![
            sym("error"),
            sym(code),
            Datum::nil(),
            Datum::Str(message.to_string()),
            Datum::Str(String::new()),
            Datum::List(
                vec![
                    pair("stage", sym(stage)),
                    pair("execution-started?", started),
                    pair("execution-completed?", Datum::Bool(false)),
                    pair("effects-may-have-occurred?", Datum::Bool(effects)),
                ],
                None,
            ),
        ],
        None,
    )
}

fn unique_fields(value: &Datum) -> bool {
    let Some(entries) = value.as_list() else {
        return false;
    };
    let mut keys = std::collections::HashSet::with_capacity(entries.len());
    entries.iter().all(|entry| match entry {
        Datum::List(pair, _) => pair
            .first()
            .and_then(Datum::as_sym)
            .is_some_and(|key| keys.insert(key)),
        _ => false,
    })
}

/// The compositor allocates positive decimal counters within one session.
/// Compare the spelling directly, without imposing a machine integer limit.
fn request_session(id: &Datum) -> Option<&str> {
    let Datum::Str(id) = id else { return None };
    let (session, counter) = id.rsplit_once(':')?;
    (!session.is_empty()
        && !counter.is_empty()
        && !counter.starts_with('0')
        && counter.bytes().all(|b| b.is_ascii_digit()))
    .then_some(session)
}

fn valid_allocation(receipt: &Datum) -> bool {
    unique_fields(receipt)
        && receipt.as_list().is_some_and(|fields| fields.len() == 3)
        && matches!(assq(receipt, "session"), Datum::Str(session)
            if request_session(&assq(receipt, "request-id")) == Some(session.as_str()))
        && matches!(assq(receipt, "revision"), Datum::Int(value) if !value.starts_with('-'))
}

fn valid_receipt(receipt: &Datum, id: &Datum, guard: Option<&Datum>) -> bool {
    if !unique_fields(receipt)
        || assq(receipt, "request-id") != *id
        || receipt
            .assq_ref("schema-version")
            .is_some_and(|version| !matches!(version.as_ref(), Datum::Int(n) if n == "1"))
    {
        return false;
    }
    let session = assq(receipt, "session");
    let Datum::Str(name) = &session else {
        return false;
    };
    if name.is_empty()
        || receipt.assq_ref("revision").is_some_and(
            |revision| !matches!(revision.as_ref(), Datum::Int(n) if !n.starts_with('-')),
        )
    {
        return false;
    }
    match assq(receipt, "status").as_sym() {
        Some("error") => {
            let error = assq(receipt, "error");
            let code = assq(&error, "code");
            if !unique_fields(&error) || code.as_sym().is_none() {
                return false;
            }
            // Validation may reject the supplied guard or the ID itself.
            // Neither case authorizes observing a new ID or session.
            if code.is_sym("session-mismatch") || code.is_sym("invalid-request-id") {
                if !assq(&error, "stage").is_sym("validation")
                    || !assq(&error, "effects-may-have-occurred").is_false()
                {
                    return false;
                }
                if code.is_sym("session-mismatch") {
                    return guard.map_or_else(
                        || request_session(id) != Some(name.as_str()),
                        |expected| expected != &session,
                    );
                }
                return guard.is_none_or(|expected| expected == &session)
                    && request_session(id).is_none_or(|s| s == name);
            }
        }
        Some("pending" | "ready" | "applied" | "unchanged")
            if assq(receipt, "error").is_false() => {}
        _ => return false,
    }
    guard.is_none_or(|expected| expected == &session) && request_session(id) == Some(name.as_str())
}

fn check_action_reply(reply: Datum, id: &Datum, session: Option<&Datum>) -> Datum {
    if is_error(&reply)
        || valid_receipt(
            &reply.as_list().expect("validated ok envelope")[1],
            id,
            session,
        )
    {
        reply
    } else {
        TransportError::new("invalid-reply", "invalid action receipt", true).datum()
    }
}

fn pending(reply: &Datum) -> bool {
    !is_error(reply)
        && matches!(
            assq(&payload(reply), "status").as_sym(),
            Some("pending" | "ready")
        )
}

fn transport_error(reply: &Datum) -> bool {
    is_error(reply)
        && reply
            .as_list()
            .and_then(|items| items.get(5))
            .is_some_and(|meta| assq(meta, "stage").is_sym("transport"))
}

/// Adds `(request-id . ID) (session . S)` to an error reply's metadata, as
/// the Scheme does; replies without metadata stay as they are.
fn with_recovery(reply: Datum, options: &Options) -> Datum {
    let Datum::List(mut items, None) = reply else {
        return reply;
    };
    if items.len() <= 5 {
        return Datum::List(items, None);
    }
    items.truncate(6);
    let Datum::List(entries, None) = &mut items[5] else {
        return Datum::List(items, None);
    };
    let value = |name: &str| options.get(name).cloned().unwrap_or(Datum::Bool(false));
    entries.retain(|entry| {
        !matches!(entry, Datum::List(pair, _)
        if matches!(pair.first().and_then(Datum::as_sym), Some("request-id" | "session")))
    });
    entries.push(Datum::cons(sym("request-id"), value("--request-id")));
    entries.push(Datum::cons(sym("session"), value("--session")));
    Datum::List(items, None)
}

fn is_socket(path: &std::path::Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
}

/// Keep only complete, replayable histories. A disabled history can never
/// become an empty (and therefore freely repeatable) command.
#[derive(Default)]
struct History {
    exchanges: Vec<Exchange>,
    bytes: usize,
}

impl History {
    fn record(history: &mut Option<Self>, expression: &str, reply: Option<Vec<u8>>) {
        let Some(h) = history else { return };
        if let Some(reply) = reply {
            h.bytes += expression.len() + reply.len();
            if h.bytes <= 4 * 1024 * 1024 && h.exchanges.len() < 1024 {
                h.exchanges.push(Exchange {
                    request: expression.as_bytes().to_vec(),
                    reply,
                });
                return;
            }
        }
        *history = None;
    }
}

struct Client<'a> {
    out: &'a mut Output,
    arguments: &'a [OsString],
    ipc: PathBuf,
    recorded: Option<History>,
    deadline: Option<i64>,
    /// Output already left the buffers; nothing may be rerun any more.
    flushed: bool,
}

/// Runs one command and returns its exit status. With a direct `Output` a
/// delegated command may replace the process instead of returning.
pub fn run(arguments: &[OsString], out: &mut Output) -> i32 {
    let mut client = Client {
        out,
        arguments,
        ipc: paths::ipc_socket(),
        recorded: Some(History::default()),
        deadline: None,
        flushed: false,
    };
    client.dispatch()
}

impl Client<'_> {
    fn error_text(&mut self, text: &str) {
        self.out.stderr.extend_from_slice(text.as_bytes());
    }

    /// The shell layer's `case "$command"`.
    fn dispatch(&mut self) -> i32 {
        let arguments = self.arguments;
        let Some(first) = arguments.first() else {
            return self.usage_error();
        };
        match first.to_str() {
            Some("a11y") => return super::a11y::run(&arguments[1..], self.out),
            Some("browser") => {
                if self.out.is_captured() && arguments.get(1).is_some_and(|v| v == "broker") {
                    self.error_text(
                        "mindectl batch: browser broker is not available in batch mode\n",
                    );
                    return 2;
                }
                return super::browser::run_mindectl_browser(&arguments[1..], self.out);
            }
            Some("surfaces") => {
                return super::browser::run_mindectl_surfaces(&arguments[1..], self.out);
            }
            Some("batch") => {
                return if self.out.is_captured() {
                    self.error_text("mindectl batch: batch cannot be nested\n");
                    2
                } else {
                    super::batch::run(&arguments[1..])
                };
            }
            Some("mcp") => {
                return if self.out.is_captured() {
                    self.error_text("mindectl mcp: mcp cannot be nested\n");
                    2
                } else {
                    super::mcp::run(&arguments[1..])
                };
            }
            _ => {}
        }
        // Batch and MCP dispatch directly, after their nesting guards.
        if self.out.is_captured()
            && let Some(text) = local_info(None, arguments)
        {
            self.out.stdout.extend_from_slice(text.as_bytes());
            return 0;
        }
        // Both stream protocols and the bridges are native. Apply the
        // control backend selection to each command, including tool calls.
        if ["MINDE_NO_NATIVE_CTL", "MINDE_GUILE"]
            .iter()
            .any(|name| std::env::var_os(name).is_some())
        {
            return self.delegate_all();
        }
        let words: Option<Vec<&str>> = arguments.iter().map(|word| word.to_str()).collect();
        let Some(words) = words else {
            return self.delegate_all();
        };
        if !words.iter().all(|word| word.is_ascii()) && !utf8_locale() {
            return self.delegate_all();
        }
        match words[0] {
            "subscribe" => match words.as_slice() {
                [_, "--events"] | [_, "--events", "--"] => self.subscribe_events(),
                [_, "--json"] | [_, "--json", "--"] => self.delegate_all(),
                [_, flag] | [_, flag, "--"]
                    if flag.starts_with("--events=") || flag.starts_with("--json=") =>
                {
                    let name = flag.split_once('=').unwrap().0;
                    self.error_text(&format!(
                        "mindectl: invalid-argument: {name} takes no value\n"
                    ));
                    2
                }
                _ => self.usage_error(),
            },
            "report" | "doctor" => self.delegate_all(),
            "eval" | "capabilities" | "help" | "search" | "request" | "call" | "wait"
            | "events-since" | "watch" | "repl" | "check-config" | "query" | "guide" => {
                self.control(&words)
            }
            word if word.starts_with("--") => self.control(&words),
            _ => self.usage_error(),
        }
    }

    fn usage_error(&mut self) -> i32 {
        self.out.stderr.extend_from_slice(USAGE.as_bytes());
        2
    }

    /// Nothing was sent: the Guile client runs the whole command.
    fn delegate_all(&mut self) -> i32 {
        // Reports a missing client itself.
        fallback::delegate(self.arguments, self.out)
    }

    /// Native code is not certain what Guile prints.
    fn unsure(&mut self) -> i32 {
        let Some(history) = self.recorded.as_ref().filter(|_| fallback::available()) else {
            return self.catch_all();
        };
        self.out.stdout.clear();
        self.out.stderr.clear();
        if history.exchanges.is_empty() {
            fallback::delegate(self.arguments, self.out)
        } else {
            fallback::delegate_with_replay(
                self.arguments,
                &history.exchanges,
                &self.ipc,
                self.deadline,
                self.out,
            )
            .unwrap_or_else(|error| {
                self.error_text(&format!("mindectl: replay aborted: {error}\n"));
                3
            })
        }
    }

    /// The `catch #t` handler of `control-client-main` for an exception that
    /// is not a validation error.
    fn catch_all(&mut self) -> i32 {
        self.handler(&Thrown::Other)
    }

    fn handler(&mut self, thrown: &Thrown) -> i32 {
        let mut mode = Mode::Human;
        for arg in control_arguments(
            self.arguments
                .iter()
                .map(|arg| arg.to_str().unwrap_or_default()),
        ) {
            match arg {
                Argument::Flag("--json") => mode = Mode::Json,
                Argument::Flag("--scheme" | "--machine") if mode != Mode::Json => {
                    mode = Mode::Scheme
                }
                Argument::UnexpectedValue(_) => {
                    mode = Mode::Human;
                    break;
                }
                _ => {}
            }
        }
        // A failing projection here would be uncaught in Guile; nothing
        // better exists than the exit status.
        let _ = self.emit_reply(&handler_reply(thrown), "raw", mode, false, false);
        2
    }

    fn resolve(&mut self, result: Result<i32, Abort>) -> i32 {
        match result {
            Ok(code) | Err(Abort::Exit(code)) => code,
            Err(Abort::Throw(thrown)) => self.handler(&thrown),
            Err(Abort::Unsure) => self.unsure(),
            Err(Abort::Delegate) => self.delegate_all(),
        }
    }

    fn flush(&mut self) -> Result<(), Abort> {
        self.recorded = None;
        self.flushed = true;
        // Guile dies of SIGPIPE when the reader goes away.
        self.out
            .flush()
            .map_err(|error| Abort::Exit(super::output::write_error(error)))
    }

    /// Appends text to a stream. Non-ASCII text needs a UTF-8 locale to be
    /// what Guile prints.
    fn put(&mut self, stderr: bool, text: &str) -> Result<(), Abort> {
        if !self.flushed && !text.is_ascii() && !utf8_locale() {
            return Err(Abort::Unsure);
        }
        let buffer = if stderr {
            &mut self.out.stderr
        } else {
            &mut self.out.stdout
        };
        buffer.extend_from_slice(text.as_bytes());
        Ok(())
    }

    /// `ipc-request`, with the exchange kept for a possible replay.
    fn exchange_until(&mut self, expression: &str, deadline: i64) -> Result<Datum, Abort> {
        let response = transport::request_until(&self.ipc, expression, deadline);
        History::record(&mut self.recorded, expression, response.raw);
        match response.verdict {
            Verdict::Reply(reply) => Ok(reply),
            Verdict::Error(error) => Ok(error.datum()),
            Verdict::Exotic => Err(Abort::Unsure),
        }
    }

    /// `request-before-deadline`.
    fn request_before_deadline(&mut self, expression: &str, deadline: i64) -> Result<Datum, Abort> {
        if now_ms() < deadline {
            self.exchange_until(expression, deadline)
        } else {
            Ok(transport::expired_before_sending().datum())
        }
    }

    /// `emit-reply`. Output precedes the exit status computation, as there.
    fn emit_reply(
        &mut self,
        reply: &Datum,
        kind: &str,
        mode: Mode,
        backtrace: bool,
        recovery: bool,
    ) -> Result<i32, Abort> {
        let failed = is_error(reply);
        let items = reply.as_list().ok_or(Abort::Throw(Thrown::Other))?;
        let action_error = !failed && kind == "action" && assq(&items[1], "status").is_sym("error");
        match mode {
            Mode::Json => {
                let (value, kind) = if failed {
                    (reply.clone(), "ipc-error")
                } else {
                    (payload(reply), kind)
                };
                let text =
                    json::control_json(&value, kind).map_err(|_| Abort::Throw(Thrown::Other))?;
                self.put(false, &text)?;
                self.put(false, "\n")?;
            }
            Mode::Scheme => {
                self.put(false, &written(reply))?;
                self.put(false, "\n")?;
            }
            Mode::Human if !failed => {
                let value = payload(reply);
                if kind == "help"
                    && let Datum::Str(text) = &value
                {
                    self.put(false, text)?;
                    if !text.ends_with('\n') {
                        self.put(false, "\n")?;
                    }
                } else {
                    self.put(action_error, &written(&value))?;
                    self.put(action_error, "\n")?;
                }
            }
            Mode::Human => {
                let mut line = String::from("mindectl: ");
                sexp::display(&items[1], &mut line);
                line.push_str(": ");
                sexp::display(&items[3], &mut line);
                line.push('\n');
                self.put(true, &line)?;
                if recovery && transport_error(reply) {
                    let id = assq(&items[5], "request-id");
                    if !id.is_false() {
                        let mut line = format!("mindectl: request-id {}", written(&id));
                        let session = assq(&items[5], "session");
                        if !session.is_false() {
                            line.push_str(&format!(", session {}", written(&session)));
                        }
                        self.put(true, &format!("{line}\n"))?;
                    }
                }
                if backtrace && let Datum::Str(trace) = &items[4] {
                    self.put(true, trace)?;
                }
            }
        }
        Ok(if failed {
            if transport_error(reply) { 3 } else { 1 }
        } else if action_error {
            1
        } else {
            0
        })
    }

    /// `control-client-main` after the shell chose the Guile client.
    fn control(&mut self, words: &[&str]) -> i32 {
        let result = self.control_main(words);
        self.resolve(result)
    }

    fn control_main(&mut self, words: &[&str]) -> Result<i32, Abort> {
        let (positionals, mut options) = parse_options(words)?;
        let Some((&command, args)) = positionals.split_first() else {
            return Err(client_error("missing command"));
        };
        let mode = if options.get("--json").is_some() {
            Mode::Json
        } else if options.get("--scheme").is_some() || options.get("--machine").is_some() {
            Mode::Scheme
        } else {
            Mode::Human
        };
        let kind = command_kind(command, args);
        validate_options(command, &options)?;
        let backtrace = options.get("--backtrace").is_some();
        match command {
            "check-config" | "guide" => Err(Abort::Delegate),
            "query" if args == ["state"] && mode == Mode::Json && options.0.len() == 1 => {
                self.state_request()
            }
            "watch" => {
                if !args.is_empty() {
                    return Err(client_error("watch accepts no positional arguments"));
                }
                let count = options.number("--count");
                self.watch(mode, count)
            }
            "repl" => {
                if !args.is_empty() {
                    return Err(client_error("repl accepts no positional arguments"));
                }
                Err(Abort::Delegate)
            }
            _ => {
                let reply = match self.request_command(command, args, &mut options) {
                    Err(Abort::Unsure)
                        if kind == "action"
                            && self
                                .recorded
                                .as_ref()
                                .is_none_or(|h| !h.exchanges.is_empty()) =>
                    {
                        self.replay_action(command, &options)?
                    }
                    result => result?,
                };
                self.emit_reply(
                    &reply,
                    kind,
                    mode,
                    backtrace,
                    options.get("--wait").is_some(),
                )
            }
        }
    }

    /// Guile can read more datums than the native client. Once a request
    /// has been sent, only a complete replay can establish its result.
    fn replay_action(&mut self, command: &str, options: &Options) -> Result<Datum, Abort> {
        let mut replay = Output::captured();
        if let Some(history) = &self.recorded
            && let Ok(code) = fallback::delegate_with_replay(
                self.arguments,
                &history.exchanges,
                &self.ipc,
                self.deadline,
                &mut replay,
            )
            && (code >= 128
                || matches!(code, 0 | 1 | 3)
                    && (!replay.stdout.is_empty() || (code != 0 && !replay.stderr.is_empty())))
        {
            self.out.stdout.extend(replay.stdout);
            self.out.stderr.extend(replay.stderr);
            return Err(Abort::Exit(code));
        }
        let allocated = options.get("--request-id").is_some();
        let error = if !allocated {
            TransportError::new("invalid-reply", "invalid action request allocation", false)
        } else if options.get("--wait").is_some()
            && self.deadline.is_some_and(|end| now_ms() >= end)
        {
            action_observation_timeout()
        } else {
            TransportError::new("invalid-reply", "invalid action receipt", true)
        };
        Ok(if command == "call" && allocated {
            with_recovery(error.datum(), options)
        } else {
            error.datum()
        })
    }

    /// The generic branch: one request, or the allocate-then-submit pair of
    /// `call`, or the observation of `wait` and `call --wait`.
    fn request_command(
        &mut self,
        command: &str,
        args: &[&str],
        options: &mut Options,
    ) -> Result<Datum, Abort> {
        let waiting = options.get("--wait").is_some();
        let default_timeout = if command == "wait" || waiting {
            10_000
        } else {
            2_000
        };
        let timeout = options
            .number("--timeout-ms")
            .map_or(default_timeout, |value| value as i64);
        let deadline = now_ms() + timeout;
        self.deadline = Some(deadline);
        let mut wake = Wake::new();
        if command == "wait" {
            let &[id] = args else {
                return Err(client_error("wait requires a receipt ID"));
            };
            let id = sexp::string(id).ok_or(Abort::Unsure)?;
            options.push("--request-id", id);
            wake.connect(&self.ipc, deadline.min(now_ms() + 50));
            return self.observe(options, deadline, &mut wake);
        }
        if command != "call" {
            return self
                .request_before_deadline(&build_expression(command, args, options)?, deadline);
        }

        let call = parse_call(args)?;
        if waiting {
            wake.connect(&self.ipc, deadline.min(now_ms() + 50));
        }
        if options.get("--request-id").is_none() {
            let allocation = self.request_before_deadline("(new-action-request)", deadline)?;
            if is_error(&allocation)
                && !(transport_error(&allocation) && payload(&allocation).is_sym("invalid-reply"))
            {
                return Ok(allocation);
            }
            let receipt = payload(&allocation);
            if !valid_allocation(&receipt) {
                return Ok(TransportError::new(
                    "invalid-reply",
                    "invalid action request allocation",
                    false,
                )
                .datum());
            }
            for (option, field) in [
                ("--request-id", "request-id"),
                ("--session", "session"),
                ("--revision", "revision"),
            ] {
                if options.get(option).is_none() {
                    options.push(option, assq(&receipt, field));
                }
            }
        }
        let expression = call_expression(&call, options);
        // Bind recovery and observation to the submitted ID. No reply may
        // redirect polling to a different action.
        if options.get("--session").is_none()
            && let Some(session) = options.get("--request-id").and_then(request_session)
        {
            options.push("--session", Datum::Str(session.into()));
        }
        let id = options
            .get("--request-id")
            .expect("explicit or allocated ID");
        let reply = check_action_reply(
            self.request_before_deadline(&expression, deadline)?,
            id,
            options.get("--session"),
        );
        if waiting && pending(&reply) {
            return self.observe(options, deadline, &mut wake);
        }
        Ok(if is_error(&reply) {
            with_recovery(reply, options)
        } else {
            reply
        })
    }

    /// Observe a submitted call under its original deadline. Standalone wait
    /// retains its own per-query cap and diagnostics.
    fn observe(
        &mut self,
        options: &Options,
        deadline: i64,
        wake: &mut Wake,
    ) -> Result<Datum, Abort> {
        let id = options.get("--request-id").expect("observation ID");
        let session = options.get("--session");
        let expression = status_expression(id, session);
        let submitted = options.get("--wait").is_some();
        let timeout = || {
            if submitted {
                with_recovery(action_observation_timeout().datum(), options)
            } else {
                transport::observation_timeout().datum()
            }
        };
        let mut delay = 50;
        loop {
            let until = if submitted {
                deadline
            } else {
                deadline.min(now_ms() + 2000)
            };
            let reply = check_action_reply(
                self.request_before_deadline(&expression, until)?,
                id,
                session,
            );
            if submitted && transport_error(&reply) {
                let fields = reply.as_list().expect("validated error envelope");
                if fields[1].is_sym("timeout") {
                    return Ok(timeout());
                }
                let error = TransportError::reply(fields[1].clone(), fields[3].clone(), true);
                return Ok(with_recovery(error, options));
            }
            if !pending(&reply) {
                return Ok(reply);
            }
            if now_ms() >= deadline {
                return Ok(timeout());
            }
            let event = wake.await_event(&self.ipc, deadline, delay, delay);
            if now_ms() >= deadline {
                return Ok(timeout());
            }
            delay = if event { 50 } else { 1000.min(delay * 2) };
        }
    }

    /// `watch-desktop`: a snapshot, then journal pages, reconnecting from a
    /// fresh snapshot after any failure. Each record is flushed.
    fn watch(&mut self, mode: Mode, count: Option<u64>) -> Result<i32, Abort> {
        const INTERVAL: i64 = 200;
        let mut wake = Wake::new();
        wake.connect(&self.ipc, now_ms() + 200);
        let mut session = Datum::Bool(false);
        let mut cursor = Datum::Bool(false);
        let mut last_delivered = (Datum::Bool(false), Datum::Bool(false));
        let mut emitted: u64 = 0;
        let mut delay = INTERVAL;
        loop {
            if count.is_some_and(|count| emitted >= count) {
                return Ok(0);
            }
            let snapshot = session.is_false();
            let expression = if snapshot {
                "(desktop-snapshot)".to_string()
            } else {
                format!(
                    "(events-since {} #:session {})",
                    written(&cursor),
                    written(&session)
                )
            };
            let reply = match self.exchange_until(&expression, now_ms() + 2000) {
                Err(Abort::Unsure) if self.flushed => {
                    self.error_text(&format!("mindectl watch: unreadable journal reply; last delivered session {}, cursor {}\n",
                        written(&last_delivered.0), written(&last_delivered.1)));
                    return Ok(3);
                }
                result => result?,
            };
            if is_error(&reply) {
                let mut line = String::from("mindectl watch: ");
                if let Some(code) = reply.as_list().and_then(|items| items.get(1)) {
                    sexp::display(code, &mut line);
                }
                line.push_str("; reconnecting\n");
                self.put(true, &line)?;
                self.flush()?;
                wake.close();
                std::thread::sleep(Duration::from_millis(delay as u64));
                wake.connect(&self.ipc, now_ms() + 200);
                session = Datum::Bool(false);
                cursor = Datum::Bool(false);
                delay = 1000.min(delay * 2);
                continue;
            }
            let data = payload(&reply);
            if snapshot {
                self.publish(&data, "desktop", mode)?;
                session = assq(&data, "session");
                cursor = assq(&data, "event-sequence");
                last_delivered = (session.clone(), cursor.clone());
                emitted += 1;
                delay = INTERVAL;
            } else if !assq(&data, "gap").is_false() || session != assq(&data, "session") {
                session = Datum::Bool(false);
                cursor = Datum::Bool(false);
                delay = INTERVAL;
            } else {
                self.publish(&data, "events", mode)?;
                let more = count.is_none_or(|count| emitted + 1 < count);
                let event = more && wake.await_event(&self.ipc, now_ms() + 2000, delay, 2000);
                cursor = assq(&data, "sequence");
                last_delivered = (session.clone(), cursor.clone());
                emitted += 1;
                delay = if event { INTERVAL } else { 1000.min(delay * 2) };
            }
        }
    }

    fn publish(&mut self, data: &Datum, kind: &str, mode: Mode) -> Result<(), Abort> {
        let line = if mode == Mode::Json {
            let projection =
                json::control_json(data, kind).map_err(|_| Abort::Throw(Thrown::Other))?;
            format!("{{\"type\":\"{kind}\",\"data\":{projection}}}\n")
        } else {
            let record = Datum::List(
                vec![
                    sym("ok"),
                    Datum::List(
                        vec![
                            Datum::cons(sym("type"), sym(kind)),
                            Datum::cons(sym("data"), data.clone()),
                        ],
                        None,
                    ),
                ],
                None,
            );
            format!("{}\n", written(&record))
        };
        self.put(false, &line)?;
        self.flush()
    }

    /// The compositor already encoded the state document as JSON.
    fn state_request(&mut self) -> Result<i32, Abort> {
        let reply = self.exchange_until("(current-state-json)", now_ms() + 2000)?;
        if is_error(&reply) {
            return self.emit_reply(&reply, "raw", Mode::Human, false, false);
        }
        let mut text = String::new();
        sexp::display(&payload(&reply), &mut text);
        text.push('\n');
        self.put(false, &text)?;
        Ok(0)
    }

    /// `mindectl subscribe --events`: one line per event, until EOF.
    fn subscribe_events(&mut self) -> i32 {
        let events = paths::events_socket();
        if !is_socket(&events) {
            self.error_text("mindectl: compositor event socket is unavailable\n");
            return 1;
        }
        let directory = paths::runtime_dir();
        if !paths::is_private_directory(&directory) {
            let message = format!(
                "mindectl: runtime directory is not a private directory of uid {}: {}\n",
                paths::effective_uid(),
                directory.display()
            );
            self.error_text(&message);
            return 1;
        }
        let mut stream = match transport::connect_stream(&events) {
            Ok(stream) => stream,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                self.error_text("mindectl: untrusted event socket peer or directory\n");
                return 1;
            }
            Err(_) => return self.delegate_all(),
        };
        let mut pending: Vec<u8> = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            let n = match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return 1,
            };
            pending.extend_from_slice(&buffer[..n]);
            let mut start = 0;
            while let Some(offset) = pending[start..].iter().position(|&byte| byte == b'\n') {
                let end = start + offset + 1;
                self.out.stdout.extend_from_slice(&pending[start..end]);
                start = end;
                if let Err(Abort::Exit(status)) = self.flush() {
                    return status;
                }
            }
            pending.drain(..start);
        }
        if !pending.is_empty() {
            self.out.stdout.extend_from_slice(&pending);
            self.out.stdout.push(b'\n');
            if let Err(Abort::Exit(status)) = self.flush() {
                return status;
            }
        }
        0
    }
}

fn action_observation_timeout() -> TransportError {
    TransportError::new(
        "observation-timeout",
        "Action observation deadline exceeded. The action may still complete.",
        true,
    )
}

/// `(action-status ID #:session S)`.
fn status_expression(id: &Datum, session: Option<&Datum>) -> String {
    let mut text = format!("(action-status {}", written(id));
    if let Some(session) = session {
        text.push_str(" #:session ");
        sexp::write(session, &mut text);
    }
    text.push(')');
    text
}

#[cfg(test)]
mod tests {
    use super::names_utf8;

    #[test]
    fn disabled_history_stays_disabled_and_wait_history_is_bounded() {
        use super::History;
        let mut history = Some(History::default());
        for _ in 0..1025 {
            History::record(&mut history, "status", Some(vec![]));
        }
        assert!(history.is_none());
        History::record(&mut history, "status", Some(vec![0]));
        assert!(history.is_none());
        let mut history = Some(History::default());
        for _ in 0..5 {
            History::record(&mut history, "status", Some(vec![0; 1024 * 1024]));
        }
        assert!(history.is_none());
        let mut out = super::Output::direct();
        let mut client = super::Client {
            out: &mut out,
            arguments: &[],
            ipc: Default::default(),
            recorded: Some(History::default()),
            deadline: None,
            flushed: false,
        };
        History::record(&mut client.recorded, "snapshot", Some(vec![1]));
        assert!(client.flush().is_ok());
        History::record(&mut client.recorded, "page", Some(vec![2]));
        assert!(client.recorded.is_none());
    }

    #[test]
    fn utf8_codesets_are_recognized_as_glibc_normalizes_them() {
        for name in ["en_US.utf8", "en_US.UTF-8", "C.UTF-8", "de_DE.utf-8@euro"] {
            assert!(names_utf8(name), "{name}");
        }
        for name in [
            "",
            "C",
            "POSIX",
            "en_US",
            "de_DE.ISO-8859-1",
            "ja_JP.eucJP",
            "x.utf8x",
        ] {
            assert!(!names_utf8(name), "{name}");
        }
    }
}
