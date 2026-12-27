//! Embedded Guile layer: init, safe-ish wrappers around `ffi`, and the
//! Rust-side subrs exposed to Scheme (`wm-spawn`, `wm-quit`, `wm-log`).
//!
//! Thread affinity: `scm_init_guile` binds this OS thread as "the" Guile
//! thread for the simple (non-`scm_with_guile`) embedding API used here.
//! All calls into libguile from this process must happen on that same
//! thread, except that Guile's own REPL server (started from Scheme, see
//! `scheme/init.scm`) spawns its own internal thread that Guile itself
//! manages -- we never touch libguile from other Rust threads.

mod appearance;
mod command;
pub mod ffi;
mod hints;
mod input_config;
pub mod output_config;
mod paths;
mod startup;

pub use appearance::AppearanceChange;
pub use command::{InputStep, KeyboardLayoutSpec, SequenceScreenshot, WmCommand};
pub use output_config::OutputHeadInfo;
use output_config::{SpecValue, parse_output_change_spec, transform_name};
pub use paths::scheme_dir;
pub use startup::init;

use ffi::Scm;
use hints::{
    wm_begin_takeover, wm_dismiss_hints, wm_hints_active, wm_hints_shown, wm_map_surface_rect,
    wm_show_hints, wm_takeover_move, wm_takeover_status, wm_takeover_type,
};
use smithay::reexports::calloop::LoopSignal;
use smithay::reexports::calloop::channel::Sender;
use std::ffi::{CStr, CString};
use std::os::raw::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

/// Set once, before `scm_init_guile`, so `wm-quit` can reach the event loop.
static LOOP_SIGNAL: OnceLock<LoopSignal> = OnceLock::new();
static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn set_loop_signal(signal: LoopSignal) {
    let _ = LOOP_SIGNAL.set(signal);
}

/// Commands enqueued from Scheme (possibly from the REPL thread) to be
/// applied against `&mut MindeState` on the compositor's main thread via
/// a calloop channel.
/// The sending half of the command channel. Set once from `main`/`state.rs`
/// after the channel and its calloop source are created. Reachable from any
/// thread (including the Guile REPL's own thread), unlike direct access to
/// `MindeState`.
static COMMAND_SENDER: OnceLock<Sender<WmCommand>> = OnceLock::new();

/// Children launched by `wm-spawn` are owned by one polling waiter. Dropping a
/// `std::process::Child` does not reap it on Unix, which previously left every
/// closed application as a zombie owned by the compositor.
struct SpawnedChild {
    child: std::process::Child,
    token: Option<i64>,
}

static CHILD_REAPER: OnceLock<std::sync::mpsc::Sender<SpawnedChild>> = OnceLock::new();

fn child_reaper() -> &'static std::sync::mpsc::Sender<SpawnedChild> {
    CHILD_REAPER.get_or_init(|| {
        let (sender, receiver) = std::sync::mpsc::channel::<SpawnedChild>();
        std::thread::Builder::new()
            .name("minde-child-reaper".into())
            .spawn(move || {
                use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
                use std::time::Duration;

                let mut children = Vec::new();
                loop {
                    let next_child = if children.is_empty() {
                        receiver.recv().map_err(|_| RecvTimeoutError::Disconnected)
                    } else {
                        receiver.recv_timeout(Duration::from_millis(250))
                    };
                    match next_child {
                        Ok(child) => children.push(child),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    loop {
                        match receiver.try_recv() {
                            Ok(child) => children.push(child),
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => return,
                        }
                    }
                    children.retain_mut(|SpawnedChild { child, token }| {
                        let status = match child.try_wait() {
                            Ok(None) => return true,
                            Ok(Some(status)) => {
                                tracing::debug!(pid = child.id(), %status, "wm-spawn child exited");
                                status.code()
                            }
                            Err(error) => {
                                tracing::warn!(pid = child.id(), %error, "failed to reap wm-spawn child");
                                None
                            }
                        };
                        if let Some(token) = *token {
                            send_command(WmCommand::ChildExited { token, status });
                        }
                        false
                    });
                }
            })
            .expect("failed to start child reaper");
        sender
    })
}

/// Last known usable area (union of all outputs minus layer-shell
/// exclusive zones). Stored outside `MindeState` so
/// `(wm-output-geometry)` is callable from any thread, including the REPL.
static OUTPUT_X: AtomicI32 = AtomicI32::new(0);
static OUTPUT_Y: AtomicI32 = AtomicI32::new(0);
static OUTPUT_W: AtomicU32 = AtomicU32::new(0);
static OUTPUT_H: AtomicU32 = AtomicU32::new(0);

// Small process facts exposed through `(wm-runtime-info)`. Numeric atomics
// avoid sharing compositor objects with Scheme and remain safe if the opt-in
// unsafe REPL is enabled.
static RUNTIME_BACKEND: AtomicU32 = AtomicU32::new(0); // 1=winit, 2=udev
static XWAYLAND_STATUS: AtomicU32 = AtomicU32::new(0);
static XWAYLAND_DISPLAY: AtomicI32 = AtomicI32::new(-1);
static RUNTIME_STARTED: OnceLock<std::time::Instant> = OnceLock::new();

/// Whether the session is locked (ext-session-lock). Mirrored out of
/// `MindeState` so `(wm-session-locked?)` is callable from any thread,
/// including the REPL. Set from the session-lock handler's lock/unlock
/// transitions (see `src/handlers/session_lock.rs`).
static SESSION_LOCKED: AtomicBool = AtomicBool::new(false);
static SESSION_LOCK_ABANDONED: AtomicBool = AtomicBool::new(false);
// Readiness for suspend is stricter than the immediate input/privacy guard.
static SESSION_LOCK_CONFIRMED: AtomicBool = AtomicBool::new(false);

/// One head (output/monitor) as reported to Scheme: stable id + usable
/// rect (global coordinates) + connector name.
#[derive(Debug, Clone, PartialEq)]
pub struct HeadInfo {
    pub id: u64,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub name: String,
}

/// Current head list, readable from any thread for `(wm-outputs)`.
static HEADS: LazyLock<Mutex<Arc<[HeadInfo]>>> = LazyLock::new(|| Mutex::new(Arc::from([])));

/// Every known output head (enabled or not) with its identity, modes and
/// current configuration, for `(wm-output-heads)`. Replaced wholesale by
/// `MindeState::output_management_refresh` (see `set_output_heads`).
static OUTPUT_HEADS: LazyLock<Mutex<Arc<[OutputHeadInfo]>>> =
    LazyLock::new(|| Mutex::new(Arc::from([])));

/// Publishes the `(wm-output-heads)` snapshot. Called by the compositor
/// after every output-management refresh (hotplug, resize, apply).
pub fn set_output_heads(heads: Vec<OutputHeadInfo>) {
    let heads = Arc::from(heads);
    *OUTPUT_HEADS.lock().unwrap() = heads;
}

/// The seat keyboard's XKB layout groups (human readable names) and the
/// index of the active one, for `(wm-keyboard-layouts)`. Replaced by
/// `MindeState::refresh_keyboard_layouts` (see `set_keyboard_layouts`).
static KEYBOARD_LAYOUTS: LazyLock<Mutex<KeyboardLayoutSnapshot>> = LazyLock::new(|| {
    Mutex::new(KeyboardLayoutSnapshot {
        names: Arc::from([]),
        active: 0,
    })
});

#[derive(Clone)]
struct KeyboardLayoutSnapshot {
    names: Arc<[String]>,
    active: usize,
}

/// Publishes the `(wm-keyboard-layouts)` snapshot. Returns whether the
/// active layout differs from the previously published one, so the caller
/// can fire `handle-keyboard-layout-changed!` only on real changes.
pub fn set_keyboard_layouts(names: Arc<[String]>, active: usize) -> bool {
    let mut snapshot = KEYBOARD_LAYOUTS.lock().unwrap();
    let changed =
        !snapshot.names.is_empty() && (snapshot.active != active || snapshot.names != names);
    *snapshot = KeyboardLayoutSnapshot { names, active };
    changed
}

/// A stored libinput configuration rule (see `wm-configure-input!`).
///
/// Backend-agnostic: this layer only stores normalized values. The udev
/// backend (`src/udev.rs`) maps them onto the libinput `input`-crate enums
/// and applies them to matching devices as they arrive (and re-applies to
/// devices already present). Under winit there is no libinput context, so
/// rules are stored and never applied.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InputRule {
    /// Substring matched against the device name; the empty string matches
    /// every device (`#t` in Scheme).
    pub match_name: String,
    /// tap-to-click: `Some(true/false)` to set, `None` to leave unchanged.
    pub tap: Option<bool>,
    /// natural scrolling: `Some(true/false)` to set, `None` to leave.
    pub natural_scroll: Option<bool>,
    /// acceleration profile: `"flat"` | `"adaptive"`, or `None` to leave.
    pub accel_profile: Option<String>,
    /// click method: `"button-areas"` | `"clickfinger"`, or `None` to leave.
    pub click_method: Option<String>,
    /// Output name; an empty string restores automatic association. None
    /// leaves the output choice from earlier matching rules unchanged.
    pub map_to_output: Option<String>,
    pub options: input_config::InputOptions,
}

/// All rules registered through `wm-configure-input!`, applied in order
/// (later rules win). De-duplicated by `match_name` so repeated config
/// reloads cannot grow the list without bound.
static INPUT_RULES: std::sync::Mutex<Vec<InputRule>> = std::sync::Mutex::new(Vec::new());

/// One input device as reported to Scheme by `(wm-input-devices)`.
#[derive(Debug, Clone)]
pub struct InputDeviceInfo {
    pub name: String,
    pub capabilities: Vec<String>,
}

/// Currently-present libinput devices, maintained by the udev backend on
/// device add/remove. Empty under winit (no libinput context).
static INPUT_DEVICES: LazyLock<Mutex<Arc<Vec<InputDeviceInfo>>>> =
    LazyLock::new(|| Mutex::new(Arc::default()));

/// Snapshot of the stored input rules, for the udev backend to apply.
pub fn input_rules() -> Vec<InputRule> {
    INPUT_RULES.lock().unwrap().clone()
}

/// Records a present input device for `(wm-input-devices)`. Called by the
/// udev backend on `InputEvent::DeviceAdded`.
pub fn register_input_device(name: String, capabilities: Vec<String>) {
    Arc::make_mut(&mut INPUT_DEVICES.lock().unwrap()).push(InputDeviceInfo { name, capabilities });
}

/// Drops the first device registered under `name` (udev
/// `InputEvent::DeviceRemoved`).
pub fn unregister_input_device(name: &str) {
    let mut devices = INPUT_DEVICES.lock().unwrap();
    if let Some(pos) = devices.iter().position(|d| d.name == name) {
        Arc::make_mut(&mut devices).remove(pos);
    }
}

pub fn set_command_sender(sender: Sender<WmCommand>) {
    let _ = COMMAND_SENDER.set(sender);
}

pub fn set_output_geometry(x: i32, y: i32, width: u32, height: u32) {
    OUTPUT_X.store(x, Ordering::SeqCst);
    OUTPUT_Y.store(y, Ordering::SeqCst);
    OUTPUT_W.store(width, Ordering::SeqCst);
    OUTPUT_H.store(height, Ordering::SeqCst);
}

pub fn set_runtime_backend(name: &str) {
    let code = match name {
        "winit" => 1,
        "udev" => 2,
        _ => 0,
    };
    RUNTIME_BACKEND.store(code, Ordering::SeqCst);
    // Initialize both uptime and idle time before loading Scheme policy.
    let _ = RUNTIME_STARTED.set(std::time::Instant::now());
}

pub fn set_xwayland_status(status: &str, display: Option<u32>) {
    let code = match status {
        "disabled" => 1,
        "starting" => 2,
        "ready" => 3,
        "failed" => 4,
        _ => 0,
    };
    XWAYLAND_STATUS.store(code, Ordering::SeqCst);
    XWAYLAND_DISPLAY.store(display.map_or(-1, |number| number as i32), Ordering::SeqCst);
}

pub fn set_session_locked(locked: bool) {
    SESSION_LOCKED.store(locked, Ordering::SeqCst);
}

pub fn set_session_lock_abandoned(abandoned: bool) {
    SESSION_LOCK_ABANDONED.store(abandoned, Ordering::SeqCst);
}

pub fn set_session_lock_confirmed(confirmed: bool) {
    SESSION_LOCK_CONFIRMED.store(confirmed, Ordering::SeqCst);
}

thread_local! {
    /// The compositor state, reachable from `wm-*` primitives while Scheme
    /// runs on the main thread. Set once by `main` after construction and
    /// cleared before the state is dropped; null on every other thread.
    static STATE: std::cell::Cell<*mut crate::MindeState> =
        const { std::cell::Cell::new(std::ptr::null_mut()) };
    /// True while a command is being applied through `STATE`, so a command
    /// issued by Scheme code that Rust calls back into from *inside* that
    /// application is queued instead of re-entering the half-updated state.
    static APPLYING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Publishes `state` as the target for direct command application. Every
/// Rust->Scheme hook runs beneath a calloop callback that already holds
/// `&mut MindeState`; the pointer lets a `wm-*` primitive apply its command
/// while that callback is suspended in Scheme, the same re-entrancy shape
/// as any C callback. The hook call sites therefore must not keep references
/// into the state alive across the call (they pass ids and clones, which is
/// what the compiler enforces for the queued path as well).
pub fn set_state(state: &mut crate::MindeState) {
    STATE.with(|cell| cell.set(state as *mut _));
}

/// Forgets the pointer published by [`set_state`]; later commands queue.
pub fn clear_state() {
    STATE.with(|cell| cell.set(std::ptr::null_mut()));
}

/// Runs `f` against the compositor state when Scheme is executing on the
/// main thread outside a command application, so a `wm-*` query reads the
/// live state instead of a mirror. `None` from the REPL thread, before
/// `set_state`, or re-entrantly from inside `apply_wm_command`.
fn with_state<R>(f: impl FnOnce(&mut crate::MindeState) -> R) -> Option<R> {
    if !on_guile_thread() || APPLYING.with(|cell| cell.get()) {
        return None;
    }
    let state = STATE.with(|cell| cell.get());
    if state.is_null() {
        return None;
    }
    // SAFETY: see `send_command`.
    Some(f(unsafe { &mut *state }))
}

struct ApplyingGuard;

impl Drop for ApplyingGuard {
    fn drop(&mut self) {
        APPLYING.with(|cell| cell.set(false));
    }
}

/// Applies `cmd` to the compositor state. On the Guile thread (every hook,
/// timer, key and IPC evaluation) it runs immediately and reports whether
/// the command found its target, so Scheme observes the result -- geometry,
/// focus, status -- within the same call. From the REPL thread, or while a
/// command is already being applied, it is queued on the calloop channel
/// and `true` only means "queued".
fn send_command(cmd: WmCommand) -> bool {
    if on_guile_thread() && !APPLYING.with(|cell| cell.get()) {
        let state = STATE.with(|cell| cell.get());
        if !state.is_null() {
            APPLYING.with(|cell| cell.set(true));
            let _guard = ApplyingGuard;
            // SAFETY: `state` was published by `set_state` from the main
            // thread, is only read on that thread, and is cleared before the
            // state is dropped. The calloop callback that owns the `&mut`
            // is suspended in a Scheme call for the whole duration.
            let state = unsafe { &mut *state };
            let started = std::time::Instant::now();
            let name = cmd.name();
            let applied = state.apply_wm_command(cmd);
            crate::timing::record_with(crate::timing::Probe::ApplyCommand, started, || {
                name.to_owned()
            });
            return applied;
        }
    }
    match COMMAND_SENDER.get() {
        Some(sender) => sender.send(cmd).is_ok(),
        None => {
            tracing::warn!("wm command sender not initialized yet");
            false
        }
    }
}

/// Runs `f` inside `scm_internal_catch` with a catch-all tag, so a Scheme
/// error is logged and swallowed instead of aborting the compositor.
/// Returns `None` if `f` raised.
///
/// `scm_internal_catch` is synchronous, so the closure lives on this stack
/// frame; a Scheme non-local exit simply leaves it unconsumed and it is
/// dropped on return like any other local.
fn protected_call<F: FnOnce() -> Scm>(f: F) -> Option<Scm> {
    unsafe extern "C" fn body_trampoline<F: FnOnce() -> Scm>(data: *mut c_void) -> Scm {
        let slot = unsafe { &mut *(data as *mut Option<F>) };
        (slot.take().expect("protected_call body entered twice"))()
    }
    unsafe extern "C" fn handler_trampoline(data: *mut c_void, _key: Scm, _args: Scm) -> Scm {
        unsafe {
            *(data as *mut bool) = true;
        }
        ffi::SCM_BOOL_F
    }

    let mut errored = false;
    let mut slot = Some(f);
    let tag = ffi::SCM_BOOL_T; // #t tag means "catch everything"
    let result = unsafe {
        ffi::scm_internal_catch(
            tag,
            body_trampoline::<F>,
            (&mut slot) as *mut Option<F> as *mut c_void,
            handler_trampoline,
            (&mut errored) as *mut bool as *mut c_void,
        )
    };

    if errored {
        tracing::warn!("scheme: error caught during evaluation");
        None
    } else {
        Some(result)
    }
}

fn to_cstring(s: &str) -> CString {
    CString::new(s).unwrap_or_else(|_| CString::new("").unwrap())
}

/// Quotes `s` as a Scheme string literal (only `\` and `"` need escaping;
/// Guile reads every other byte of a path verbatim).
fn scheme_string(s: &str) -> String {
    let mut quoted = String::with_capacity(s.len() + 2);
    quoted.push('"');
    for c in s.chars() {
        if matches!(c, '\\' | '"') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

/// Evaluates a snippet of Scheme source, catching errors.
pub fn eval_string(code: &str) -> Option<Scm> {
    let c = to_cstring(code);
    let ptr = c.as_ptr();
    protected_call(move || unsafe { ffi::scm_c_eval_string(ptr) })
}

struct PinnedSymbol {
    name: &'static str,
    symbol: OnceLock<Scm>,
}

impl PinnedSymbol {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            symbol: OnceLock::new(),
        }
    }

    fn get(&self) -> Scm {
        *self.symbol.get_or_init(|| {
            let symbol = from_symbol(self.name);
            // Guile's symbol table is weak; pin the symbol so this cache
            // can never dangle.
            unsafe { ffi::scm_gc_protect_object(symbol) };
            symbol
        })
    }
}

/// A Scheme top-level name Rust calls into, with its symbol interned once.
///
/// Every call resolves the *current* binding through
/// `scm_module_variable`, so a live `define` from the REPL or a config
/// reload takes effect immediately, while the per-call cost drops to one
/// obarray lookup: no `CString`, no symbol interning and no
/// `scm_internal_catch` frame just to find out whether the name is bound.
struct Hook(PinnedSymbol);

impl Hook {
    const fn new(name: &'static str) -> Self {
        Self(PinnedSymbol::new(name))
    }

    /// The current value bound to the name, or `None` when it is unbound.
    fn value(&self) -> Option<Scm> {
        unsafe {
            let var = ffi::scm_module_variable(ffi::scm_current_module(), self.0.get());
            if var == ffi::SCM_BOOL_F || !to_bool(ffi::scm_variable_bound_p(var)) {
                return None;
            }
            Some(ffi::scm_variable_ref(var))
        }
    }

    /// Calls the bound procedure with `args` under `protected_call`. An
    /// unbound name is a no-op returning `None`, the "missing definition =
    /// no-op" contract shared by every Rust->Scheme hook.
    fn call(&self) -> Option<Scm> {
        call_procedure(self.value()?, &[])
    }

    fn call_with<const N: usize>(&self, args: impl FnOnce() -> [Scm; N]) -> Option<Scm> {
        call_procedure(self.value()?, &args())
    }
}

fn call_procedure(proc: Scm, args: &[Scm]) -> Option<Scm> {
    protected_call(|| unsafe { ffi::scm_call_n(proc, args.as_ptr(), args.len()) })
}

static IPC_EVAL: Hook = Hook::new("minde-ipc-eval");
static PUBLISH_STATUS: Hook = Hook::new("publish-status!");
static HANDLE_KEY: Hook = Hook::new("wm-handle-key");
static WINDOW_MAP: Hook = Hook::new("handle-window-map!");
static WINDOW_TITLE: Hook = Hook::new("handle-window-title-change!");
static WINDOW_UNMAP: Hook = Hook::new("handle-window-unmap!");
static WINDOW_FULLSCREEN: Hook = Hook::new("handle-window-fullscreen!");
static POINTER_FOCUS: Hook = Hook::new("handle-pointer-focus!");
static HEADS_CHANGE: Hook = Hook::new("handle-heads-change!");
static OUTPUT_GEOMETRY: Hook = Hook::new("handle-output-geometry!");
static TIMER: Hook = Hook::new("handle-timer!");
static CHILD_EXIT: Hook = Hook::new("handle-child-exit!");
static PASTE: Hook = Hook::new("handle-paste!");
static WINDOW_MOVE: Hook = Hook::new("handle-window-move!");
static URGENT: Hook = Hook::new("handle-urgent-window!");
static FOREIGN_ACTIVATE: Hook = Hook::new("handle-foreign-activate!");
static FOREIGN_FULLSCREEN: Hook = Hook::new("handle-foreign-fullscreen!");
static FOREIGN_MINIMIZE: Hook = Hook::new("handle-foreign-minimize!");
static OUTPUT_CONFIG_ALLOWED: Hook = Hook::new("output-configuration-allowed?");
static OUTPUT_CONFIGURED: Hook = Hook::new("handle-output-configured!");
static OUTPUT_CONFIGURE_FAILED: Hook = Hook::new("handle-output-configure-failed!");
static KEYBOARD_LAYOUT_CHANGED: Hook = Hook::new("handle-keyboard-layout-changed!");
static INPUT_DEVICE_ADDED: Hook = Hook::new("handle-input-device-added!");
static STARTUP: Hook = Hook::new("handle-startup!");
static SESSION_LOCK: Hook = Hook::new("wm-on-session-lock");
static SESSION_LOCK_LOST: Hook = Hook::new("wm-on-session-lock-lost");
static SESSION_UNLOCK: Hook = Hook::new("wm-on-session-unlock");

/// Evaluate one IPC request through the Scheme-side envelope. This is called
/// only by the calloop IPC source, so Guile and all policy mutation stay on
/// the compositor thread.
pub fn eval_ipc(code: &str) -> Option<Utf8Text> {
    let result = IPC_EVAL.call_with(|| [from_str(code)])?;
    Utf8Text::from_scm(result)
}

/// Asks the public status module to publish after Rust-only state changes
/// such as Xwayland becoming ready.
pub fn publish_status() {
    PUBLISH_STATUS.call();
}

/// Check exactness and range before converting: Guile must not longjmp past
/// Rust-owned values when a caller supplies a flonum, bignum or non-number.
fn to_i64(v: Scm) -> Option<i64> {
    unsafe {
        (ffi::scm_is_signed_integer(v, i64::MIN, i64::MAX) != 0).then(|| ffi::scm_to_int64(v))
    }
}

fn to_i32(v: Scm) -> Option<i32> {
    i32::try_from(to_i64(v)?).ok()
}

fn to_id(v: Scm) -> Option<u64> {
    u64::try_from(to_i64(v)?).ok()
}

fn boolean_arg(v: Scm) -> Option<bool> {
    to_bool(unsafe { ffi::scm_boolean_p(v) }).then(|| to_bool(v))
}

fn geometry_args([x, y, w, h]: [Scm; 4]) -> Option<[i32; 4]> {
    let (x, y, w, h) = (to_i32(x)?, to_i32(y)?, to_i32(w)?, to_i32(h)?);
    x.checked_add(w)?;
    y.checked_add(h)?;
    (w >= 0 && h >= 0).then_some([x, y, w, h])
}

fn placement_args([id, x, y, w, h]: [Scm; 5]) -> Option<(u64, [i32; 4])> {
    Some((to_id(id)?, geometry_args([x, y, w, h])?))
}

// Primitive argument failures return #f normally, so Rust drops any values
// already collected (notably earlier entries of a placement batch).
macro_rules! checked_arg {
    ($value:expr) => {
        match $value {
            Some(value) => value,
            None => return from_bool(false),
        }
    };
}

pub fn to_bool(v: Scm) -> bool {
    unsafe { ffi::scm_to_bool(v) != 0 }
}

/// Test Scheme truth without a throwing boolean conversion. Guile's `#nil`,
/// like `#f`, is false; all other values (including the empty list) are true.
fn scheme_truth(v: Scm) -> bool {
    unsafe { ffi::scm_not(v) == ffi::SCM_BOOL_F }
}

pub fn from_bool(b: bool) -> Scm {
    ffi::scm_from_bool_inline(b)
}

pub fn from_i64(v: i64) -> Scm {
    unsafe { ffi::scm_from_int64(v) }
}

pub fn from_str(s: &str) -> Scm {
    unsafe { ffi::scm_from_utf8_stringn(s.as_ptr().cast(), s.len()) }
}

fn from_symbol(s: &str) -> Scm {
    let c = to_cstring(s);
    unsafe { ffi::scm_from_utf8_symbol(c.as_ptr()) }
}

/// Owns Guile's malloc-allocated UTF-8 encoding independently of the SCM.
pub struct Utf8Text {
    ptr: std::ptr::NonNull<u8>,
    len: usize,
    lossy: Option<String>,
}

impl Utf8Text {
    fn from_scm(value: Scm) -> Option<Self> {
        if unsafe { ffi::scm_string_p(value) } == ffi::SCM_BOOL_F {
            return None;
        }
        let mut len = 0;
        let ptr =
            std::ptr::NonNull::new(unsafe { ffi::scm_to_utf8_stringn(value, &mut len) }.cast())?;
        let bytes = unsafe { std::slice::from_raw_parts(ptr.as_ptr(), len) };
        let lossy = match String::from_utf8_lossy(bytes) {
            std::borrow::Cow::Borrowed(_) => None,
            std::borrow::Cow::Owned(text) => Some(text),
        };
        Some(Self { ptr, len, lossy })
    }

    pub fn as_str(&self) -> &str {
        self.lossy.as_deref().unwrap_or_else(|| {
            // from_scm already checked the bytes; the allocation is immutable.
            unsafe {
                std::str::from_utf8_unchecked(std::slice::from_raw_parts(
                    self.ptr.as_ptr(),
                    self.len,
                ))
            }
        })
    }
}

impl Drop for Utf8Text {
    fn drop(&mut self) {
        unsafe { ffi::free(self.ptr.as_ptr().cast()) };
    }
}

/// Converts a Scheme string SCM to a Rust `String`, preserving embedded NULs.
/// Returns `None` for non-strings without raising through a Rust frame.
pub fn to_string_lossy(value: Scm) -> Option<String> {
    let mut text = Utf8Text::from_scm(value)?;
    Some(
        text.lossy
            .take()
            .unwrap_or_else(|| text.as_str().to_owned()),
    )
}

// ---------------------------------------------------------------------
// Subrs exposed to Scheme
// ---------------------------------------------------------------------

/// Our Wayland socket name, recorded before the backend (and Scheme)
/// start. `wm-spawn` sets WAYLAND_DISPLAY from this explicitly: the
/// process-wide env var is only exported late in main() (exporting it
/// before winit init would make winit connect to ourselves), so children
/// spawned from `handle-startup!` would otherwise inherit a stale/absent
/// WAYLAND_DISPLAY and fail to find the compositor (seen as eww's
/// "Failed to initialize GTK" on the TTY).
pub static SOCKET_NAME: OnceLock<String> = OnceLock::new();

/// The thread that ran `scm_init_guile`, i.e. the compositor main thread.
static GUILE_THREAD: OnceLock<std::thread::ThreadId> = OnceLock::new();

fn on_guile_thread() -> bool {
    GUILE_THREAD.get() == Some(&std::thread::current().id())
}

unsafe extern "C" fn wm_wayland_display() -> Scm {
    SOCKET_NAME
        .get()
        .map_or(ffi::SCM_BOOL_F, |name| from_str(name))
}

/// A string names one executable, even when it contains spaces. Never split,
/// interpolate or pass caller data to an implicit command interpreter.
fn spawn_argv(value: Scm) -> Option<Vec<String>> {
    let argv = if let Some(program) = to_string_lossy(value) {
        vec![program]
    } else {
        string_list(value)?
    };
    if argv.first()?.is_empty() || argv.iter().any(|arg| arg.contains('\0')) {
        return None;
    }
    Some(argv)
}

unsafe extern "C" fn wm_spawn(value: Scm, token: Scm) -> Scm {
    let argv = checked_arg!(spawn_argv(value));
    let token = if token == ffi::SCM_UNDEFINED {
        None
    } else {
        Some(checked_arg!(to_i64(token)))
    };
    if on_guile_thread() {
        from_bool(spawn_on_main_thread(&argv, token))
    } else {
        // Forking from the REPL server thread can deadlock the main
        // thread's GL swap. Copy all arguments before leaving Guile.
        from_bool(send_command(WmCommand::Spawn { argv, token }))
    }
}

/// Actually spawns a child; runs on the main thread only (directly from
/// `wm-spawn`, or via `apply_wm_command` for REPL-thread callers).
/// `std::process::Command` uses `posix_spawn` when it can (no `pre_exec`,
/// cwd or credential changes -- true here), so this never pays for a full
/// `fork` of a process with GPU mappings.
pub fn spawn_on_main_thread(argv: &[String], token: Option<i64>) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    tracing::info!(%program, "wm-spawn");
    let mut command = std::process::Command::new(program);
    command.args(args);
    if let Some(socket) = SOCKET_NAME.get() {
        command.env("WAYLAND_DISPLAY", socket);
    }
    let display = XWAYLAND_DISPLAY.load(Ordering::SeqCst);
    if display >= 0 {
        command.env("DISPLAY", format!(":{display}"));
    } else {
        // Never launch an X11 client on the host display while our server
        // is starting, disabled or failed. Keep the compositor's own env.
        command.env_remove("DISPLAY");
    }
    match command.spawn() {
        Ok(child) => {
            if let Err(error) = child_reaper().send(SpawnedChild { child, token }) {
                tracing::warn!(%program, %error, "failed to hand wm-spawn child to reaper");
                return false;
            }
            true
        }
        Err(error) => {
            tracing::warn!(%program, %error, "wm-spawn failed");
            false
        }
    }
}

pub fn on_child_exit(token: i64, status: Option<i32>) {
    CHILD_EXIT.call_with(|| {
        [
            from_i64(token),
            status.map_or(ffi::SCM_BOOL_F, |code| from_i64(code.into())),
        ]
    });
}

unsafe extern "C" fn wm_quit() -> Scm {
    tracing::info!("wm-quit");
    QUIT_REQUESTED.store(true, Ordering::SeqCst);
    if let Some(signal) = LOOP_SIGNAL.get() {
        signal.stop();
    }
    from_bool(true)
}

unsafe extern "C" fn wm_set_emergency_exit(mods: Scm, key: Scm) -> Scm {
    if mods == ffi::SCM_BOOL_F && key == ffi::SCM_BOOL_F {
        return from_bool(crate::input::configure_emergency_exit(None));
    }
    let mods = checked_arg!(to_i64(mods).and_then(|v| u32::try_from(v).ok()));
    let key = checked_arg!(to_string_lossy(key));
    from_bool(crate::input::configure_emergency_exit(Some((mods, &key))))
}

unsafe extern "C" fn wm_log(msg: Scm) -> Scm {
    if let Some(msg) = to_string_lossy(msg) {
        tracing::info!(target: "scheme", "{msg}");
    }
    from_bool(true)
}

unsafe extern "C" fn wm_place_window(id: Scm, x: Scm, y: Scm, w: Scm, h: Scm) -> Scm {
    let (id, [x, y, w, h]) = checked_arg!(placement_args([id, x, y, w, h]));
    from_bool(send_command(WmCommand::Place { id, x, y, w, h }))
}

unsafe extern "C" fn wm_window_pid(id: Scm) -> Scm {
    let id = checked_arg!(to_id(id));
    with_state(|state| state.window_pid(id))
        .flatten()
        .map_or_else(|| from_bool(false), |pid| from_i64(i64::from(pid)))
}

/// `(wm-window-title ID)` -> `(title . app-id)` as the client set them, or
/// `#f` for an unknown window or off the main thread. Rust owns this
/// fact; Scheme's `window-title` asks here first and keeps its own copy
/// only for rename overrides and for tests without a compositor.
unsafe extern "C" fn wm_window_title(id: Scm) -> Scm {
    let id = checked_arg!(to_id(id));
    match with_state(|state| state.window_title(id)).flatten() {
        Some((title, app_id)) => unsafe { ffi::scm_cons(from_str(&title), from_str(&app_id)) },
        None => from_bool(false),
    }
}

/// `(wm-transient-ids)` returns one snapshot of transient window ids.
/// Used by Scheme gap policy, outside the render loop.
unsafe extern "C" fn wm_transient_ids() -> Scm {
    let ids = with_state(|state| {
        state
            .windows
            .iter()
            .filter_map(|(&id, window)| {
                let transient = window.toplevel().is_some_and(|t| t.parent().is_some())
                    || window
                        .x11_surface()
                        .is_some_and(|x| x.is_transient_for().is_some());
                transient.then_some(id)
            })
            .collect::<Vec<_>>()
    })
    .unwrap_or_default();
    scm_list_map(&ids, |id| from_i64(*id as i64))
}

/// `(wm-window-hints id)` -> `((parent . id-or-#f) (type . symbol)
/// (size . (w . h)-or-#f))`, or `#f` for an unknown window. `type` is one of
/// `normal`, `dialog`, `utility`, `splash`, `other`; a native Wayland window
/// with an xdg-dialog object reports `dialog`.
unsafe extern "C" fn wm_window_hints(id: Scm) -> Scm {
    let id = checked_arg!(to_id(id));
    let Some(hints) = with_state(|state| state.window_hints(id)).flatten() else {
        return from_bool(false);
    };
    let pair = |key: &str, value: Scm| unsafe { ffi::scm_cons(from_symbol(key), value) };
    let parent = hints
        .parent
        .map_or(from_bool(false), |p| from_i64(p as i64));
    let size = hints.size.map_or(from_bool(false), |(w, h)| unsafe {
        ffi::scm_cons(from_i64(w as i64), from_i64(h as i64))
    });
    scm_list(&[
        pair("parent", parent),
        pair("type", from_symbol(hints.kind)),
        pair("size", size),
    ])
}

/// `(wm-floating-ids)` -> the ids Rust currently treats as floating (set
/// through `wm-set-floating`), for `mirror-drift`.
unsafe extern "C" fn wm_floating_ids() -> Scm {
    let ids = with_state(|state| {
        let mut ids: Vec<u64> = state.floating_ids.iter().copied().collect();
        ids.sort_unstable();
        ids
    })
    .unwrap_or_default();
    let items: Vec<Scm> = ids.into_iter().map(|id| from_i64(id as i64)).collect(); // gc-safe: fixnums only
    scm_list(&items)
}

/// `(wm-timing-stats)` -> one `(name count total-us max-us (b1 b2 b3 b4 b5))`
/// entry per probe in `crate::timing`; the buckets are counts at or below
/// 100 us, 1 ms, 4 ms, 16.6 ms and above.
unsafe extern "C" fn wm_timing_stats() -> Scm {
    let probes = crate::timing::snapshot();
    scm_list_map(&probes, |probe| {
        let buckets = scm_list_map(&probe.buckets, |b| from_i64(*b as i64));
        scm_list(&[
            from_symbol(probe.name),
            from_i64(probe.count as i64),
            from_i64(probe.total_us as i64),
            from_i64(probe.max_us as i64),
            buckets,
        ])
    })
}

/// `(wm-timing-slow)` -> the retained samples that exceeded one frame, oldest
/// first, as `(name us age-ms context)`. The context names what was slow: a
/// bound key, a command, an output. It never contains typed text.
unsafe extern "C" fn wm_timing_slow() -> Scm {
    let samples = crate::timing::slow_snapshot();
    scm_list_map(&samples, |sample| {
        scm_list(&[
            from_symbol(sample.name),
            from_i64(sample.us as i64),
            from_i64(sample.age_ms as i64),
            from_str(&sample.context),
        ])
    })
}

/// `(wm-place-windows PLACEMENTS)`: applies a whole layout in one call.
/// PLACEMENTS is a list of `(id x y w h)` (tiled) or `(id x y w h #f)`
/// (float placement) entries. Returns the list of ids whose placement
/// failed (unknown window), so an empty list means every entry applied.
/// A malformed list returns `#f` without applying anything.
unsafe extern "C" fn wm_place_windows(placements: Scm) -> Scm {
    let mut rows = Vec::new();
    let mut list = placements;
    while !to_bool(unsafe { ffi::scm_null_p(list) }) {
        if rows.len() >= 4096 || !to_bool(unsafe { ffi::scm_pair_p(list) }) {
            return from_bool(false);
        }
        let entry = unsafe { ffi::scm_car(list) };
        let mut fields = [ffi::SCM_BOOL_F; 5];
        let mut rest = entry;
        for field in &mut fields {
            if !to_bool(unsafe { ffi::scm_pair_p(rest) }) {
                return from_bool(false);
            }
            *field = unsafe { ffi::scm_car(rest) };
            rest = unsafe { ffi::scm_cdr(rest) };
        }
        let tiled = if to_bool(unsafe { ffi::scm_null_p(rest) }) {
            true
        } else {
            if !to_bool(unsafe { ffi::scm_pair_p(rest) }) {
                return from_bool(false);
            }
            let tiled = checked_arg!(boolean_arg(unsafe { ffi::scm_car(rest) }));
            if !to_bool(unsafe { ffi::scm_null_p(ffi::scm_cdr(rest)) }) {
                return from_bool(false);
            }
            tiled
        };
        let (id, geometry) = checked_arg!(placement_args(fields));
        rows.push((id, geometry, tiled));
        list = unsafe { ffi::scm_cdr(list) };
    }
    let mut failed = Vec::new();
    for (id, [x, y, w, h], tiled) in rows {
        let command = if tiled {
            WmCommand::Place { id, x, y, w, h }
        } else {
            WmCommand::PlaceFloat { id, x, y, w, h }
        };
        if !send_command(command) {
            failed.push(id);
        }
    }
    scm_list_map(&failed, |&id| from_i64(id as i64))
}

/// Monotonic milliseconds from runtime startup to the last input or session
/// activation. Zero denotes startup, so idle time advances before first input.
/// Atomic because the opt-in Scheme REPL can query activity from another thread.
static LAST_ACTIVITY_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn runtime_ms() -> u64 {
    RUNTIME_STARTED.get().map_or(0, |started| {
        started.elapsed().as_millis().min(i64::MAX as u128) as u64
    })
}

pub fn note_activity() {
    LAST_ACTIVITY_MS.store(runtime_ms(), Ordering::Relaxed);
}

unsafe extern "C" fn wm_idle_ms() -> Scm {
    let last = LAST_ACTIVITY_MS.load(Ordering::Relaxed);
    from_i64(runtime_ms().saturating_sub(last) as i64)
}

/// `(wm-session-locked?)` -> boolean: whether the session is currently
/// locked via ext-session-lock (swaylock &c.).
unsafe extern "C" fn wm_session_locked() -> Scm {
    from_bool(SESSION_LOCKED.load(Ordering::SeqCst))
}

unsafe extern "C" fn wm_session_lock_abandoned() -> Scm {
    from_bool(SESSION_LOCK_ABANDONED.load(Ordering::SeqCst))
}

/// `(wm-session-lock-confirmed?)` -> whether this locked session has
/// passed its initial output presentation barrier. The rendering guard stays
/// active through takeover/hotplug. Used by suspend!, not privacy filtering.
unsafe extern "C" fn wm_session_lock_confirmed() -> Scm {
    from_bool(SESSION_LOCK_CONFIRMED.load(Ordering::SeqCst))
}

/// `(wm-publish-event line)` -- mirror one already-serialized event LINE (an
/// s-expression string) to every event-socket subscriber. The Scheme hook glue
/// (event-stream.scm) does the serialization, sanitization and lock-privacy
/// filtering; this just hands the finished line to the fan-out delivery path.
unsafe extern "C" fn wm_publish_event(line: Scm) -> Scm {
    if let Some(line) = Utf8Text::from_scm(line) {
        crate::events::publish_line(line.as_str());
    }
    from_bool(true)
}

/// `(wm-events-active?)` -> boolean: whether any event-socket subscriber is
/// connected. Journaling remains enabled when this returns false.
unsafe extern "C" fn wm_events_active() -> Scm {
    from_bool(crate::events::has_subscribers())
}

/// `(wm-event-cursor)` -> current process-local event journal sequence.
unsafe extern "C" fn wm_event_cursor() -> Scm {
    from_i64(crate::events::cursor() as i64)
}

/// Whether controlled mutations execute directly rather than merely queue.
/// Arbitrary eval remains available on the explicitly unsafe REPL thread.
unsafe extern "C" fn wm_control_ready() -> Scm {
    from_bool(
        on_guile_thread()
            && !APPLYING.with(|cell| cell.get())
            && STATE.with(|cell| !cell.get().is_null()),
    )
}

/// `(wm-events-since cursor)` -> `((sequence . N) (gap . BOOL)
/// (events . ((SEQUENCE LINE) ...)))`. A gap requires a new desktop snapshot.
/// The public Scheme wrapper applies lock-time privacy to historical lines.
unsafe extern "C" fn wm_events_since(cursor: Scm) -> Scm {
    let cursor = checked_arg!(to_i64(cursor));
    let page = crate::events::since(if cursor < 0 { u64::MAX } else { cursor as u64 });
    let events = scm_list_map(&page.events, |event| {
        scm_list(&[from_i64(event.sequence as i64), from_str(event.line())])
    });
    scm_list(&[
        scm_field(&FIELD_SEQUENCE, from_i64(page.sequence as i64)),
        scm_field(&FIELD_GAP, from_bool(page.gap)),
        scm_field(&FIELD_EVENTS, events),
    ])
}

unsafe extern "C" fn wm_send_string(text: Scm, delay: Scm) -> Scm {
    let delay_ms = if delay == ffi::SCM_UNDEFINED {
        20
    } else {
        checked_arg!(to_i64(delay)).max(0) as u64
    };
    let text = checked_arg!(to_string_lossy(text));
    from_bool(send_command(WmCommand::SendString { text, delay_ms }))
}

fn button_number(value: Scm) -> Option<u32> {
    if let Some(value) = to_i64(value) {
        return match value {
            1 | 272 => Some(1),
            2 | 274 => Some(2),
            3 | 273 => Some(3),
            _ => None,
        };
    }
    if to_bool(unsafe { ffi::scm_symbol_p(value) }) {
        return match to_string_lossy(unsafe { ffi::scm_symbol_to_string(value) })?.as_str() {
            "left" => Some(1),
            "middle" => Some(2),
            "right" => Some(3),
            _ => None,
        };
    }
    None
}

unsafe extern "C" fn wm_click(button: Scm, count: Scm) -> Scm {
    let Some(button) = button_number(button) else {
        return from_bool(false);
    };
    let count = if count == ffi::SCM_UNDEFINED {
        1
    } else {
        checked_arg!(to_i64(count))
    };
    if !(1..=32).contains(&count) {
        return from_bool(false);
    }
    from_bool(send_command(WmCommand::Click {
        button,
        count: count as u32,
    }))
}

unsafe extern "C" fn wm_button_press(button: Scm) -> Scm {
    let Some(button) = button_number(button) else {
        return from_bool(false);
    };
    from_bool(send_command(WmCommand::ButtonPress { button }))
}

unsafe extern "C" fn wm_button_release(button: Scm) -> Scm {
    let Some(button) = button_number(button) else {
        return from_bool(false);
    };
    from_bool(send_command(WmCommand::ButtonRelease { button }))
}

/// `(wm-drag x1 y1 x2 y2 [steps])` -- left-button drag with paced
/// intermediate motion events (default 10, at most 200).
unsafe extern "C" fn wm_drag(x1: Scm, y1: Scm, x2: Scm, y2: Scm, steps: Scm) -> Scm {
    let x1 = checked_arg!(to_i32(x1));
    let y1 = checked_arg!(to_i32(y1));
    let x2 = checked_arg!(to_i32(x2));
    let y2 = checked_arg!(to_i32(y2));
    let steps = if steps == ffi::SCM_UNDEFINED {
        10
    } else {
        checked_arg!(to_i64(steps))
    };
    if !(1..=200).contains(&steps) {
        return from_bool(false);
    }
    from_bool(send_command(WmCommand::Drag {
        x1,
        y1,
        x2,
        y2,
        steps: steps as u32,
    }))
}

enum ScreenshotReject {
    DestinationExists,
    Rejected,
}

fn parse_crop_rect(value: Scm) -> Result<Option<[i32; 4]>, ScreenshotReject> {
    if value == ffi::SCM_UNDEFINED || value == ffi::SCM_BOOL_F {
        return Ok(None);
    }
    let mut cur = value;
    let mut nums = [0i32; 4];
    for slot in &mut nums {
        if !to_bool(unsafe { ffi::scm_pair_p(cur) }) {
            return Err(ScreenshotReject::Rejected);
        }
        let item = unsafe { ffi::scm_car(cur) };
        *slot = to_i32(item).ok_or(ScreenshotReject::Rejected)?;
        cur = unsafe { ffi::scm_cdr(cur) };
    }
    if !to_bool(unsafe { ffi::scm_null_p(cur) }) {
        return Err(ScreenshotReject::Rejected);
    }
    let [x, y, w, h] = nums;
    if x < 0 || y < 0 || w <= 0 || h <= 0 || x > 32768 || y > 32768 || w > 8192 || h > 8192 {
        return Err(ScreenshotReject::Rejected);
    }
    Ok(Some(nums))
}

unsafe fn queue_screenshot(
    path: Scm,
    window_id: Scm,
    grid_step: Scm,
    rect: Scm,
    zoom: Scm,
) -> Result<i64, ScreenshotReject> {
    let window_id = if window_id == ffi::SCM_UNDEFINED || window_id == ffi::SCM_BOOL_F {
        None
    } else {
        Some(to_id(window_id).ok_or(ScreenshotReject::Rejected)?)
    };
    let grid_step = if grid_step == ffi::SCM_UNDEFINED || grid_step == ffi::SCM_BOOL_F {
        None
    } else if grid_step == ffi::SCM_BOOL_T {
        Some(100)
    } else {
        let step = to_i64(grid_step).ok_or(ScreenshotReject::Rejected)?;
        if !(25..=400).contains(&step) {
            return Err(ScreenshotReject::Rejected);
        }
        Some(step as u32)
    };
    let crop = parse_crop_rect(rect)?;
    let zoom = if zoom == ffi::SCM_UNDEFINED || zoom == ffi::SCM_BOOL_F {
        1u32
    } else {
        let z = to_i64(zoom).ok_or(ScreenshotReject::Rejected)?;
        if !(1..=4).contains(&z) {
            return Err(ScreenshotReject::Rejected);
        }
        z as u32
    };
    let path = to_string_lossy(path).ok_or(ScreenshotReject::Rejected)?;
    if !path.starts_with('/') || path.contains('\0') {
        return Err(ScreenshotReject::Rejected);
    }
    let destination =
        match crate::screenshot::Destination::prepare_checked(std::path::Path::new(&path)) {
            Ok(destination) => destination,
            Err(error) => {
                tracing::warn!(%error, %path, "wm-screenshot destination rejected");
                return Err(match error {
                    crate::screenshot::PrepareError::DestinationExists => {
                        ScreenshotReject::DestinationExists
                    }
                    crate::screenshot::PrepareError::Other(_) => ScreenshotReject::Rejected,
                });
            }
        };
    let token = crate::automation_dnd::automation_results()
        .allocate(crate::automation_dnd::AutomationOperation::Screenshot);
    if send_command(WmCommand::Screenshot {
        destination,
        window_id,
        token,
        grid_step,
        crop,
        zoom,
    }) {
        Ok(token as i64)
    } else {
        Err(ScreenshotReject::Rejected)
    }
}

/// `(wm-screenshot path [window-id])` -- deferred PNG screenshot of the
/// output under the pointer, or the rectangle of `window-id` using its
/// largest-overlap output's scene and scale. Returns an
/// automation token; completion via `(wm-automation-status token)` ->
/// `(screenshot done|failed)` plus an `automation-result` event line.
/// PATH must name a new file below wm-screenshot-directory. Symlinks are
/// rejected, and publication never overwrites an existing directory entry.
unsafe extern "C" fn wm_screenshot(path: Scm, window_id: Scm) -> Scm {
    if window_id == ffi::SCM_BOOL_F {
        return from_bool(false);
    }
    match unsafe {
        queue_screenshot(
            path,
            window_id,
            ffi::SCM_UNDEFINED,
            ffi::SCM_UNDEFINED,
            ffi::SCM_UNDEFINED,
        )
    } {
        Ok(token) => from_i64(token),
        Err(_) => from_bool(false),
    }
}

/// `(wm-screenshot-checked path [window-id [grid-step [rect [zoom]]]])` -- like
/// `wm-screenshot`, but accepts `#f` for `window-id` (pointer output),
/// optional `grid-step` (`#f`, `#t` for 100 logical px, or integer 25..=400),
/// optional `rect` (`(x y w h)` logical crop inside the captured window or
/// output), optional `zoom` (`1..=4` nearest-neighbor upscale), returns the
/// symbol `destination-exists` when a file, directory or symlink already
/// occupies PATH below `wm-screenshot-directory`, and `#f` for other
/// rejections.
unsafe extern "C" fn wm_screenshot_checked(
    path: Scm,
    window_id: Scm,
    grid_step: Scm,
    rect: Scm,
    zoom: Scm,
) -> Scm {
    match unsafe { queue_screenshot(path, window_id, grid_step, rect, zoom) } {
        Ok(token) => from_i64(token),
        Err(ScreenshotReject::DestinationExists) => from_symbol("destination-exists"),
        Err(ScreenshotReject::Rejected) => from_bool(false),
    }
}

unsafe extern "C" fn wm_screenshot_directory() -> Scm {
    match crate::screenshot::directory() {
        Ok(path) => from_str(&path.to_string_lossy()),
        Err(_) => from_bool(false),
    }
}

unsafe extern "C" fn wm_paste_key() -> Scm {
    from_bool(send_command(WmCommand::PasteKey))
}

unsafe extern "C" fn wm_scroll(dx: Scm, dy: Scm) -> Scm {
    from_bool(send_command(WmCommand::Scroll {
        dx: checked_arg!(to_i64(dx)) as f64,
        dy: checked_arg!(to_i64(dy)) as f64,
    }))
}

/// Parses a human chord string like `"ctrl+a"`, `"ctrl+shift+z"`, `"Return"`,
/// `"Enter"`, or `"Escape"` into `(modifier_mask, xkb_keysym_name)` and checks
/// that the keysym exists in XKB.
fn parse_chord(spec: &str) -> Option<(u32, String)> {
    use smithay::input::keyboard::xkb;

    if spec.is_empty() || spec.contains('\0') {
        return None;
    }
    if spec == "+" {
        return Some((0, "plus".to_owned()));
    }
    let mut mods: u32 = 0;
    let mut rest = spec;
    while let Some(idx) = rest.find('+') {
        if idx == 0 || idx + 1 >= rest.len() {
            break;
        }
        let bit = match rest[..idx].to_ascii_lowercase().as_str() {
            "shift" => 1,
            "ctrl" | "control" => 4,
            "alt" | "mod1" => 8,
            "super" | "meta" | "mod4" | "logo" => 64,
            _ => break,
        };
        mods |= bit;
        rest = &rest[idx + 1..];
    }
    let alias = match rest {
        "Enter" | "enter" | "return" => Some("Return"),
        "esc" | "Esc" | "escape" => Some("Escape"),
        "tab" => Some("Tab"),
        "backspace" | "Backspace" | "bs" => Some("BackSpace"),
        "del" | "delete" => Some("Delete"),
        "space" | "Space" | " " => Some("space"),
        "up" => Some("Up"),
        "down" => Some("Down"),
        "left" => Some("Left"),
        "right" => Some("Right"),
        "home" => Some("Home"),
        "end" => Some("End"),
        "pageup" | "PageUp" | "page_up" => Some("Page_Up"),
        "pagedown" | "PageDown" | "page_down" => Some("Page_Down"),
        "+" => Some("plus"),
        "-" => Some("minus"),
        "/" => Some("slash"),
        "." => Some("period"),
        "," => Some("comma"),
        _ => None,
    };
    let resolved = if let Some(name) = alias {
        name.to_owned()
    } else if mods & (4 | 8 | 64) != 0 && rest.len() == 1 && rest.as_bytes()[0].is_ascii_uppercase()
    {
        // In Ctrl/Alt/Super chords, treat "Ctrl+A" as lowercase "a" so XKB
        // does not implicitly add Shift (and "Ctrl+Shift+Z" already carries
        // the Shift bit explicitly).
        rest.to_ascii_lowercase()
    } else if xkb::keysym_from_name(rest, xkb::KEYSYM_NO_FLAGS).raw() != xkb::keysyms::KEY_NoSymbol
    {
        rest.to_owned()
    } else if let Some(num) = rest.strip_prefix('f')
        && !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
    {
        let upper = format!("F{num}");
        if xkb::keysym_from_name(&upper, xkb::KEYSYM_NO_FLAGS).raw() != xkb::keysyms::KEY_NoSymbol {
            upper
        } else {
            return None;
        }
    } else {
        return None;
    };
    if xkb::keysym_from_name(&resolved, xkb::KEYSYM_NO_FLAGS).raw() == xkb::keysyms::KEY_NoSymbol {
        return None;
    }
    Some((mods, resolved))
}

fn bounded_coord(value: Scm) -> Option<i32> {
    let coord = to_i32(value)?;
    (-10_000..=10_000).contains(&coord).then_some(coord)
}

fn bounded_scroll(value: Scm) -> Option<f64> {
    if let Some(n) = to_i64(value) {
        return (-100..=100).contains(&n).then_some(n as f64);
    }
    if to_bool(unsafe { ffi::scm_real_p(value) }) {
        let f = unsafe { ffi::scm_to_double(value) };
        if f.is_finite() && (-100.0..=100.0).contains(&f) {
            return Some(f);
        }
    }
    None
}

fn parse_input_step(
    mut list: Scm,
    total_sleep_ms: &mut u64,
    total_chars: &mut usize,
) -> Result<InputStep, &'static str> {
    let mut items = Vec::new();
    while to_bool(unsafe { ffi::scm_pair_p(list) }) {
        if items.len() >= 8 {
            return Err("step has too many arguments");
        }
        items.push(unsafe { ffi::scm_car(list) });
        list = unsafe { ffi::scm_cdr(list) };
    }
    if !to_bool(unsafe { ffi::scm_null_p(list) }) || items.is_empty() {
        return Err("each step must be a non-empty proper list");
    }
    if !to_bool(unsafe { ffi::scm_symbol_p(items[0]) }) {
        return Err("step kind must be a symbol");
    }
    let kind = to_string_lossy(unsafe { ffi::scm_symbol_to_string(items[0]) })
        .ok_or("invalid step symbol")?;
    let args = &items[1..];
    const BAD_COORD: &str = "coordinates must be exact integers in -10000..=10000";
    const BAD_BUTTON: &str = "button must be left/middle/right or 1/2/3";
    match kind.as_str() {
        "move" => {
            let [x, y] = args else {
                return Err("move expects (move x y)");
            };
            Ok(InputStep::Move {
                x: bounded_coord(*x).ok_or(BAD_COORD)?,
                y: bounded_coord(*y).ok_or(BAD_COORD)?,
            })
        }
        "click" => match args {
            [] => Ok(InputStep::Click {
                x: None,
                y: None,
                button: 1,
                count: 1,
            }),
            [x, y] => Ok(InputStep::Click {
                x: Some(bounded_coord(*x).ok_or(BAD_COORD)?),
                y: Some(bounded_coord(*y).ok_or(BAD_COORD)?),
                button: 1,
                count: 1,
            }),
            [x, y, button] => Ok(InputStep::Click {
                x: Some(bounded_coord(*x).ok_or(BAD_COORD)?),
                y: Some(bounded_coord(*y).ok_or(BAD_COORD)?),
                button: button_number(*button).ok_or(BAD_BUTTON)?,
                count: 1,
            }),
            [x, y, button, count] => {
                let count = to_i64(*count).ok_or("click count must be an exact integer 1..=32")?;
                if !(1..=32).contains(&count) {
                    return Err("click count must be in 1..=32");
                }
                Ok(InputStep::Click {
                    x: Some(bounded_coord(*x).ok_or(BAD_COORD)?),
                    y: Some(bounded_coord(*y).ok_or(BAD_COORD)?),
                    button: button_number(*button).ok_or(BAD_BUTTON)?,
                    count: count as u32,
                })
            }
            _ => Err("click expects (click [x y [button [count]]])"),
        },
        "double-click" => {
            let [x, y] = args else {
                return Err("double-click expects (double-click x y)");
            };
            Ok(InputStep::Click {
                x: Some(bounded_coord(*x).ok_or(BAD_COORD)?),
                y: Some(bounded_coord(*y).ok_or(BAD_COORD)?),
                button: 1,
                count: 2,
            })
        }
        "right-click" => {
            let [x, y] = args else {
                return Err("right-click expects (right-click x y)");
            };
            Ok(InputStep::Click {
                x: Some(bounded_coord(*x).ok_or(BAD_COORD)?),
                y: Some(bounded_coord(*y).ok_or(BAD_COORD)?),
                button: 3,
                count: 1,
            })
        }
        "drag" => match args {
            [x1, y1, x2, y2] => Ok(InputStep::Drag {
                x1: bounded_coord(*x1).ok_or(BAD_COORD)?,
                y1: bounded_coord(*y1).ok_or(BAD_COORD)?,
                x2: bounded_coord(*x2).ok_or(BAD_COORD)?,
                y2: bounded_coord(*y2).ok_or(BAD_COORD)?,
                steps: 10,
            }),
            [x1, y1, x2, y2, steps] => {
                let steps = to_i64(*steps).ok_or("drag steps must be an exact integer 1..=200")?;
                if !(1..=200).contains(&steps) {
                    return Err("drag steps must be in 1..=200");
                }
                Ok(InputStep::Drag {
                    x1: bounded_coord(*x1).ok_or(BAD_COORD)?,
                    y1: bounded_coord(*y1).ok_or(BAD_COORD)?,
                    x2: bounded_coord(*x2).ok_or(BAD_COORD)?,
                    y2: bounded_coord(*y2).ok_or(BAD_COORD)?,
                    steps: steps as u32,
                })
            }
            _ => Err("drag expects (drag x1 y1 x2 y2 [steps])"),
        },
        "key" => {
            let [chord] = args else {
                return Err("key expects (key \"chord\")");
            };
            let chord = to_string_lossy(*chord).ok_or("key chord must be a string")?;
            let (mods, keysym) = parse_chord(&chord).ok_or(
                "unknown key chord or keysym (examples: \"Return\", \"Escape\", \"ctrl+a\")",
            )?;
            Ok(InputStep::Key { mods, keysym })
        }
        "type" | "replace" => {
            let (text, delay_ms) = match args {
                [text] => (
                    to_string_lossy(*text).ok_or("type/replace text must be a string")?,
                    10u64,
                ),
                [text, delay] => {
                    let delay =
                        to_i64(*delay).ok_or("type/replace delay must be an integer 0..=250")?;
                    if !(0..=250).contains(&delay) {
                        return Err("type/replace delay must be in 0..=250 ms");
                    }
                    (
                        to_string_lossy(*text).ok_or("type/replace text must be a string")?,
                        delay as u64,
                    )
                }
                _ => return Err("type/replace expects (type \"text\" [delay-ms])"),
            };
            if text.contains('\0') {
                return Err("type/replace text cannot contain NUL bytes");
            }
            *total_chars = total_chars
                .checked_add(text.chars().count())
                .ok_or("typed text length overflow")?;
            if *total_chars > 4096 {
                return Err("total typed characters across steps must be <= 4096");
            }
            if kind == "type" {
                Ok(InputStep::Type { text, delay_ms })
            } else {
                Ok(InputStep::Replace { text, delay_ms })
            }
        }
        "paste" => {
            if args.is_empty() {
                Ok(InputStep::Paste)
            } else {
                Err("paste expects (paste) with no arguments")
            }
        }
        "scroll" => {
            const BAD_SCROLL: &str =
                "scroll dx/dy must be wheel notches in -100..=100 (1 notch ~= 15 px, not pixels)";
            match args {
                [dx, dy] => Ok(InputStep::Scroll {
                    x: None,
                    y: None,
                    dx: bounded_scroll(*dx).ok_or(BAD_SCROLL)?,
                    dy: bounded_scroll(*dy).ok_or(BAD_SCROLL)?,
                }),
                [x, y, dx, dy] => Ok(InputStep::Scroll {
                    x: Some(bounded_coord(*x).ok_or(BAD_COORD)?),
                    y: Some(bounded_coord(*y).ok_or(BAD_COORD)?),
                    dx: bounded_scroll(*dx).ok_or(BAD_SCROLL)?,
                    dy: bounded_scroll(*dy).ok_or(BAD_SCROLL)?,
                }),
                _ => Err("scroll expects (scroll dx dy) or (scroll x y dx dy)"),
            }
        }
        "sleep" => {
            let [ms] = args else {
                return Err("sleep expects (sleep ms)");
            };
            let ms = to_i64(*ms).ok_or("sleep duration must be an exact integer 0..=2000")?;
            if !(0..=2000).contains(&ms) {
                return Err("sleep duration must be in 0..=2000 ms");
            }
            *total_sleep_ms = total_sleep_ms
                .checked_add(ms as u64)
                .ok_or("total sleep duration overflow")?;
            if *total_sleep_ms > 10_000 {
                return Err("total sleep across steps must be <= 10000 ms");
            }
            Ok(InputStep::Sleep { ms: ms as u64 })
        }
        _ => Err(
            "unknown step kind (expected move, click, double-click, right-click, drag, key, type, replace, paste, scroll, or sleep)",
        ),
    }
}

/// `(wm-send-input-sequence window-id steps settle-ms [screenshot-path [grid-step [wait-quiet-ms]]])`
/// -- validates and queues a window-bound input sequence with optional trailing
/// screenshot and optional adaptive quiet-settle (`wait-quiet-ms`: `#f` for fixed
/// `settle-ms`, `#t` for 2500 ms max, or exact integer 150..=5000).
/// `screenshot-path` may be `#f`, a path string (captures `window-id`),
/// or `(focused . "/path")` (explicitly captures whichever window holds focus
/// after settle). Passing `#f` for `window-id` runs pure preflight validation
/// (returning `#t`, `(invalid-step index reason)`, `'destination-exists`, or `#f`)
/// without allocating a token or queueing any command.
unsafe extern "C" fn wm_send_input_sequence(
    window_id: Scm,
    steps_scm: Scm,
    settle_ms: Scm,
    screenshot_path: Scm,
    grid_step: Scm,
    wait_quiet: Scm,
) -> Scm {
    let preflight_only = window_id == ffi::SCM_BOOL_F;
    let window_id = if preflight_only {
        0
    } else {
        let Some(id) = to_id(window_id) else {
            return from_bool(false);
        };
        id
    };
    let Some(settle_ms) = to_i64(settle_ms) else {
        return from_bool(false);
    };
    if !(0..=2000).contains(&settle_ms) {
        return from_bool(false);
    }
    let grid_step = if grid_step == ffi::SCM_UNDEFINED || grid_step == ffi::SCM_BOOL_F {
        None
    } else if grid_step == ffi::SCM_BOOL_T {
        Some(100)
    } else {
        let Some(step) = to_i64(grid_step) else {
            return from_bool(false);
        };
        if !(25..=400).contains(&step) {
            return from_bool(false);
        }
        Some(step as u32)
    };
    let wait_quiet_ms = if wait_quiet == ffi::SCM_UNDEFINED || wait_quiet == ffi::SCM_BOOL_F {
        0u64
    } else if wait_quiet == ffi::SCM_BOOL_T {
        2500u64
    } else {
        let Some(ms) = to_i64(wait_quiet) else {
            return from_bool(false);
        };
        if (150..=5000).contains(&ms) {
            ms as u64
        } else {
            return from_bool(false);
        }
    };

    let mut steps = Vec::new();
    let mut cur = steps_scm;
    let mut total_sleep_ms = 0u64;
    let mut total_chars = 0usize;
    let mut index = 0usize;
    while to_bool(unsafe { ffi::scm_pair_p(cur) }) {
        if index >= 64 {
            return from_bool(false);
        }
        let item = unsafe { ffi::scm_car(cur) };
        match parse_input_step(item, &mut total_sleep_ms, &mut total_chars) {
            Ok(parsed) => steps.push(parsed),
            Err(reason) => {
                return scm_list(&[
                    from_symbol("invalid-step"),
                    from_i64(index as i64),
                    from_str(reason),
                ]);
            }
        }
        cur = unsafe { ffi::scm_cdr(cur) };
        index += 1;
    }
    if !to_bool(unsafe { ffi::scm_null_p(cur) }) || steps.is_empty() {
        return from_bool(false);
    }

    let screenshot = if screenshot_path == ffi::SCM_UNDEFINED || screenshot_path == ffi::SCM_BOOL_F
    {
        None
    } else {
        let (capture_focused, path_scm) = if to_bool(unsafe { ffi::scm_pair_p(screenshot_path) }) {
            let tag = unsafe { ffi::scm_car(screenshot_path) };
            if !to_bool(unsafe { ffi::scm_symbol_p(tag) })
                || to_string_lossy(unsafe { ffi::scm_symbol_to_string(tag) }).as_deref()
                    != Some("focused")
            {
                return from_bool(false);
            }
            (true, unsafe { ffi::scm_cdr(screenshot_path) })
        } else {
            (false, screenshot_path)
        };
        let Some(path) = to_string_lossy(path_scm) else {
            return from_bool(false);
        };
        if !path.starts_with('/') || path.contains('\0') {
            return from_bool(false);
        }
        match crate::screenshot::Destination::prepare_checked(std::path::Path::new(&path)) {
            Ok(destination) => Some(SequenceScreenshot {
                destination,
                grid_step,
                capture_focused,
            }),
            Err(crate::screenshot::PrepareError::DestinationExists) => {
                return from_symbol("destination-exists");
            }
            Err(crate::screenshot::PrepareError::Other(error)) => {
                tracing::warn!(%error, %path, "wm-send-input-sequence screenshot rejected");
                return from_bool(false);
            }
        }
    };

    if preflight_only {
        return from_bool(true);
    }

    let token = crate::automation_dnd::automation_results()
        .allocate(crate::automation_dnd::AutomationOperation::InputSequence);
    if send_command(WmCommand::InputSequence {
        window_id,
        steps,
        settle_ms: settle_ms as u64,
        wait_quiet_ms,
        screenshot,
        token,
    }) {
        from_i64(token as i64)
    } else {
        from_bool(false)
    }
}

/// `(wm-send-key mods keysym-name)` -- synthesizes one key press/release
/// (wrapped in the requested modifiers) into the focused window.
unsafe extern "C" fn wm_send_key(mods: Scm, keysym: Scm) -> Scm {
    let mods = checked_arg!(to_i64(mods).and_then(|v| u32::try_from(v.max(0)).ok()));
    let Some(keysym) = to_string_lossy(keysym) else {
        return from_bool(false);
    };
    from_bool(send_command(WmCommand::SendKey { mods, keysym }))
}

unsafe extern "C" fn wm_warp_pointer_relative(dx: Scm, dy: Scm) -> Scm {
    let dx = checked_arg!(to_i32(dx));
    let dy = checked_arg!(to_i32(dy));
    from_bool(send_command(WmCommand::WarpPointerRel { dx, dy }))
}

unsafe extern "C" fn wm_set_key_repeat(on: Scm) -> Scm {
    let on = checked_arg!(boolean_arg(on));
    from_bool(send_command(WmCommand::SetKeyRepeat { on }))
}

unsafe extern "C" fn wm_set_keyboard_repeat(rate: Scm, delay: Scm) -> Scm {
    let rate = checked_arg!(to_i32(rate));
    let delay = checked_arg!(to_i32(delay));
    let settings = checked_arg!(crate::input::KeyboardRepeat::new(rate, delay));
    from_bool(send_command(WmCommand::SetKeyboardRepeat(settings)))
}

unsafe extern "C" fn wm_configure_appearance(settings: Scm) -> Scm {
    match scm_to_alist(settings).and_then(|entries| appearance::parse(&entries)) {
        Ok(changes) => from_bool(send_command(WmCommand::ConfigureAppearance(changes))),
        Err(error) => {
            tracing::warn!(%error, "wm-configure-appearance!: rejected settings");
            from_bool(false)
        }
    }
}

/// `(wm-keyboard-layouts)` -> list of `((name . "English (US)")
/// (active . #t))` alists, one per XKB layout group of the seat keyboard
/// in keymap order. `()` before the keyboard exists.
unsafe extern "C" fn wm_keyboard_layouts() -> Scm {
    let snapshot = KEYBOARD_LAYOUTS.lock().unwrap().clone();
    let mut result = ffi::SCM_EOL;
    for (index, name) in snapshot.names.iter().enumerate().rev() {
        let entry = scm_list(&[
            scm_field(&FIELD_NAME, from_str(name)),
            scm_field(&FIELD_ACTIVE, from_bool(index == snapshot.active)),
        ]);
        result = unsafe { ffi::scm_cons(entry, result) };
    }
    result
}

/// `(wm-set-keyboard-layout! spec)` -- SPEC is a zero-based layout index
/// or one of the symbols `next` / `prev`. Queued to the compositor;
/// returns #t once queued, #f without one. Anything else raises.
fn keyboard_layout_spec(spec: Scm) -> Result<KeyboardLayoutSpec, &'static str> {
    if to_bool(unsafe { ffi::scm_symbol_p(spec) }) {
        match to_string_lossy(unsafe { ffi::scm_symbol_to_string(spec) }).as_deref() {
            Some("next") => Ok(KeyboardLayoutSpec::Next),
            Some("prev") | Some("previous") => Ok(KeyboardLayoutSpec::Prev),
            _ => Err("expected an index, next or prev"),
        }
    } else if to_bool(unsafe { ffi::scm_exact_integer_p(spec) }) {
        to_i64(spec)
            .and_then(|idx| usize::try_from(idx).ok())
            .map(KeyboardLayoutSpec::Index)
            .ok_or("layout index must fit a non-negative machine integer")
    } else {
        Err("expected an index, next or prev")
    }
}

unsafe extern "C" fn wm_set_keyboard_layout(spec: Scm) -> Scm {
    let spec = match keyboard_layout_spec(spec) {
        Ok(spec) => spec,
        Err(message) => scheme_error(c"wm-set-keyboard-layout!", from_str(message)),
    };
    from_bool(send_command(WmCommand::SetKeyboardLayout { spec }))
}

/// `(wm-add-overlay x y text)` -- adds a positioned text overlay at a
/// global logical position (fselect/expose frame labels).
unsafe extern "C" fn wm_add_overlay(x: Scm, y: Scm, text: Scm) -> Scm {
    let x = checked_arg!(to_i32(x));
    let y = checked_arg!(to_i32(y));
    let Some(text) = to_string_lossy(text) else {
        return from_bool(false);
    };
    from_bool(send_command(WmCommand::AddOverlay { x, y, text }))
}

unsafe extern "C" fn wm_clear_overlays() -> Scm {
    from_bool(send_command(WmCommand::ClearOverlays))
}

unsafe extern "C" fn wm_place_float(id: Scm, x: Scm, y: Scm, w: Scm, h: Scm) -> Scm {
    let (id, [x, y, w, h]) = checked_arg!(placement_args([id, x, y, w, h]));
    from_bool(send_command(WmCommand::PlaceFloat { id, x, y, w, h }))
}

unsafe extern "C" fn wm_raise_window(id: Scm) -> Scm {
    let id = checked_arg!(to_id(id));
    from_bool(send_command(WmCommand::Raise { id }))
}

unsafe extern "C" fn wm_set_floating(id: Scm, on: Scm) -> Scm {
    let id = checked_arg!(to_id(id));
    let on = checked_arg!(boolean_arg(on));
    from_bool(send_command(WmCommand::SetFloating { id, on }))
}

unsafe extern "C" fn wm_focus_window(id: Scm) -> Scm {
    let id = checked_arg!(to_id(id));
    from_bool(send_command(WmCommand::Focus { id }))
}

unsafe extern "C" fn wm_close_window(id: Scm) -> Scm {
    let id = checked_arg!(to_id(id));
    from_bool(send_command(WmCommand::Close { id }))
}

unsafe extern "C" fn wm_present_frame(start: Scm, id: Scm) -> Scm {
    if start == ffi::SCM_UNDEFINED {
        return from_bool(send_command(WmCommand::WithdrawFrame));
    }
    let start = checked_arg!(boolean_arg(start));
    let selected = if id != ffi::SCM_BOOL_F {
        Some(checked_arg!(to_id(id)))
    } else {
        None
    };
    from_bool(send_command(WmCommand::PresentFrame { start, selected }))
}
unsafe extern "C" fn wm_stop_sharing() -> Scm {
    from_bool(send_command(WmCommand::StopSharing))
}

unsafe extern "C" fn wm_clear_focus() -> Scm {
    from_bool(send_command(WmCommand::ClearFocus))
}

/// `(wm-message text)` or `(wm-message text timeout-ms)`. Guile passes
/// SCM_UNDEFINED for a missing optional argument.
unsafe extern "C" fn wm_message(text: Scm, timeout: Scm) -> Scm {
    let timeout_ms = if timeout.0 == ffi::SCM_UNDEFINED.0 {
        5000
    } else {
        checked_arg!(to_i64(timeout)).max(0) as u64
    };
    let text = checked_arg!(to_string_lossy(text));
    from_bool(send_command(WmCommand::Message { text, timeout_ms }))
}

unsafe extern "C" fn wm_clear_message() -> Scm {
    from_bool(send_command(WmCommand::ClearMessage))
}

/// `(wm-border-color "#rrggbb")` -- sets the focus-border color.
unsafe extern "C" fn wm_border_color(hex: Scm) -> Scm {
    let Some(hex) = to_string_lossy(hex) else {
        return from_bool(false);
    };
    let s = hex.trim_start_matches('#');
    if s.len() != 6 {
        tracing::warn!(%hex, "wm-border-color: expected #rrggbb");
        return from_bool(false);
    }
    let Ok(v) = u32::from_str_radix(s, 16) else {
        tracing::warn!(%hex, "wm-border-color: bad hex");
        return from_bool(false);
    };
    let rgba = [
        ((v >> 16) & 0xff) as f32 / 255.0,
        ((v >> 8) & 0xff) as f32 / 255.0,
        (v & 0xff) as f32 / 255.0,
        1.0,
    ];
    from_bool(send_command(WmCommand::BorderColor { rgba }))
}

unsafe extern "C" fn wm_focus_rect(x: Scm, y: Scm, w: Scm, h: Scm) -> Scm {
    let [x, y, w, h] = checked_arg!(geometry_args([x, y, w, h]));
    from_bool(send_command(WmCommand::FocusRect { x, y, w, h }))
}

/// `(wm-run-after-ms ms token)` -- see `wm-run-after` in init.scm for the
/// thunk-keeping wrapper.
unsafe extern "C" fn wm_run_after_ms(ms: Scm, token: Scm) -> Scm {
    let ms = checked_arg!(to_i64(ms)).max(0) as u64;
    let token = checked_arg!(to_i64(token));
    from_bool(send_command(WmCommand::RunAfter { ms, token }))
}

unsafe extern "C" fn wm_set_fullscreen(id: Scm, on: Scm) -> Scm {
    let id = checked_arg!(to_id(id));
    let on = checked_arg!(boolean_arg(on));
    from_bool(send_command(WmCommand::Fullscreen { id, on }))
}

unsafe extern "C" fn wm_kill_window(id: Scm) -> Scm {
    let id = checked_arg!(to_id(id));
    from_bool(send_command(WmCommand::Kill { id }))
}

unsafe extern "C" fn wm_warp_pointer(x: Scm, y: Scm) -> Scm {
    let x = checked_arg!(to_i32(x));
    let y = checked_arg!(to_i32(y));
    from_bool(send_command(WmCommand::WarpPointer { x, y }))
}

unsafe extern "C" fn wm_pointer_position() -> Scm {
    let (x, y) = crate::automation_observe::pointer_position();
    scm_list(&[from_i64(x as i64), from_i64(y as i64)])
}

unsafe extern "C" fn wm_pointed_window() -> Scm {
    // Sample both the hit and the coordinates on this event loop turn.
    // In particular, do not consult the rounded IPC pointer mirror.
    match with_state(|s| {
        let p = s.pointer_location;
        s.window_at(p).map(|id| (id, p))
    }) {
        Some(Some((id, p))) => scm_list(&[
            from_i64(id as i64),
            from_i64(p.x.floor() as i64),
            from_i64(p.y.floor() as i64),
        ]),
        _ => ffi::SCM_BOOL_F,
    }
}

unsafe extern "C" fn wm_window_geometry(id: Scm) -> Scm {
    let id = checked_arg!(to_id(id));
    // A configure request is not the committed surface size: terminals can
    // round it to a character grid and clients can commit asynchronously.
    // Safe compositor-thread queries use the same Space facts as screenshot
    // capture. Only unavailable live-state access falls back to the mirror;
    // a live None (unknown or hidden) must not resurrect stale visible bounds.
    let geometry = with_state(|state| state.window_geometry(id))
        .unwrap_or_else(|| crate::automation_observe::window_geometry(id));
    match geometry {
        Some([x, y, w, h]) => scm_list(&[
            from_i64(x as i64),
            from_i64(y as i64),
            from_i64(w as i64),
            from_i64(h as i64),
        ]),
        None => from_bool(false),
    }
}

/// Native committed-geometry epoch, including changes later reversed before
/// Scheme observes them. A query is safe from any Guile-owned thread.
unsafe extern "C" fn wm_geometry_revision() -> Scm {
    from_i64(crate::automation_observe::geometry_revision() as i64)
}

fn string_list(mut list: Scm) -> Option<Vec<String>> {
    let mut strings = Vec::new();
    while !to_bool(unsafe { ffi::scm_null_p(list) }) {
        if strings.len() >= 256 || !to_bool(unsafe { ffi::scm_pair_p(list) }) {
            return None;
        }
        let item = unsafe { ffi::scm_car(list) };
        if !to_bool(unsafe { ffi::scm_string_p(item) }) {
            return None;
        }
        strings.push(to_string_lossy(item)?);
        list = unsafe { ffi::scm_cdr(list) };
    }
    Some(strings)
}

unsafe extern "C" fn wm_drop_files(x: Scm, y: Scm, paths: Scm) -> Scm {
    let x = checked_arg!(to_i32(x));
    let y = checked_arg!(to_i32(y));
    let paths = checked_arg!(string_list(paths));
    let results = crate::automation_dnd::automation_results().clone();
    let source = match crate::automation_dnd::AutomationDndSource::files(paths, results) {
        Ok(source) => source,
        Err(_) => return from_bool(false),
    };
    let token = source.token();
    if send_command(WmCommand::Drop { x, y, source }) {
        from_i64(token as i64)
    } else {
        from_bool(false)
    }
}

unsafe extern "C" fn wm_drop_text(x: Scm, y: Scm, text: Scm) -> Scm {
    let x = checked_arg!(to_i32(x));
    let y = checked_arg!(to_i32(y));
    let text = checked_arg!(to_string_lossy(text));
    let results = crate::automation_dnd::automation_results().clone();
    let token = results.allocate(crate::automation_dnd::AutomationOperation::DropText);
    let source = crate::automation_dnd::AutomationDndSource::text(text, token, results);
    if send_command(WmCommand::Drop { x, y, source }) {
        from_i64(token as i64)
    } else {
        from_bool(false)
    }
}

unsafe extern "C" fn wm_automation_status(token: Scm) -> Scm {
    let token = checked_arg!(to_i64(token));
    if token <= 0 {
        return from_bool(false);
    }
    let Some(result) = crate::automation_dnd::automation_results().get(token as u64) else {
        return from_bool(false);
    };
    let locked = SESSION_LOCKED.load(Ordering::SeqCst);
    let captured_window = (!locked).then_some(result.captured_window).flatten();
    let pointer_shape = (!locked).then_some(result.meta.pointer_shape).flatten();
    let text_input = (!locked).then_some(result.meta.text_input).flatten();
    // Build the metadata alist directly onto a stack-rooted accumulator
    // (reverse order) so every freshly consed pair stays reachable to bdw-gc.
    let mut meta_alist = ffi::SCM_EOL;
    if let Some(ti) = text_input {
        let pair = unsafe { ffi::scm_cons(from_symbol("text-input"), from_symbol(ti)) };
        meta_alist = unsafe { ffi::scm_cons(pair, meta_alist) };
    }
    if let Some(shape) = pointer_shape {
        let pair = unsafe { ffi::scm_cons(from_symbol("pointer-shape"), from_symbol(shape)) };
        meta_alist = unsafe { ffi::scm_cons(pair, meta_alist) };
    }
    if let Some(completed_steps) = result.meta.completed_steps {
        let pair = unsafe {
            ffi::scm_cons(
                from_symbol("completed-steps"),
                from_i64(i64::from(completed_steps)),
            )
        };
        meta_alist = unsafe { ffi::scm_cons(pair, meta_alist) };
    }
    if let Some(reason) = result.meta.reason {
        let pair = unsafe {
            ffi::scm_cons(
                from_symbol("reason"),
                from_symbol(crate::automation_dnd::failure_reason_name(reason)),
            )
        };
        meta_alist = unsafe { ffi::scm_cons(pair, meta_alist) };
    }
    if let Some(phase) = result.meta.phase {
        let pair = unsafe {
            ffi::scm_cons(
                from_symbol("phase"),
                from_symbol(crate::automation_dnd::phase_name(phase)),
            )
        };
        meta_alist = unsafe { ffi::scm_cons(pair, meta_alist) };
    }
    let op = from_symbol(crate::automation_dnd::operation_name(result.operation));
    let status = from_symbol(crate::automation_dnd::status_name(result.status));
    if meta_alist != ffi::SCM_EOL {
        let cap = captured_window.map_or_else(|| from_bool(false), |wid| from_i64(wid as i64));
        let settle = result.settle.map_or_else(
            || from_bool(false),
            |s| from_symbol(crate::automation_dnd::settle_name(s)),
        );
        return scm_list(&[op, status, cap, settle, meta_alist]);
    }
    match (captured_window, result.settle) {
        (Some(wid), Some(settle)) => scm_list(&[
            op,
            status,
            from_i64(wid as i64),
            from_symbol(crate::automation_dnd::settle_name(settle)),
        ]),
        (None, Some(settle)) => scm_list(&[
            op,
            status,
            from_bool(false),
            from_symbol(crate::automation_dnd::settle_name(settle)),
        ]),
        (Some(wid), None) => scm_list(&[op, status, from_i64(wid as i64)]),
        (None, None) => scm_list(&[op, status]),
    }
}

unsafe extern "C" fn wm_request_paste() -> Scm {
    from_bool(send_command(WmCommand::Paste))
}

unsafe extern "C" fn wm_set_clipboard(text: Scm) -> Scm {
    let Some(text) = to_string_lossy(text) else {
        return from_bool(false);
    };
    from_bool(send_command(WmCommand::SetClipboard { text }))
}

unsafe extern "C" fn wm_set_primary(text: Scm) -> Scm {
    let Some(text) = to_string_lossy(text) else {
        return from_bool(false);
    };
    from_bool(send_command(WmCommand::SetPrimary { text }))
}

unsafe extern "C" fn wm_output_geometry() -> Scm {
    let x = OUTPUT_X.load(Ordering::SeqCst) as i64;
    let y = OUTPUT_Y.load(Ordering::SeqCst) as i64;
    let w = OUTPUT_W.load(Ordering::SeqCst) as i64;
    let h = OUTPUT_H.load(Ordering::SeqCst) as i64;
    scm_list(&[from_i64(x), from_i64(y), from_i64(w), from_i64(h)])
}

/// Builds a proper list from a slice of SCM values.
fn scm_list(items: &[Scm]) -> Scm {
    items.iter().rev().fold(ffi::SCM_EOL, |tail, &head| unsafe {
        ffi::scm_cons(head, tail)
    })
}

/// Builds a proper Scheme list by mapping `f` over `items` and consing each
/// result onto an accumulator held in a single stack-rooted `Scm` local, so
/// every heap-allocated value `f` produces (pairs, strings, symbols, ...)
/// stays reachable from the Rust stack for the whole loop.
///
/// This is the safe replacement for the `items.iter().map(f).collect::<Vec<Scm>>()`
/// pattern: a `Vec<Scm>` lives on the Rust heap, which bdw-gc (scanning only
/// the stack, registers and statics) does not see, so a GC triggered by a
/// later allocating call while earlier elements sit only in that `Vec` can
/// collect them out from under us. Iterating `items` in reverse and consing
/// keeps the result in the same order as `items` without a separate reverse
/// pass.
fn scm_list_map<T>(items: &[T], mut f: impl FnMut(&T) -> Scm) -> Scm {
    let mut lst = ffi::SCM_EOL;
    for item in items.iter().rev() {
        let entry = f(item);
        lst = unsafe { ffi::scm_cons(entry, lst) };
    }
    lst
}

/// `(wm-outputs)` -> `((id x y w h name) ...)`, usable rects.
unsafe extern "C" fn wm_outputs() -> Scm {
    let heads = HEADS.lock().unwrap().clone();
    scm_list_map(&heads, |head| {
        scm_list(&[
            from_i64(head.id as i64),
            from_i64(head.x as i64),
            from_i64(head.y as i64),
            from_i64(head.w as i64),
            from_i64(head.h as i64),
            from_str(&head.name),
        ])
    })
}

// Reuse the pinned symbols across the fresh alists returned to each reader.
static FIELD_SEQUENCE: PinnedSymbol = PinnedSymbol::new("sequence");
static FIELD_GAP: PinnedSymbol = PinnedSymbol::new("gap");
static FIELD_EVENTS: PinnedSymbol = PinnedSymbol::new("events");
static FIELD_NAME: PinnedSymbol = PinnedSymbol::new("name");
static FIELD_ACTIVE: PinnedSymbol = PinnedSymbol::new("active");
static FIELD_ENABLED: PinnedSymbol = PinnedSymbol::new("enabled");
static FIELD_MAKE: PinnedSymbol = PinnedSymbol::new("make");
static FIELD_MODEL: PinnedSymbol = PinnedSymbol::new("model");
static FIELD_SERIAL: PinnedSymbol = PinnedSymbol::new("serial");
static FIELD_DESCRIPTION: PinnedSymbol = PinnedSymbol::new("description");
static FIELD_MODE: PinnedSymbol = PinnedSymbol::new("mode");
static FIELD_PREFERRED_MODE: PinnedSymbol = PinnedSymbol::new("preferred-mode");
static FIELD_POSITION: PinnedSymbol = PinnedSymbol::new("position");
static FIELD_SCALE: PinnedSymbol = PinnedSymbol::new("scale");
static FIELD_TRANSFORM: PinnedSymbol = PinnedSymbol::new("transform");
static FIELD_ADAPTIVE_SYNC: PinnedSymbol = PinnedSymbol::new("adaptive-sync");
static FIELD_MODES: PinnedSymbol = PinnedSymbol::new("modes");

/// `(symbol . value)` pair, for building alists.
fn scm_field(key: &PinnedSymbol, value: Scm) -> Scm {
    unsafe { ffi::scm_cons(key.get(), value) }
}

fn from_f64(v: f64) -> Scm {
    unsafe { ffi::scm_from_double(v) }
}

fn scm_mode(m: (i32, i32, i32)) -> Scm {
    scm_list(&[
        from_i64(m.0 as i64),
        from_i64(m.1 as i64),
        from_i64(m.2 as i64),
    ])
}

/// `(wm-output-heads)` -> one alist per known head, disabled ones
/// included:
/// `((name . "DP-1") (enabled . #t) (make . "DEL") (model . "U2723QE")
///   (serial . "ABC") (description . "DEL U2723QE ABC")
///   (mode . (3840 2160 60000)) (preferred-mode . (3840 2160 60000))
///   (position . (1920 0)) (scale . 1.5) (transform . normal)
///   (adaptive-sync . #f) (modes . ((3840 2160 60000) ...)))`.
/// `mode`/`preferred-mode` are `#f` when unknown; `adaptive-sync` is
/// `#t`/`#f`, or the symbol `unsupported` where the backend cannot do it.
unsafe extern "C" fn wm_output_heads() -> Scm {
    let heads = OUTPUT_HEADS.lock().unwrap().clone();
    let opt_mode = |m: Option<(i32, i32, i32)>| m.map_or(ffi::SCM_BOOL_F, scm_mode);
    scm_list_map(&heads, |h| {
        let modes = scm_list_map(&h.modes, |m| scm_mode(*m));
        scm_list(&[
            scm_field(&FIELD_NAME, from_str(&h.name)),
            scm_field(&FIELD_ENABLED, from_bool(h.enabled)),
            scm_field(&FIELD_MAKE, from_str(&h.make)),
            scm_field(&FIELD_MODEL, from_str(&h.model)),
            scm_field(&FIELD_SERIAL, from_str(&h.serial)),
            scm_field(&FIELD_DESCRIPTION, from_str(&h.description)),
            scm_field(&FIELD_MODE, opt_mode(h.current_mode)),
            scm_field(&FIELD_PREFERRED_MODE, opt_mode(h.preferred_mode)),
            scm_field(
                &FIELD_POSITION,
                scm_list(&[from_i64(h.position.0 as i64), from_i64(h.position.1 as i64)]),
            ),
            scm_field(&FIELD_SCALE, from_f64(h.scale)),
            scm_field(&FIELD_TRANSFORM, from_symbol(transform_name(h.transform))),
            scm_field(
                &FIELD_ADAPTIVE_SYNC,
                match h.adaptive_sync {
                    Some(on) => from_bool(on),
                    None => from_symbol("unsupported"),
                },
            ),
            scm_field(&FIELD_MODES, modes),
        ])
    })
}

/// Converts an SCM datum into a [`SpecValue`] (booleans, exact integers,
/// reals, strings, symbols and proper lists). `Err` names the offending
/// value's kind.
fn scm_to_spec_value(v: Scm) -> Result<SpecValue, String> {
    unsafe {
        if to_bool(ffi::scm_boolean_p(v)) {
            return Ok(SpecValue::Bool(to_bool(v)));
        }
        if to_bool(ffi::scm_exact_integer_p(v)) {
            return to_i64(v)
                .map(SpecValue::Int)
                .ok_or_else(|| "integer out of range".into());
        }
        if to_bool(ffi::scm_real_p(v)) {
            return Ok(SpecValue::Real(ffi::scm_to_double(v)));
        }
        if to_bool(ffi::scm_string_p(v)) {
            return Ok(SpecValue::Str(to_string_lossy(v).unwrap_or_default()));
        }
        if to_bool(ffi::scm_symbol_p(v)) {
            let s = ffi::scm_symbol_to_string(v);
            return Ok(SpecValue::Sym(to_string_lossy(s).unwrap_or_default()));
        }
        if to_bool(ffi::scm_null_p(v)) {
            return Ok(SpecValue::List(Vec::new()));
        }
        if to_bool(ffi::scm_pair_p(v)) {
            let mut items = Vec::new();
            let mut cur = v;
            while to_bool(ffi::scm_pair_p(cur)) {
                items.push(scm_to_spec_value(ffi::scm_car(cur))?);
                cur = ffi::scm_cdr(cur);
            }
            if !to_bool(ffi::scm_null_p(cur)) {
                return Err("improper list".into());
            }
            return Ok(SpecValue::List(items));
        }
    }
    Err("unsupported value (expected boolean, number, string, symbol or list)".into())
}

/// Reads an alist `((key . value) ...)` whose keys are symbols or strings.
fn scm_to_alist(v: Scm) -> Result<Vec<(String, SpecValue)>, String> {
    let mut entries = Vec::new();
    let mut cur = v;
    unsafe {
        while to_bool(ffi::scm_pair_p(cur)) {
            let pair = ffi::scm_car(cur);
            if !to_bool(ffi::scm_pair_p(pair)) {
                return Err("expected an alist of (key . value) pairs".into());
            }
            let key = ffi::scm_car(pair);
            let key = if to_bool(ffi::scm_symbol_p(key)) {
                to_string_lossy(ffi::scm_symbol_to_string(key)).unwrap_or_default()
            } else if to_bool(ffi::scm_string_p(key)) {
                to_string_lossy(key).unwrap_or_default()
            } else {
                return Err("alist keys must be symbols or strings".into());
            };
            entries.push((key, scm_to_spec_value(ffi::scm_cdr(pair))?));
            cur = ffi::scm_cdr(cur);
        }
        if !to_bool(ffi::scm_null_p(cur)) {
            return Err("expected an alist of (key . value) pairs".into());
        }
    }
    Ok(entries)
}

/// Raises a Scheme `misc-error` from inside a gsubr (never returns; Guile
/// unwinds to the caller, so `mindectl eval` reports the message). Call only
/// after dropping all Rust-owned values: Guile's exit skips Rust destructors.
fn scheme_error(subr: &'static CStr, message: Scm) -> ! {
    unsafe { ffi::scm_misc_error(subr.as_ptr(), c"~A".as_ptr(), scm_list(&[message])) }
}

/// `(wm-configure-output! name alist)`: queue an output change for the
/// head called NAME (as reported by `wm-output-heads`). ALIST keys:
/// `mode` (`(w h refresh-mhz)`, `(w h)` or `"WxH@R"`), `position`
/// (`(x y)`), `scale`, `transform` (`normal`, `90`, `flipped-90`, ...),
/// `enabled`, `adaptive-sync`. Parse errors raise a Scheme error; a valid
/// request returns `#t` once queued. The change is validated and applied
/// on the compositor thread through the same routine as external
/// wlr-output-management clients, but *without* consulting
/// `output-configuration-allowed?` (that predicate gates external
/// clients; this is the user's own policy speaking). A rejected change is
/// logged and reported to `(handle-output-configure-failed! name reason)`
/// when that is bound.
unsafe extern "C" fn wm_configure_output(name: Scm, alist: Scm) -> Scm {
    if !to_bool(unsafe { ffi::scm_string_p(name) }) {
        scheme_error(
            c"wm-configure-output!",
            from_str("output name must be a string"),
        );
    }
    let parsed = scm_to_alist(alist)
        .and_then(|entries| parse_output_change_spec(&entries))
        .map_err(|message| from_str(&message));
    let spec = match parsed {
        Ok(spec) => spec,
        Err(message) => scheme_error(c"wm-configure-output!", message),
    };
    let name = to_string_lossy(name).unwrap_or_default();
    from_bool(send_command(WmCommand::ConfigureOutput { name, spec }))
}

/// `(wm-input-devices)` -> `((name cap ...) ...)`: the libinput devices
/// present on the seat, each with its capability names ("keyboard",
/// "pointer", "touch", ...). Empty under the winit backend (no libinput).
unsafe extern "C" fn wm_input_devices() -> Scm {
    let devices = INPUT_DEVICES.lock().unwrap().clone();
    scm_list_map(&devices, |device| {
        let name = from_str(&device.name);
        let caps = scm_list_map(&device.capabilities, |c| from_str(c));
        unsafe { ffi::scm_cons(name, caps) }
    })
}

/// Low-level primitive behind the Scheme `wm-configure-input!` wrapper
/// (see `scheme/init.scm`). The six original arguments remain scalar;
/// optional settings use a validated alist:
/// - `match_`: device-name substring; the empty string matches every device.
/// - `tap`, `natural`: `1` = enable, `0` = disable, anything else = leave.
/// - `accel`, `click`: the profile/method string, or `""` to leave unchanged.
/// - `output`: an output name, `""` for automatic mapping, or `#f` to omit.
/// - `options`: optional alist of additional settings, validated atomically.
///
/// Stores the rule (replacing any earlier rule with the same match) and
/// asks the main thread to re-apply to devices already present.
unsafe extern "C" fn wm_configure_input_rule(
    match_: Scm,
    tap: Scm,
    natural: Scm,
    accel: Scm,
    click: Scm,
    output: Scm,
    options: Scm,
) -> Scm {
    let tap = checked_arg!(to_i64(tap));
    let natural = checked_arg!(to_i64(natural));
    let tri = |v: i64| match v {
        1 => Some(true),
        0 => Some(false),
        _ => None,
    };
    let match_name = checked_arg!(to_string_lossy(match_));
    let accel = checked_arg!(to_string_lossy(accel));
    let click = checked_arg!(to_string_lossy(click));
    let map_to_output = if output == ffi::SCM_BOOL_F {
        None
    } else {
        Some(checked_arg!(to_string_lossy(output)))
    };
    let options = if options == ffi::SCM_UNDEFINED {
        input_config::InputOptions::default()
    } else {
        match scm_to_alist(options).and_then(|entries| input_config::InputOptions::parse(&entries))
        {
            Ok(options) => options,
            Err(error) => {
                tracing::warn!(%error, "wm-configure-input-rule!: rejected settings");
                return from_bool(false);
            }
        }
    };
    let rule = InputRule {
        match_name,
        tap: tri(tap),
        natural_scroll: tri(natural),
        accel_profile: (!accel.is_empty()).then_some(accel),
        click_method: (!click.is_empty()).then_some(click),
        map_to_output,
        options,
    };
    {
        let mut rules = INPUT_RULES.lock().unwrap();
        rules.retain(|r| r.match_name != rule.match_name);
        rules.push(rule);
    }
    send_command(WmCommand::ReapplyInputConfig);
    from_bool(true)
}

/// `(wm-version)` -> the same version and build stamp as `minde --version`.
unsafe extern "C" fn wm_version() -> Scm {
    from_str(crate::BUILD_VERSION)
}

/// `(wm-runtime-info)` -> `(backend xwayland-status xdisplay uptime-ms)`.
unsafe extern "C" fn wm_runtime_info() -> Scm {
    let backend = match RUNTIME_BACKEND.load(Ordering::SeqCst) {
        1 => "winit",
        2 => "udev",
        _ => "unknown",
    };
    let xwayland = match XWAYLAND_STATUS.load(Ordering::SeqCst) {
        1 => "disabled",
        2 => "starting",
        3 => "ready",
        4 => "failed",
        _ => "unknown",
    };
    let display = XWAYLAND_DISPLAY.load(Ordering::SeqCst) as i64;
    scm_list(&[
        from_str(backend),
        from_str(xwayland),
        from_i64(display),
        from_i64(runtime_ms() as i64),
    ])
}

/// Boots libguile on the calling thread and makes the bundled modules
/// importable. Shared by the compositor (`init`) and `--check-config`, which
/// validates in-process instead of spawning an external `guile`.
///
/// Must be called from the thread that will make every later libguile
/// call, and only once.
pub fn boot() {
    boot_with(&scheme_dir());
}

/// Boots Guile with an already resolved bundled Scheme directory, so
/// startup resolves it once for both the load path and init selection.
pub fn boot_with(module_dir: &std::path::Path) {
    let _ = GUILE_THREAD.set(std::thread::current().id());
    unsafe { ffi::scm_init_guile() };
    // Make the bundled modules ((minde frames) &c.) importable from any
    // init file location, e.g. a user config in ~/.config/minde/.
    eval_string(&format!(
        "(add-to-load-path {})",
        scheme_string(&module_dir.to_string_lossy())
    ));
}

/// Casts a concrete `unsafe extern "C" fn(Scm, ..) -> Scm` of the given
/// arity to the untyped `Gsubr` pointer `scm_c_define_gsubr` takes; Guile
/// dispatches on the arity it was told, so the pointer cast is the whole
/// ABI story.
macro_rules! gsubr {
    ($f:ident, 0) => {
        $f as ffi::Gsubr
    };
    ($f:ident, 1) => {
        std::mem::transmute::<unsafe extern "C" fn(Scm) -> Scm, ffi::Gsubr>($f)
    };
    ($f:ident, 2) => {
        std::mem::transmute::<unsafe extern "C" fn(Scm, Scm) -> Scm, ffi::Gsubr>($f)
    };
    ($f:ident, 3) => {
        std::mem::transmute::<unsafe extern "C" fn(Scm, Scm, Scm) -> Scm, ffi::Gsubr>($f)
    };
    ($f:ident, 4) => {
        std::mem::transmute::<unsafe extern "C" fn(Scm, Scm, Scm, Scm) -> Scm, ffi::Gsubr>($f)
    };
    ($f:ident, 5) => {
        std::mem::transmute::<unsafe extern "C" fn(Scm, Scm, Scm, Scm, Scm) -> Scm, ffi::Gsubr>($f)
    };
    ($f:ident, 6) => {
        std::mem::transmute::<unsafe extern "C" fn(Scm, Scm, Scm, Scm, Scm, Scm) -> Scm, ffi::Gsubr>($f)
    };
    ($f:ident, 7) => {
        std::mem::transmute::<unsafe extern "C" fn(Scm, Scm, Scm, Scm, Scm, Scm, Scm) -> Scm, ffi::Gsubr>($f)
    };
}

/// Defines one gsubr with `req` required and `opt` optional arguments (no
/// rest list). Keep every call site one literal name per call:
/// tests/api-introspect-test.scm parses them to check that `describe-api`
/// documents every primitive.
fn register_gsubr(name: &str, req: i32, opt: i32, f: ffi::Gsubr) {
    let c = to_cstring(name);
    unsafe {
        ffi::scm_c_define_gsubr(c.as_ptr(), req, opt, 0, f);
    }
}

fn register_primitives() {
    unsafe {
        register_gsubr("wm-spawn", 1, 1, gsubr!(wm_spawn, 2));
        register_gsubr("wm-wayland-display", 0, 0, gsubr!(wm_wayland_display, 0));
        register_gsubr("wm-quit", 0, 0, gsubr!(wm_quit, 0));
        register_gsubr(
            "wm-set-emergency-exit",
            2,
            0,
            gsubr!(wm_set_emergency_exit, 2),
        );
        register_gsubr("wm-log", 1, 0, gsubr!(wm_log, 1));
        register_gsubr("wm-version", 0, 0, gsubr!(wm_version, 0));
        register_gsubr("wm-place-window", 5, 0, gsubr!(wm_place_window, 5));
        register_gsubr("wm-place-windows", 1, 0, gsubr!(wm_place_windows, 1));
        register_gsubr("wm-window-pid", 1, 0, gsubr!(wm_window_pid, 1));
        register_gsubr("wm-window-title", 1, 0, gsubr!(wm_window_title, 1));
        register_gsubr("wm-transient-ids", 0, 0, gsubr!(wm_transient_ids, 0));
        register_gsubr("wm-floating-ids", 0, 0, gsubr!(wm_floating_ids, 0));
        register_gsubr("wm-timing-stats", 0, 0, gsubr!(wm_timing_stats, 0));
        register_gsubr("wm-timing-slow", 0, 0, gsubr!(wm_timing_slow, 0));
        register_gsubr("wm-focus-window", 1, 0, gsubr!(wm_focus_window, 1));
        register_gsubr("wm-close-window", 1, 0, gsubr!(wm_close_window, 1));
        register_gsubr("wm-clear-focus", 0, 0, gsubr!(wm_clear_focus, 0));
        register_gsubr("wm-present-frame", 0, 2, gsubr!(wm_present_frame, 2));
        register_gsubr("wm-stop-sharing", 0, 0, gsubr!(wm_stop_sharing, 0));
        register_gsubr("wm-message", 1, 1, gsubr!(wm_message, 2));
        register_gsubr("wm-clear-message", 0, 0, gsubr!(wm_clear_message, 0));
        register_gsubr("wm-add-overlay", 3, 0, gsubr!(wm_add_overlay, 3));
        register_gsubr("wm-clear-overlays", 0, 0, gsubr!(wm_clear_overlays, 0));
        register_gsubr("wm-show-hints", 2, 1, gsubr!(wm_show_hints, 3));
        register_gsubr("wm-dismiss-hints", 1, 0, gsubr!(wm_dismiss_hints, 1));
        register_gsubr("wm-hints-active?", 1, 0, gsubr!(wm_hints_active, 1));
        register_gsubr("wm-hints-shown?", 1, 0, gsubr!(wm_hints_shown, 1));
        register_gsubr("wm-map-surface-rect", 7, 0, gsubr!(wm_map_surface_rect, 7));
        register_gsubr("wm-begin-takeover", 2, 0, gsubr!(wm_begin_takeover, 2));
        register_gsubr("wm-takeover-status", 1, 0, gsubr!(wm_takeover_status, 1));
        register_gsubr("wm-takeover-type", 2, 0, gsubr!(wm_takeover_type, 2));
        register_gsubr("wm-takeover-move", 4, 0, gsubr!(wm_takeover_move, 4));
        register_gsubr("wm-border-color", 1, 0, gsubr!(wm_border_color, 1));
        register_gsubr(
            "wm-configure-appearance!",
            1,
            0,
            gsubr!(wm_configure_appearance, 1),
        );
        register_gsubr("wm-focus-rect", 4, 0, gsubr!(wm_focus_rect, 4));
        // Single-head union kept for configs predating `wm-outputs`; see
        // doc/generated/api-reference.md ("handle-output-geometry!").
        register_gsubr("wm-output-geometry", 0, 0, gsubr!(wm_output_geometry, 0));
        register_gsubr("wm-run-after-ms", 2, 0, gsubr!(wm_run_after_ms, 2));
        register_gsubr("wm-set-fullscreen", 2, 0, gsubr!(wm_set_fullscreen, 2));
        register_gsubr("wm-kill-window", 1, 0, gsubr!(wm_kill_window, 1));
        register_gsubr("wm-warp-pointer", 2, 0, gsubr!(wm_warp_pointer, 2));
        register_gsubr("wm-pointer-position", 0, 0, gsubr!(wm_pointer_position, 0));
        register_gsubr("wm-pointed-window", 0, 0, gsubr!(wm_pointed_window, 0));
        register_gsubr("wm-window-geometry", 1, 0, gsubr!(wm_window_geometry, 1));
        register_gsubr(
            "wm-geometry-revision",
            0,
            0,
            gsubr!(wm_geometry_revision, 0),
        );
        register_gsubr("wm-drop-files", 3, 0, gsubr!(wm_drop_files, 3));
        register_gsubr("wm-drop-text", 3, 0, gsubr!(wm_drop_text, 3));
        register_gsubr(
            "wm-automation-status",
            1,
            0,
            gsubr!(wm_automation_status, 1),
        );
        register_gsubr("wm-request-paste", 0, 0, gsubr!(wm_request_paste, 0));
        register_gsubr("wm-outputs", 0, 0, gsubr!(wm_outputs, 0));
        // Output heads (all, incl. disabled) and the Scheme-side output
        // configuration primitive; `configure-output!`/`output-heads` in
        // (minde groups) wrap them.
        register_gsubr("wm-output-heads", 0, 0, gsubr!(wm_output_heads, 0));
        register_gsubr("wm-configure-output!", 2, 0, gsubr!(wm_configure_output, 2));
        register_gsubr("wm-runtime-info", 0, 0, gsubr!(wm_runtime_info, 0));
        register_gsubr("wm-set-clipboard", 1, 0, gsubr!(wm_set_clipboard, 1));
        register_gsubr("wm-set-primary", 1, 0, gsubr!(wm_set_primary, 1));
        register_gsubr("wm-place-float", 5, 0, gsubr!(wm_place_float, 5));
        register_gsubr("wm-raise-window", 1, 0, gsubr!(wm_raise_window, 1));
        register_gsubr("wm-set-floating", 2, 0, gsubr!(wm_set_floating, 2));
        register_gsubr("wm-send-string", 1, 1, gsubr!(wm_send_string, 2));
        // Documented alias of wm-send-string (doc/api.md, "wm-type").
        register_gsubr("wm-type", 1, 1, gsubr!(wm_send_string, 2));
        register_gsubr("wm-window-hints", 1, 0, gsubr!(wm_window_hints, 1));
        register_gsubr("wm-click", 1, 1, gsubr!(wm_click, 2));
        register_gsubr("wm-button-press", 1, 0, gsubr!(wm_button_press, 1));
        register_gsubr("wm-button-release", 1, 0, gsubr!(wm_button_release, 1));
        register_gsubr("wm-drag", 4, 1, gsubr!(wm_drag, 5));
        register_gsubr("wm-send-key", 2, 0, gsubr!(wm_send_key, 2));
        register_gsubr(
            "wm-send-input-sequence",
            3,
            3,
            gsubr!(wm_send_input_sequence, 6),
        );
        register_gsubr(
            "wm-warp-pointer-relative",
            2,
            0,
            gsubr!(wm_warp_pointer_relative, 2),
        );
        register_gsubr("wm-paste", 0, 0, gsubr!(wm_paste_key, 0));
        register_gsubr("wm-screenshot", 1, 1, gsubr!(wm_screenshot, 2));
        register_gsubr(
            "wm-screenshot-checked",
            1,
            4,
            gsubr!(wm_screenshot_checked, 5),
        );
        register_gsubr(
            "wm-screenshot-directory",
            0,
            0,
            gsubr!(wm_screenshot_directory, 0),
        );
        register_gsubr("wm-scroll", 2, 0, gsubr!(wm_scroll, 2));
        register_gsubr("wm-set-key-repeat", 1, 0, gsubr!(wm_set_key_repeat, 1));
        register_gsubr(
            "wm-set-keyboard-repeat!",
            2,
            0,
            gsubr!(wm_set_keyboard_repeat, 2),
        );
        register_gsubr("wm-idle-ms", 0, 0, gsubr!(wm_idle_ms, 0));
        // XKB layout groups (XKB_DEFAULT_LAYOUT="de,us"): query + switch.
        // Wrapped by keyboard-layouts / set-keyboard-layout! in (minde groups).
        register_gsubr("wm-keyboard-layouts", 0, 0, gsubr!(wm_keyboard_layouts, 0));
        register_gsubr(
            "wm-set-keyboard-layout!",
            1,
            0,
            gsubr!(wm_set_keyboard_layout, 1),
        );
        // libinput device query + low-level configuration primitive. The
        // friendly keyword-argument `wm-configure-input!` wraps the latter
        // in scheme/init.scm. Neither is part of a frozen public module.
        register_gsubr("wm-input-devices", 0, 0, gsubr!(wm_input_devices, 0));
        register_gsubr(
            "wm-configure-input-rule!",
            6,
            1,
            gsubr!(wm_configure_input_rule, 7),
        );
        register_gsubr("wm-session-locked?", 0, 0, gsubr!(wm_session_locked, 0));
        register_gsubr(
            "wm-session-lock-abandoned?",
            0,
            0,
            gsubr!(wm_session_lock_abandoned, 0),
        );
        register_gsubr(
            "wm-session-lock-confirmed?",
            0,
            0,
            gsubr!(wm_session_lock_confirmed, 0),
        );
        register_gsubr("wm-publish-event", 1, 0, gsubr!(wm_publish_event, 1));
        register_gsubr("wm-events-active?", 0, 0, gsubr!(wm_events_active, 0));
        register_gsubr("wm-event-cursor", 0, 0, gsubr!(wm_event_cursor, 0));
        register_gsubr("wm-events-since", 1, 0, gsubr!(wm_events_since, 1));
        register_gsubr("wm-control-ready?", 0, 0, gsubr!(wm_control_ready, 0));
    }
}

/// Validates a configuration file with the bundled `(minde config)` module
/// in-process. Boots Guile on the calling thread (so this is for the
/// `--check-config` entry point, never a running compositor) and prints
/// the validation error, if any, to stderr. Returns whether the file is
/// valid.
pub fn check_config(path: &std::path::Path) -> bool {
    boot();
    let code = format!(
        "(begin \
           (use-modules (minde command-catalog) (minde config) (minde control)) \
           (register-builtin-command-schemas!) \
           (register-control-commands!) \
           (catch #t \
             (lambda () (validate-configuration-file {}) #t) \
             (lambda (key . args) \
               (let ((port (current-error-port))) \
                 (display \"configuration invalid: \" port) \
                 (print-exception port #f key args) \
                 #f))))",
        scheme_string(&path.to_string_lossy())
    );
    eval_string(&code).is_some_and(to_bool)
}

/// First dispatch of a key press. Only translate the keysym when Scheme has
/// a live handler, and move the consumed key's arguments into auto-repeat.
pub fn handle_key_press(
    mods: u32,
    keysym: smithay::input::keyboard::xkb::Keysym,
) -> Option<(String, String)> {
    use smithay::input::keyboard::xkb;

    let proc = HANDLE_KEY.value()?;
    let name = xkb::keysym_get_name(keysym);
    let mut utf8 = xkb::keysym_to_utf8(keysym);
    utf8.retain(|c| !c.is_control());
    call_key(proc, mods, keysym.raw(), &name, &utf8).then_some((name, utf8))
}

/// Repeats a key against the current Scheme binding, with the initial
/// press's keysym and text under the keymap that was active at the time.
pub fn handle_key(mods: u32, keysym: u32, keysym_name: &str, utf8: &str) -> bool {
    HANDLE_KEY
        .value()
        .is_some_and(|proc| call_key(proc, mods, keysym, keysym_name, utf8))
}

fn call_key(proc: Scm, mods: u32, keysym: u32, keysym_name: &str, utf8: &str) -> bool {
    let started = std::time::Instant::now();
    let result = call_procedure(
        proc,
        &[
            from_i64(mods as i64),
            from_i64(keysym as i64),
            from_str(keysym_name),
            from_str(utf8),
        ],
    );
    let consumed = match result {
        Some(r) => scheme_truth(r),
        None => false,
    };
    tracing::debug!(
        mods,
        keysym_name,
        consumed,
        errored = result.is_none(),
        "handle_key"
    );
    // Name only a key that a binding consumed, never ordinary typing.
    crate::timing::record_with(crate::timing::Probe::HandleKey, started, || {
        if consumed {
            format!("{keysym_name} mods={mods}")
        } else {
            "unbound key".into()
        }
    });
    consumed
}

/// Calls `(handle-window-map! id title app-id)` if bound. `title`/`app_id` may
/// be empty strings if the client hasn't set them (yet).
pub fn on_window_map(id: u64, title: &str, app_id: &str) {
    WINDOW_MAP.call_with(|| [from_i64(id as i64), from_str(title), from_str(app_id)]);
}

/// Calls `(handle-window-title-change! id title app-id)` if bound: a mapped
/// toplevel's title or app-id changed. Wayland clients set both only
/// after the initial configure, so `on_window_map` usually reports
/// empty strings and the real values arrive through here.
pub fn on_window_title(id: u64, title: &str, app_id: &str) {
    WINDOW_TITLE.call_with(|| [from_i64(id as i64), from_str(title), from_str(app_id)]);
}

/// Calls `(handle-window-unmap! id)` if bound.
pub fn on_window_unmap(id: u64) {
    WINDOW_UNMAP.call_with(|| [from_i64(id as i64)]);
}

/// Calls `(handle-window-fullscreen! id on)` for an application's own
/// request, which changes fullscreen ownership without activating it.
pub fn on_window_fullscreen(id: u64, on: bool) {
    WINDOW_FULLSCREEN.call_with(|| [from_i64(id as i64), from_bool(on)]);
}

/// Calls `(handle-pointer-focus! id)` for a clicked/tapped window. Scheme
/// owns the frame, group and floating-window selection as for keyboard focus.
pub fn on_pointer_focus(id: u64) {
    POINTER_FOCUS.call_with(|| [from_i64(id as i64)]);
}

/// Reports the full head list (usable rects) to Scheme:
/// `(handle-heads-change! ((id x y w h) ...))`. Also refreshes the
/// `(wm-output-geometry)` union and the `(wm-outputs)` registry. Falls
/// back to the legacy single-head `handle-output-geometry!` when the new
/// entry point isn't bound (older user configs).
pub fn on_heads_changed(heads: Vec<HeadInfo>) {
    if heads.is_empty() {
        return;
    }
    // Union of the usable rects, for the legacy geometry query.
    let x1 = heads.iter().map(|h| h.x).min().unwrap();
    let y1 = heads.iter().map(|h| h.y).min().unwrap();
    let x2 = heads.iter().map(|h| h.x + h.w as i32).max().unwrap();
    let y2 = heads.iter().map(|h| h.y + h.h as i32).max().unwrap();
    set_output_geometry(x1, y1, (x2 - x1).max(0) as u32, (y2 - y1).max(0) as u32);

    let heads: Arc<[HeadInfo]> = Arc::from(heads);
    *HEADS.lock().unwrap() = Arc::clone(&heads);

    if let Some(proc) = HEADS_CHANGE.value() {
        let entries = scm_list_map(&heads, |h| {
            scm_list(&[
                from_i64(h.id as i64),
                from_i64(h.x as i64),
                from_i64(h.y as i64),
                from_i64(h.w as i64),
                from_i64(h.h as i64),
            ])
        });
        call_procedure(proc, &[entries]);
    } else {
        let first = &heads[0];
        OUTPUT_GEOMETRY.call_with(|| {
            [
                from_i64(first.x as i64),
                from_i64(first.y as i64),
                from_i64(first.w as i64),
                from_i64(first.h as i64),
            ]
        });
    }
}

/// Calls `(handle-timer! token)` if bound; fired by `WmCommand::RunAfter`'s
/// calloop timer on the main (Guile) thread.
pub fn on_timer(token: i64) {
    TIMER.call_with(|| [from_i64(token)]);
}

/// Calls `(handle-paste! text)` if bound, delivering clipboard contents
/// requested via `wm-request-paste`.
pub fn on_paste(text: &str) {
    PASTE.call_with(|| [from_str(text)]);
}

/// Calls `(handle-window-move! id x y w h)` if bound; fired when a
/// super+drag move/resize grab releases, so Scheme's `%floating` table
/// tracks the user-dragged geometry.
pub fn on_window_moved(id: u64, x: i32, y: i32, w: i32, h: i32) {
    WINDOW_MOVE.call_with(|| {
        [
            from_i64(id as i64),
            from_i64(x as i64),
            from_i64(y as i64),
            from_i64(w as i64),
            from_i64(h as i64),
        ]
    });
}

/// Calls `(handle-urgent-window! id)` if bound (xdg-activation request for a
/// mapped toplevel; StumpWM urgency).
pub fn on_urgent(id: u64) {
    URGENT.call_with(|| [from_i64(id as i64)]);
}

/// Calls `(handle-foreign-activate! id)` if bound: an external taskbar or
/// switcher (wlr-foreign-toplevel-management) asked to activate a window.
/// Routed through Scheme so the group/frame focus model stays authoritative.
pub fn on_foreign_activate(id: u64) {
    FOREIGN_ACTIVATE.call_with(|| [from_i64(id as i64)]);
}

/// Calls `(handle-foreign-fullscreen! id on)` if bound: a foreign-toplevel
/// client requested (un)fullscreen. Scheme applies it via the same path as
/// the interactive fullscreen command, keeping its state model in sync.
pub fn on_foreign_fullscreen(id: u64, on: bool) {
    FOREIGN_FULLSCREEN.call_with(|| [from_i64(id as i64), from_bool(on)]);
}

/// Calls `(handle-foreign-minimize! id on)` if bound: a foreign-toplevel
/// client requested (un)minimize. minde maps this onto hide/show.
pub fn on_foreign_minimize(id: u64, on: bool) {
    FOREIGN_MINIMIZE.call_with(|| [from_i64(id as i64), from_bool(on)]);
}

/// Policy gate for `wlr-output-management` apply requests: an external
/// tool (wlr-randr, kanshi, wdisplays) asked to change the output layout.
/// Returns whether the compositor should accept it. Consults the optional
/// Scheme predicate `(output-configuration-allowed?)`; if it is unbound
/// (the default) or errors, external configuration is accepted. A user can
/// define it to return `#f` to refuse all external output changes.
pub fn output_config_allowed() -> bool {
    OUTPUT_CONFIG_ALLOWED
        .call()
        .map(scheme_truth)
        .unwrap_or(true)
}

/// Notifies Scheme that the output layout was changed -- by an external
/// `wlr-output-management` client or by `configure-output!` -- via
/// `(handle-output-configured!)` if bound, so a config can react (re-tile,
/// persist, log). A no-op otherwise.
pub fn on_output_configured() {
    OUTPUT_CONFIGURED.call();
}

/// Calls `(handle-keyboard-layout-changed! name)` if bound, once the
/// active XKB layout group changed -- through `set-keyboard-layout!` or an
/// XKB toggle option such as `grp:win_space_toggle`. No-op when unbound.
pub fn on_keyboard_layout_changed(name: &str) {
    KEYBOARD_LAYOUT_CHANGED.call_with(|| [from_str(name)]);
}

/// Reports a `configure-output!` request the compositor rejected, via
/// `(handle-output-configure-failed! name reason)` if bound. A no-op
/// otherwise (the rejection is always logged by the caller).
pub fn on_output_configure_failed(name: &str, reason: &str) {
    OUTPUT_CONFIGURE_FAILED.call_with(|| [from_str(name), from_str(reason)]);
}

/// Calls `(handle-input-device-added!)` if bound, once a libinput device
/// arrives (udev backend only) and its stored `wm-configure-input!` rules
/// have been applied. Passes the device name and its capability-name list,
/// letting a config apply imperative per-device policy. Missing definition
/// is a no-op, same as the other hooks.
pub fn on_input_device_added(name: &str, capabilities: &[String]) {
    INPUT_DEVICE_ADDED.call_with(|| [from_str(name), scm_list_map(capabilities, |c| from_str(c))]);
}

/// Calls `(handle-startup!)` if bound, once the first output is up and
/// synced. Missing definition is a no-op, same as the other `on_*` hooks.
/// Called from both backends (winit and udev) so autostart works whether
/// nested or standalone.
pub fn on_startup() {
    STARTUP.call();
    startup::show_recovery_message();
}

/// Calls `(wm-on-session-lock)` if bound, once the session becomes locked
/// via ext-session-lock. Missing definition is a no-op, same as the other
/// `on_*` hooks; a Scheme error is caught and never crashes the compositor.
pub fn on_session_lock() {
    SESSION_LOCK.call();
}

/// The lock owner vanished, but rendering and input remain locked.
pub fn on_session_lock_lost() {
    SESSION_LOCK_LOST.call();
}

/// Calls `(wm-on-session-unlock)` if bound, once the session is unlocked.
pub fn on_session_unlock() {
    SESSION_UNLOCK.call();
}

#[cfg(test)]
mod tests {
    use super::scheme_string;

    #[test]
    fn scheme_string_escapes_only_quotes_and_backslashes() {
        assert_eq!(scheme_string("/a/b"), "\"/a/b\"");
        assert_eq!(scheme_string("q\"x\\y"), "\"q\\\"x\\\\y\"");
    }

    #[test]
    fn guile_values_and_hooks() {
        // Keep all libguile calls in this test on its initializing thread.
        unsafe { super::ffi::scm_init_guile() };
        for text in ["", "plain text", "Grüße", "€日本語🦀", "a\0b", "\0€\0"] {
            let value = super::from_str(text);
            assert_eq!(super::to_string_lossy(value).as_deref(), Some(text));
        }
        for value in [
            super::from_bool(false),
            super::from_i64(42),
            super::ffi::SCM_EOL,
        ] {
            assert_eq!(super::to_string_lossy(value), None);
        }

        assert!(super::output_config_allowed());
        for (expression, expected) in [
            ("#f", false),
            ("#nil", false),
            ("#t", true),
            ("'()", true),
            ("'(1)", true),
            ("42", true),
            ("\"\"", true),
            ("(if #f #f)", true),
        ] {
            super::eval_string(&format!(
                "(begin (define (wm-handle-key . args) {expression}) \
                 (define (output-configuration-allowed?) {expression}))"
            ))
            .unwrap();
            assert_eq!(super::handle_key(0, 0, "a", "a"), expected, "{expression}");
            assert_eq!(super::output_config_allowed(), expected, "{expression}");
        }
        super::eval_string(
            "(begin (define (wm-handle-key . args) (error \"test\")) \
             (define (output-configuration-allowed?) (error \"test\")))",
        )
        .unwrap();
        assert!(!super::handle_key(0, 0, "a", "a"));
        assert!(super::output_config_allowed());
        numeric_arguments();
    }

    fn numeric_arguments() {
        use super::*;
        let (sender, receiver) = smithay::reexports::calloop::channel::channel();
        assert!(COMMAND_SENDER.set(sender).is_ok());
        register_primitives();
        // GUILE_THREAD is unset here, exercising the same queue as the
        // REPL. Copy the strings before Guile can mutate or collect them.
        // scm_c_eval_string reads source in the C locale here, so spell
        // the Unicode argument with a Scheme escape.
        assert_eq!(
            eval_string(
                r#"(let ((s (string-copy "a b")))
                     (and (wm-spawn (list "my program" s "" "$HOME" "\u00fc") 7)
                          (begin (string-set! s 0 #\x) #t)))"#
            ),
            Some(ffi::SCM_BOOL_T)
        );
        assert!(matches!(
            receiver.try_recv().unwrap(),
            WmCommand::Spawn { argv, token: Some(7) }
                if argv == ["my program", "a b", "", "$HOME", "ü"]
        ));
        assert_eq!(
            eval_string(r#"(wm-spawn "one literal executable")"#),
            Some(ffi::SCM_BOOL_T)
        );
        assert!(matches!(
            receiver.try_recv().unwrap(),
            WmCommand::Spawn { argv, token: None } if argv == ["one literal executable"]
        ));
        for expression in [
            "(wm-spawn '())",
            r#"(wm-spawn "")"#,
            r#"(wm-spawn '("" "x"))"#,
            r#"(wm-spawn '("app" . "x"))"#,
            r#"(wm-spawn '("app" 42))"#,
            r#"(wm-spawn (list "app" (string #\nul)))"#,
            r#"(wm-spawn (make-list 257 "x"))"#,
            r#"(let ((l (list "app"))) (set-cdr! l l) (wm-spawn l))"#,
            r#"(wm-spawn "app" #t)"#,
        ] {
            assert_eq!(
                eval_string(expression),
                Some(ffi::SCM_BOOL_F),
                "{expression}"
            );
            assert!(receiver.try_recv().is_err(), "queued command: {expression}");
        }
        let results = crate::automation_dnd::automation_results();
        let before = results.recent();
        let rules_before = input_rules().len();

        for invalid in ["1.0", "10.5", "1/2", "#f", "\"x\"", "(expt 2 70)"] {
            let value = eval_string(invalid).unwrap();
            assert_eq!(to_i64(value), None, "{invalid}");
            for expression in [
                format!("(wm-place-window 0 0 0 {invalid} 20)"),
                format!("(wm-place-float 0 0 {invalid} 20 20)"),
                format!("(wm-place-windows (list '(0 1 2 3 4) (list 0 0 0 {invalid} 20)))"),
                format!("(wm-click {invalid})"),
                format!("(wm-click 'left {invalid})"),
                format!("(wm-drag 0 0 {invalid} 0)"),
                format!("(wm-drag 0 0 1 1 {invalid})"),
                format!("(wm-drop-text {invalid} 0 \"payload\")"),
                format!("(wm-drop-files 0 {invalid} (list \"/proc/self/exe\"))"),
                format!("(wm-send-string \"text\" {invalid})"),
                format!("(wm-message \"text\" {invalid})"),
                format!("(wm-screenshot \"/tmp/minde-boundary.png\" {invalid})"),
                format!("(wm-screenshot-checked \"/tmp/minde-boundary.png\" {invalid})"),
                format!("(wm-configure-input-rule! \"test\" 1 {invalid} \"\" \"\" #f)"),
                format!("(wm-set-keyboard-repeat! {invalid} 200)"),
                format!("(wm-set-keyboard-repeat! 25 {invalid})"),
                format!("(wm-run-after-ms 1 {invalid})"),
                format!("(wm-scroll 0 {invalid})"),
                format!("(wm-warp-pointer-relative 0 {invalid})"),
                format!("(wm-focus-window {invalid})"),
            ] {
                assert_eq!(
                    eval_string(&expression),
                    Some(ffi::SCM_BOOL_F),
                    "{expression}"
                );
                assert!(receiver.try_recv().is_err(), "queued command: {expression}");
            }
        }
        for expression in [
            "(wm-place-window -1 0 0 20 20)",
            "(wm-place-window 0 0 0 -1 20)",
            "(wm-place-float 0 0 0 20 -1)",
            "(wm-place-window 0 4294967306 0 20 20)",
            "(wm-place-window 0 2147483647 0 1 20)",
            "(wm-focus-rect 0 0 -1 20)",
            "(wm-place-windows '((0 1 2 3 4) (0 0 0 20 20 42)))",
            "(wm-place-windows '((0 0 0 20 20 #t extra)))",
            "(wm-place-windows '((0 0 0 20 20 . #t)))",
            "(wm-place-windows '((0 0 0 20)))",
            "(wm-place-windows '((0 0 0 20 20) . 1))",
            "(wm-set-floating 0 'yes)",
            "(wm-set-fullscreen 0 'yes)",
            "(wm-set-key-repeat 'yes)",
            "(wm-set-keyboard-repeat! -1 200)",
            "(wm-set-keyboard-repeat! 1001 200)",
            "(wm-set-keyboard-repeat! 25 -1)",
            "(wm-set-keyboard-repeat! 25 10001)",
            "(wm-configure-appearance! #f)",
            "(wm-configure-appearance! '((border-width . 5) (message-font-size . +inf.0)))",
            "(wm-configure-appearance! '((background . \"#ffffff\") . #t))",
            "(wm-configure-appearance! '((message-foreground . #xffffff)))",
            "(wm-send-key 4294967296 \"a\")",
            "(wm-drop-text 2147483648 0 \"payload\")",
            "(wm-drop-files 0 0 '(\"relative\"))",
            "(wm-configure-input-rule! #f 1 1 \"\" \"\" #f)",
            "(wm-configure-input-rule! \"test\" 1 1 \"\" \"\" #t)",
            "(wm-configure-input-rule! \"test\" 1 1 \"\" \"\" '(\"eDP-1\"))",
        ] {
            assert_eq!(
                eval_string(expression),
                Some(ffi::SCM_BOOL_F),
                "{expression}"
            );
            assert!(receiver.try_recv().is_err(), "queued command: {expression}");
        }
        assert_eq!(
            results.recent(),
            before,
            "rejected requests allocated tokens"
        );
        assert_eq!(input_rules().len(), rules_before);

        for expression in [
            "(wm-configure-output! \"test\" (list (cons 'scale (expt 2 70))))",
            "(wm-configure-output! \"test\" '((position . (1 invalid))))",
            "(wm-set-keyboard-layout! (expt 2 70))",
            "(wm-set-keyboard-layout! -1)",
            "(wm-set-keyboard-layout! 'invalid)",
        ] {
            // These two APIs deliberately raise; errors must remain catchable.
            assert!(eval_string(expression).is_none(), "{expression}");
            assert!(receiver.try_recv().is_err());
        }
        for value in [i64::MIN, -1, 0, i64::MAX] {
            assert_eq!(to_i64(from_i64(value)), Some(value));
        }
        assert_eq!(
            eval_string("(wm-place-windows '((0 -10 -20 0 0) (1 2 3 4 5 #f)))"),
            Some(ffi::SCM_EOL)
        );
        assert!(matches!(
            receiver.try_recv().unwrap(),
            WmCommand::Place {
                id: 0,
                x: -10,
                y: -20,
                w: 0,
                h: 0
            }
        ));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            WmCommand::PlaceFloat {
                id: 1,
                x: 2,
                y: 3,
                w: 4,
                h: 5
            }
        ));
        assert_eq!(eval_string("(wm-click 'right)"), Some(ffi::SCM_BOOL_T));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            WmCommand::Click {
                button: 3,
                count: 1
            }
        ));
        assert_eq!(
            eval_string("(wm-button-press 'left)"),
            Some(ffi::SCM_BOOL_T)
        );
        assert!(matches!(
            receiver.try_recv().unwrap(),
            WmCommand::ButtonPress { button: 1 }
        ));
        assert_eq!(
            eval_string("(wm-button-release 273)"),
            Some(ffi::SCM_BOOL_T)
        );
        assert!(matches!(
            receiver.try_recv().unwrap(),
            WmCommand::ButtonRelease { button: 3 }
        ));
        assert_eq!(
            eval_string("(wm-button-press 'bogus)"),
            Some(ffi::SCM_BOOL_F)
        );
        assert_eq!(eval_string("(wm-drag 1 2 3 4)"), Some(ffi::SCM_BOOL_T));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            WmCommand::Drag {
                x1: 1,
                y1: 2,
                x2: 3,
                y2: 4,
                steps: 10
            }
        ));
        assert_eq!(eval_string("(wm-drag 1 2 3 4 0)"), Some(ffi::SCM_BOOL_F));
        assert_eq!(eval_string("(wm-drag 1 2 3 4 201)"), Some(ffi::SCM_BOOL_F));
        assert!(receiver.try_recv().is_err());
        for expression in [
            "(wm-configure-input-rule! \"boundary-device\" -1 -1 \"\" \"\" #f)",
            "(wm-configure-input-rule! \"boundary-device\" 1 -1 \"adaptive\" \"\" #f '((accel-speed . -0.5) (left-handed . #f)))",
        ] {
            assert_eq!(eval_string(expression), Some(ffi::SCM_BOOL_T));
            assert!(matches!(
                receiver.try_recv().unwrap(),
                WmCommand::ReapplyInputConfig
            ));
        }
        let rules = input_rules();
        let rule = rules.last().unwrap();
        assert_eq!(rule.options.accel_speed, Some(-0.5));
        assert_eq!(rule.options.left_handed, Some(false));
        assert_eq!(rule.options.disable_while_typing, None);
        for invalid in [
            "#f",
            "42",
            "'(accel-speed)",
            "'((accel-speed . 0) . #t)",
            "'((accel-speed . +nan.0))",
            "'((accel-speed . +inf.0))",
            "'((accel-speed . 2))",
            "'((scroll-button . 274.0))",
            "'((left-handed . yes))",
            "'((scroll-method . typo))",
            "'((middle-emulation . #t) (typo . #t))",
            "'((left-handed . #t) (left-handed . #f))",
        ] {
            let expression = format!(
                "(wm-configure-input-rule! \"boundary-device\" 0 1 \"flat\" \"\" #f {invalid})"
            );
            assert_eq!(
                eval_string(&expression),
                Some(ffi::SCM_BOOL_F),
                "{expression}"
            );
            assert_eq!(
                input_rules(),
                rules,
                "rejected rule replaced stored settings"
            );
            assert!(receiver.try_recv().is_err());
        }
        struct ShotDirGuard {
            dir: std::path::PathBuf,
            prev: Option<std::path::PathBuf>,
        }
        impl Drop for ShotDirGuard {
            fn drop(&mut self) {
                let _ = crate::screenshot::set_test_directory_override(self.prev.take());
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let shot_root =
            std::env::temp_dir().join(format!("minde-guile-shot-{}-{unique}", std::process::id()));
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(&shot_root)
            .unwrap();
        let shot_dir = shot_root.join("shots");
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(&shot_dir)
            .unwrap();
        let _shot_guard = ShotDirGuard {
            dir: shot_root.clone(),
            prev: crate::screenshot::set_test_directory_override(Some(shot_dir.clone())),
        };
        let existing = shot_dir.join("existing.png");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&existing)
            .unwrap();
        let existing_str = existing.to_string_lossy().replace('"', "\\\"");
        let outside_str = shot_root
            .join("outside.png")
            .to_string_lossy()
            .replace('"', "\\\"");
        assert_eq!(
            eval_string(&format!("(wm-screenshot \"{existing_str}\")")),
            Some(ffi::SCM_BOOL_F)
        );
        assert_eq!(
            eval_string(&format!(
                "(eq? (wm-screenshot-checked \"{existing_str}\") 'destination-exists)"
            )),
            Some(ffi::SCM_BOOL_T)
        );
        assert_eq!(
            eval_string(&format!("(wm-screenshot-checked \"{outside_str}\")")),
            Some(ffi::SCM_BOOL_F)
        );
        assert!(receiver.try_recv().is_err());

        // wm-send-input-sequence validation, chord parsing and redaction.
        assert_eq!(parse_chord("ctrl+a"), Some((4, "a".into())));
        assert_eq!(parse_chord("Ctrl+A"), Some((4, "a".into())));
        assert_eq!(parse_chord("Ctrl+Shift+Z"), Some((5, "z".into())));
        assert_eq!(parse_chord("A"), Some((0, "A".into())));
        assert_eq!(parse_chord("Enter"), Some((0, "Return".into())));
        assert_eq!(parse_chord("esc"), Some((0, "Escape".into())));
        assert_eq!(parse_chord("ctrl++"), Some((4, "plus".into())));
        assert_eq!(parse_chord("f2"), Some((0, "F2".into())));
        assert_eq!(parse_chord("ctrl+bogus_key_xyz"), None);
        assert_eq!(parse_chord(""), None);

        // Preflight (#f window-id) validates without allocating tokens or queueing.
        let before_preflight = results.recent();
        assert_eq!(
            eval_string("(wm-send-input-sequence #f '((click 10 20) (key \"Ctrl+A\")) 200)"),
            Some(ffi::SCM_BOOL_T)
        );
        assert_eq!(
            eval_string(
                "(let ((r (wm-send-input-sequence #f '((click 10 20) (key \"ctrl+bogus_xyz\")) 200))) (and (list? r) (eq? (car r) 'invalid-step) (= (cadr r) 1) (string? (caddr r))))"
            ),
            Some(ffi::SCM_BOOL_T)
        );
        assert_eq!(
            eval_string(
                "(let ((r (wm-send-input-sequence #f '((scroll 0 1500)) 200))) (and (list? r) (eq? (car r) 'invalid-step) (= (cadr r) 0) (string-contains (caddr r) \"wheel notches\") #t))"
            ),
            Some(ffi::SCM_BOOL_T)
        );
        assert_eq!(
            eval_string(&format!(
                "(eq? (wm-send-input-sequence #f '((click 10 20)) 200 \"{existing_str}\" #t) 'destination-exists)"
            )),
            Some(ffi::SCM_BOOL_T)
        );
        assert_eq!(results.recent(), before_preflight);
        assert!(receiver.try_recv().is_err());

        assert_eq!(
            eval_string("(wm-send-input-sequence 0 '() 200)"),
            Some(ffi::SCM_BOOL_F)
        );
        assert_eq!(
            eval_string(
                "(let ((r (wm-send-input-sequence 0 '((click 10 20) (key \"ctrl+bogus_xyz\")) 200))) (and (list? r) (eq? (car r) 'invalid-step) (= (cadr r) 1)))"
            ),
            Some(ffi::SCM_BOOL_T)
        );
        assert_eq!(
            eval_string(&format!(
                "(eq? (wm-send-input-sequence 0 '((click 10 20)) 200 \"{existing_str}\" #t) 'destination-exists)"
            )),
            Some(ffi::SCM_BOOL_T)
        );
        assert!(receiver.try_recv().is_err());

        let seq_shot = shot_dir.join("after-seq.png");
        let seq_shot_str = seq_shot.to_string_lossy().replace('"', "\\\"");
        assert_eq!(
            eval_string(&format!(
                "(exact-integer? (wm-send-input-sequence 7 '((click 120 80) (replace \"secret-pass\") (key \"Return\")) 150 (cons 'focused \"{seq_shot_str}\") 50))"
            )),
            Some(ffi::SCM_BOOL_T)
        );
        let cmd = receiver.try_recv().unwrap();
        assert_eq!(cmd.name(), "InputSequence");
        assert!(matches!(
            cmd,
            WmCommand::InputSequence {
                window_id: 7,
                settle_ms: 150,
                wait_quiet_ms: 0,
                screenshot: Some(SequenceScreenshot {
                    grid_step: Some(50),
                    capture_focused: true,
                    ..
                }),
                ..
            }
        ));

        assert_eq!(
            eval_string("(wm-send-input-sequence #f '((click 10 20)) 200 #f #f 50)"),
            Some(ffi::SCM_BOOL_F)
        );
        assert_eq!(
            eval_string(
                "(exact-integer? (wm-send-input-sequence 7 '((click 10 20)) 120 #f #f #t))"
            ),
            Some(ffi::SCM_BOOL_T)
        );
        assert!(matches!(
            receiver.try_recv().unwrap(),
            WmCommand::InputSequence {
                window_id: 7,
                settle_ms: 120,
                wait_quiet_ms: 2500,
                ..
            }
        ));

        let crop_shot = shot_dir.join("crop.png");
        let crop_shot_str = crop_shot.to_string_lossy().replace('"', "\\\"");
        assert_eq!(
            eval_string(&format!(
                "(exact-integer? (wm-screenshot-checked \"{crop_shot_str}\" 7 50 '(100 50 200 120) 2))"
            )),
            Some(ffi::SCM_BOOL_T)
        );
        assert!(matches!(
            receiver.try_recv().unwrap(),
            WmCommand::Screenshot {
                window_id: Some(7),
                grid_step: Some(50),
                crop: Some([100, 50, 200, 120]),
                zoom: 2,
                ..
            }
        ));
    }
}
